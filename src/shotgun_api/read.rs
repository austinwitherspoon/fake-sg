//! Read supported Shotgun fields from a cloned SQLite database.

use std::fmt;

use rusqlite::{Connection, functions::FunctionFlags, params_from_iter, types::Value as SqlValue};
use serde_json::{Map, Value, json};

use crate::{
    database::Database,
    preferences::SitePreferences,
    schema::{self, Entity, Field, FieldType, Schema},
};

pub(super) mod dotted;
mod filter;
mod project;
mod sort;
mod tag_names;
pub(super) mod validate;

use filter::{
    active_entity, cut_shot_versions_filter, filter, jsonb_contains, jsonb_equal,
    latest_preset_filter,
};
pub(super) use filter::{
    archived_project_predicate, compile_filter_value, compile_visible_filter_value, ruby_value,
    valid_date, valid_datetime,
};
use project::{Projection, script_key_mask};
pub(super) use project::{
    decode_scalar_value, lookup_display_name, multi_values, stored_display_name,
};
pub(super) use sort::text_sort_key;
use sort::{compare_sort_values, json_to_sort_sql_value, shotgun_lower, sort_expression};
pub(super) use tag_names::translate_filters;
pub(super) use validate::{ReadStyle, filters as validate_filters, for_method, path_exists};

/// Distinct error categories for Shotgun `read` execution.
#[derive(Debug)]
pub(crate) enum ReadError {
    /// Client-facing Shotgun API fault (returned as HTTP 200 JSON exception code 104).
    Fault(String),
    /// A client fault with details needed by another transport.
    Structured(Box<super::fault::Fault>),
    /// Internal server or SQLite failure (returned as HTTP 500).
    Internal(Box<dyn std::error::Error + Send + Sync>),
}

impl fmt::Display for ReadError {
    /// Render the underlying fault message or internal error description.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Fault(message) => formatter.write_str(message),
            Self::Structured(fault) => formatter.write_str(&fault.message),
            Self::Internal(error) => fmt::Display::fmt(error, formatter),
        }
    }
}

impl std::error::Error for ReadError {}

impl From<rusqlite::Error> for ReadError {
    /// Treat SQLite driver and database errors as internal server errors.
    fn from(error: rusqlite::Error) -> Self {
        Self::Internal(Box::new(error))
    }
}

impl From<Box<dyn std::error::Error + Send + Sync>> for ReadError {
    /// Treat unexpected schema metadata errors as internal server errors.
    fn from(error: Box<dyn std::error::Error + Send + Sync>) -> Self {
        Self::Internal(error)
    }
}

/// Result type for Shotgun `read` operations.
pub(super) type ReadResult<T> = std::result::Result<T, ReadError>;

/// Return an explicit client-facing fault for an unsupported or malformed read request.
pub(super) fn fault(message: impl Into<String>) -> ReadError {
    ReadError::Fault(message.into())
}

/// A SQL fragment paired with its bound parameters in exact placeholder order.
#[derive(Clone, Default)]
pub(super) struct SqlExpr {
    pub(super) sql: String,
    pub(super) params: Vec<SqlValue>,
}

impl SqlExpr {
    /// Create a SQL fragment with no bound parameters.
    pub(super) fn raw(sql: impl Into<String>) -> Self {
        Self {
            sql: sql.into(),
            params: Vec::new(),
        }
    }

    /// Append raw SQL text without parameters.
    pub(super) fn push_sql(&mut self, fragment: &str) {
        self.sql.push_str(fragment);
    }

    /// Append a `?` placeholder and its corresponding parameter atomically.
    pub(super) fn push_param(&mut self, value: SqlValue) {
        self.sql.push('?');
        self.params.push(value);
    }

    /// Append another SQL fragment together with all of its bound parameters.
    pub(super) fn push_expr(&mut self, other: Self) {
        self.sql.push_str(&other.sql);
        self.params.extend(other.params);
    }

    /// Wrap an expression with prefix and suffix SQL text.
    fn wrap(prefix: &str, inner: Self, suffix: &str) -> Self {
        let mut out = Self::raw(prefix);
        out.push_expr(inner);
        out.push_sql(suffix);
        out
    }

    /// Join multiple expressions with a SQL separator, preserving parameter order.
    fn join(parts: Vec<Self>, separator: &str) -> Self {
        let mut out = Self::default();
        for (index, part) in parts.into_iter().enumerate() {
            if index > 0 {
                out.push_sql(separator);
            }
            out.push_expr(part);
        }
        out
    }
}

/// Resolved connection table and physical endpoint column names for a multi-entity field.
pub(super) struct MultiRoute<'a> {
    pub(super) join: &'a str,
    pub(super) symmetric: bool,
    pub(super) reverse_columns: Option<(&'a str, &'a str)>,
    /// SQL that yields the links in place of the join table, for links worked out on read.
    pub(super) source: Option<String>,
    pub(super) source_type: &'a str,
    pub(super) source_id: &'a str,
    pub(super) target_type: &'a str,
    pub(super) target_id: &'a str,
}

/// Logical combinator for nested filter groups.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LogicalOperator {
    And,
    Or,
}

impl LogicalOperator {
    /// Parse a Shotgun filter group operator string.
    fn parse(raw: Option<&str>) -> ReadResult<Self> {
        match raw {
            Some("and") => Ok(Self::And),
            Some("or") => Ok(Self::Or),
            _ => Err(fault("Invalid filter operator")),
        }
    }

    /// Return the SQL keyword joining child filter expressions.
    fn sql_separator(self) -> &'static str {
        match self {
            Self::And => " AND ",
            Self::Or => " OR ",
        }
    }

    /// Return the SQL boolean identity for an empty filter group.
    fn empty_identity(self) -> &'static str {
        match self {
            Self::And => "1",
            Self::Or => "0",
        }
    }
}

/// Recognized Shotgun filter relations, parsed once at the JSON boundary.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Relation {
    Is,
    IsNot,
    In,
    NotIn,
    Contains,
    NotContains,
    StartsWith,
    EndsWith,
    GreaterThan,
    LessThan,
    Between,
    NotBetween,
    TypeIs,
    TypeIsNot,
    NameIs,
    NameContains,
    NameNotContains,
    InLast,
    NotInLast,
    InNext,
    NotInNext,
    InCalendarDay,
    InCalendarWeek,
    InCalendarMonth,
    InCalendarYear,
}

impl Relation {
    /// Return the canonical Shotgun wire name for this relation.
    fn as_str(self) -> &'static str {
        match self {
            Self::Is => "is",
            Self::IsNot => "is_not",
            Self::In => "in",
            Self::NotIn => "not_in",
            Self::Contains => "contains",
            Self::NotContains => "not_contains",
            Self::StartsWith => "starts_with",
            Self::EndsWith => "ends_with",
            Self::GreaterThan => "greater_than",
            Self::LessThan => "less_than",
            Self::Between => "between",
            Self::NotBetween => "not_between",
            Self::TypeIs => "type_is",
            Self::TypeIsNot => "type_is_not",
            Self::NameIs => "name_is",
            Self::NameContains => "name_contains",
            Self::NameNotContains => "name_not_contains",
            Self::InLast => "in_last",
            Self::NotInLast => "not_in_last",
            Self::InNext => "in_next",
            Self::NotInNext => "not_in_next",
            Self::InCalendarDay => "in_calendar_day",
            Self::InCalendarWeek => "in_calendar_week",
            Self::InCalendarMonth => "in_calendar_month",
            Self::InCalendarYear => "in_calendar_year",
        }
    }
}

/// A parsed relation string that preserves unknown names for source-compatible fault messages.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ParsedRelation<'a> {
    Known(Relation),
    Unknown(&'a str),
}

impl<'a> ParsedRelation<'a> {
    /// Parse a wire relation string into a known variant or preserve it as unknown.
    fn parse(raw: &'a str) -> Self {
        match raw {
            "is" => Self::Known(Relation::Is),
            "is_not" => Self::Known(Relation::IsNot),
            "in" => Self::Known(Relation::In),
            "not_in" => Self::Known(Relation::NotIn),
            "contains" => Self::Known(Relation::Contains),
            "not_contains" => Self::Known(Relation::NotContains),
            "starts_with" => Self::Known(Relation::StartsWith),
            "ends_with" => Self::Known(Relation::EndsWith),
            "greater_than" => Self::Known(Relation::GreaterThan),
            "less_than" => Self::Known(Relation::LessThan),
            "between" => Self::Known(Relation::Between),
            "not_between" => Self::Known(Relation::NotBetween),
            "type_is" => Self::Known(Relation::TypeIs),
            "type_is_not" => Self::Known(Relation::TypeIsNot),
            "name_is" => Self::Known(Relation::NameIs),
            "name_contains" => Self::Known(Relation::NameContains),
            "name_not_contains" => Self::Known(Relation::NameNotContains),
            "in_last" => Self::Known(Relation::InLast),
            "not_in_last" => Self::Known(Relation::NotInLast),
            "in_next" => Self::Known(Relation::InNext),
            "not_in_next" => Self::Known(Relation::NotInNext),
            "in_calendar_day" => Self::Known(Relation::InCalendarDay),
            "in_calendar_week" => Self::Known(Relation::InCalendarWeek),
            "in_calendar_month" => Self::Known(Relation::InCalendarMonth),
            "in_calendar_year" => Self::Known(Relation::InCalendarYear),
            other => Self::Unknown(other),
        }
    }

    /// Return the original wire relation string.
    fn as_str(self) -> &'a str {
        match self {
            Self::Known(relation) => relation.as_str(),
            Self::Unknown(raw) => raw,
        }
    }
}

/// Relations supported by numeric and timecode fields.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NumericRelation {
    Is,
    IsNot,
    GreaterThan,
    LessThan,
    Between,
    In,
    NotIn,
}

impl NumericRelation {
    /// Valid relations reported in Shotgun numeric relation fault messages.
    const VALID: &'static [Relation] = &[
        Relation::Is,
        Relation::IsNot,
        Relation::GreaterThan,
        Relation::LessThan,
        Relation::Between,
        Relation::In,
        Relation::NotIn,
    ];

    /// Narrow a parsed relation to a supported numeric relation.
    fn from_parsed(relation: ParsedRelation<'_>) -> Option<Self> {
        match relation {
            ParsedRelation::Known(Relation::Is) => Some(Self::Is),
            ParsedRelation::Known(Relation::IsNot) => Some(Self::IsNot),
            ParsedRelation::Known(Relation::GreaterThan) => Some(Self::GreaterThan),
            ParsedRelation::Known(Relation::LessThan) => Some(Self::LessThan),
            ParsedRelation::Known(Relation::Between) => Some(Self::Between),
            ParsedRelation::Known(Relation::In) => Some(Self::In),
            ParsedRelation::Known(Relation::NotIn) => Some(Self::NotIn),
            _ => None,
        }
    }
}

/// Numeric storage and comparison kind derived exhaustively from `FieldType`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NumericKind {
    Integer,
    Real,
    /// Footage frame counts, which accept any value Ruby's `to_i` converts.
    Footage,
}

/// Relations supported by text fields.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TextRelation {
    Is,
    IsNot,
    In,
    NotIn,
    Contains,
    NotContains,
    StartsWith,
    EndsWith,
}

impl TextRelation {
    /// Valid relations reported in Shotgun text relation fault messages.
    const VALID: &'static [Relation] = &[
        Relation::Contains,
        Relation::NotContains,
        Relation::Is,
        Relation::IsNot,
        Relation::StartsWith,
        Relation::EndsWith,
        Relation::In,
        Relation::NotIn,
    ];

    /// Valid relations reported in Shotgun list/status_list relation fault messages.
    const LIST_VALID: &'static [Relation] =
        &[Relation::Is, Relation::IsNot, Relation::In, Relation::NotIn];

    /// Narrow a parsed relation to a supported text or list relation.
    fn from_parsed(relation: ParsedRelation<'_>, list_only: bool) -> Option<Self> {
        match relation {
            ParsedRelation::Known(Relation::Is) => Some(Self::Is),
            ParsedRelation::Known(Relation::IsNot) => Some(Self::IsNot),
            ParsedRelation::Known(Relation::In) => Some(Self::In),
            ParsedRelation::Known(Relation::NotIn) => Some(Self::NotIn),
            ParsedRelation::Known(Relation::Contains) if !list_only => Some(Self::Contains),
            ParsedRelation::Known(Relation::NotContains) if !list_only => Some(Self::NotContains),
            ParsedRelation::Known(Relation::StartsWith) if !list_only => Some(Self::StartsWith),
            ParsedRelation::Known(Relation::EndsWith) if !list_only => Some(Self::EndsWith),
            _ => None,
        }
    }
}

/// Calendar period granularity for `in_calendar_*` filters.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CalendarPeriod {
    Day,
    Week,
    Month,
    Year,
}

/// Relative or calendar date filter relations.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RelativeDateRelation {
    InLast,
    NotInLast,
    InNext,
    NotInNext,
    Calendar(CalendarPeriod),
}

/// Relations supported by date and datetime fields.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DateRelation {
    Is,
    IsNot,
    GreaterThan,
    LessThan,
    Between,
    In,
    NotIn,
    Relative(RelativeDateRelation),
}

impl DateRelation {
    /// Valid relations reported in Shotgun date and date_time relation fault messages.
    const VALID: &'static [Relation] = &[
        Relation::Is,
        Relation::IsNot,
        Relation::GreaterThan,
        Relation::LessThan,
        Relation::InLast,
        Relation::NotInLast,
        Relation::InNext,
        Relation::NotInNext,
        Relation::InCalendarWeek,
        Relation::InCalendarMonth,
        Relation::InCalendarDay,
        Relation::InCalendarYear,
        Relation::Between,
        Relation::In,
        Relation::NotIn,
    ];

    /// Narrow a parsed relation to a supported date/datetime relation.
    fn from_parsed(relation: ParsedRelation<'_>) -> Option<Self> {
        match relation {
            ParsedRelation::Known(Relation::Is) => Some(Self::Is),
            ParsedRelation::Known(Relation::IsNot) => Some(Self::IsNot),
            ParsedRelation::Known(Relation::GreaterThan) => Some(Self::GreaterThan),
            ParsedRelation::Known(Relation::LessThan) => Some(Self::LessThan),
            ParsedRelation::Known(Relation::Between) => Some(Self::Between),
            ParsedRelation::Known(Relation::In) => Some(Self::In),
            ParsedRelation::Known(Relation::NotIn) => Some(Self::NotIn),
            ParsedRelation::Known(Relation::InLast) => {
                Some(Self::Relative(RelativeDateRelation::InLast))
            }
            ParsedRelation::Known(Relation::NotInLast) => {
                Some(Self::Relative(RelativeDateRelation::NotInLast))
            }
            ParsedRelation::Known(Relation::InNext) => {
                Some(Self::Relative(RelativeDateRelation::InNext))
            }
            ParsedRelation::Known(Relation::NotInNext) => {
                Some(Self::Relative(RelativeDateRelation::NotInNext))
            }
            ParsedRelation::Known(Relation::InCalendarDay) => Some(Self::Relative(
                RelativeDateRelation::Calendar(CalendarPeriod::Day),
            )),
            ParsedRelation::Known(Relation::InCalendarWeek) => Some(Self::Relative(
                RelativeDateRelation::Calendar(CalendarPeriod::Week),
            )),
            ParsedRelation::Known(Relation::InCalendarMonth) => Some(Self::Relative(
                RelativeDateRelation::Calendar(CalendarPeriod::Month),
            )),
            ParsedRelation::Known(Relation::InCalendarYear) => Some(Self::Relative(
                RelativeDateRelation::Calendar(CalendarPeriod::Year),
            )),
            _ => None,
        }
    }
}

/// Relative date window units accepted by `in_last` / `in_next` filters.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RelativeDateUnit {
    Hour,
    Day,
    Week,
    Month,
    Year,
}

impl RelativeDateUnit {
    /// Parse a Shotgun relative date unit string.
    fn parse(raw: &str) -> ReadResult<Self> {
        match raw {
            "HOUR" => Ok(Self::Hour),
            "DAY" => Ok(Self::Day),
            "WEEK" => Ok(Self::Week),
            "MONTH" => Ok(Self::Month),
            "YEAR" => Ok(Self::Year),
            _ => Err(fault("Invalid relative date unit")),
        }
    }

    /// Convert a nonnegative count into the bounded SQLite modifier count and unit name.
    fn to_sqlite_modifier(self, count: i64) -> ReadResult<(i64, &'static str)> {
        let (scaled, unit, maximum) = match self {
            Self::Hour => (count, "hours", 8_760_000),
            Self::Day => (count, "days", 365_000),
            Self::Week => (
                count
                    .checked_mul(7)
                    .ok_or_else(|| fault("Relative date count is too large"))?,
                "days",
                365_000,
            ),
            Self::Month => (count, "months", 12_000),
            Self::Year => (count, "years", 1_000),
        };
        if scaled > maximum {
            return Err(fault("Relative date count is too large"));
        }
        Ok((scaled, unit))
    }
}

/// Relations supported by single-entity and multi-entity fields.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EntityRelation {
    Is,
    IsNot,
    In,
    NotIn,
    TypeIs,
    TypeIsNot,
    NameIs,
    NameContains,
    NameNotContains,
}

impl EntityRelation {
    /// Valid relations reported in Shotgun multi-entity relation fault messages.
    const MULTI_VALID: &'static [Relation] = &[
        Relation::Is,
        Relation::IsNot,
        Relation::NameContains,
        Relation::NameNotContains,
        Relation::NameIs,
        Relation::TypeIs,
        Relation::TypeIsNot,
        Relation::In,
        Relation::NotIn,
    ];

    /// Narrow a parsed relation to a supported entity/multi-entity relation.
    fn from_parsed(relation: ParsedRelation<'_>) -> Option<Self> {
        match relation {
            ParsedRelation::Known(Relation::Is) => Some(Self::Is),
            ParsedRelation::Known(Relation::IsNot) => Some(Self::IsNot),
            ParsedRelation::Known(Relation::In) => Some(Self::In),
            ParsedRelation::Known(Relation::NotIn) => Some(Self::NotIn),
            ParsedRelation::Known(Relation::TypeIs) => Some(Self::TypeIs),
            ParsedRelation::Known(Relation::TypeIsNot) => Some(Self::TypeIsNot),
            ParsedRelation::Known(Relation::NameIs) => Some(Self::NameIs),
            ParsedRelation::Known(Relation::NameContains) => Some(Self::NameContains),
            ParsedRelation::Known(Relation::NameNotContains) => Some(Self::NameNotContains),
            _ => None,
        }
    }
}

/// Relations supported by checkbox and image presence filters.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EqualityRelation {
    Is,
    IsNot,
}

impl EqualityRelation {
    /// Narrow a parsed relation to `is` or `is_not`.
    fn from_parsed(relation: ParsedRelation<'_>) -> Option<Self> {
        match relation {
            ParsedRelation::Known(Relation::Is) => Some(Self::Is),
            ParsedRelation::Known(Relation::IsNot) => Some(Self::IsNot),
            _ => None,
        }
    }
}

/// Sort direction for `ORDER BY` clauses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SortDirection {
    Asc,
    Desc,
}

impl SortDirection {
    /// Parse a Shotgun sort direction string.
    fn parse(raw: Option<&str>) -> ReadResult<Self> {
        match raw {
            Some("asc") => Ok(Self::Asc),
            Some("desc") => Ok(Self::Desc),
            _ => Err(fault("Invalid sort direction")),
        }
    }

    /// Return the SQL sort direction keyword.
    fn as_sql(self) -> &'static str {
        match self {
            Self::Asc => "ASC",
            Self::Desc => "DESC",
        }
    }
}

/// Whether a read returns active or retired records.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ReturnOnly {
    Active,
    Retired,
}

impl ReturnOnly {
    /// Parse a Shotgun `return_only` parameter value.
    fn parse(raw: Option<&str>) -> ReadResult<Self> {
        match raw {
            Some("active") => Ok(Self::Active),
            Some("retired") => Ok(Self::Retired),
            _ => Err(fault("Invalid return_only")),
        }
    }
}

/// A parsed filter tree: either a logical group or a leaf condition.
enum FilterNode<'a> {
    Group {
        operator: LogicalOperator,
        conditions: Vec<FilterNode<'a>>,
    },
    Condition {
        path: &'a str,
        relation: ParsedRelation<'a>,
        values: &'a [Value],
    },
}

impl<'a> FilterNode<'a> {
    /// Recursively parse a Shotgun filter JSON object into a typed filter tree.
    fn parse(value: &'a Value) -> ReadResult<Self> {
        if let Some(conditions) = value.as_array() {
            return Ok(Self::Group {
                operator: LogicalOperator::And,
                conditions: conditions
                    .iter()
                    .map(Self::parse)
                    .collect::<ReadResult<Vec<_>>>()?,
            });
        }
        if let Some(conditions) = value.get("conditions") {
            let conditions = conditions
                .as_array()
                .ok_or_else(|| fault("Filter conditions must be a list"))?;
            let operator =
                LogicalOperator::parse(value.get("logical_operator").and_then(Value::as_str))?;
            let conditions = conditions
                .iter()
                .map(Self::parse)
                .collect::<ReadResult<Vec<_>>>()?;
            return Ok(Self::Group {
                operator,
                conditions,
            });
        }
        let path = value
            .get("path")
            .and_then(Value::as_str)
            .ok_or_else(|| fault("Filter path must be a string"))?;
        let relation = value
            .get("relation")
            .and_then(Value::as_str)
            .ok_or_else(|| fault("Filter relation must be a string"))?;
        let values = value
            .get("values")
            .and_then(Value::as_array)
            .ok_or_else(|| fault("Filter values must be a list"))?;
        let relation = ParsedRelation::parse(relation);
        // The source compares an empty type name like null.
        let values = match relation {
            ParsedRelation::Known(Relation::TypeIs | Relation::TypeIsNot) if matches!(values.as_slice(), [Value::String(name)] if name.is_empty()) => {
                &[Value::Null]
            }
            _ => values.as_slice(),
        };
        Ok(Self::Condition {
            path,
            relation,
            values,
        })
    }

    /// Remove conditions on fields hidden from the caller, including empty groups.
    fn retain_visible(
        &mut self,
        permissions: &super::permissions::ReadPermissions,
        entity: &str,
    ) -> ReadResult<bool> {
        match self {
            Self::Condition { path, .. } => permissions.path_visible(entity, path),
            Self::Group { conditions, .. } => {
                let originally_empty = conditions.is_empty();
                let mut retained = Vec::with_capacity(conditions.len());
                for mut child in std::mem::take(conditions) {
                    if child.retain_visible(permissions, entity)? {
                        retained.push(child);
                    }
                }
                *conditions = retained;
                Ok(originally_empty || !conditions.is_empty())
            }
        }
    }
}

/// One validated sort specification.
struct SortSpec<'a> {
    field_name: &'a str,
    direction: SortDirection,
}

/// Validated positive paging parameters with precomputed non-overflowing offset.
struct PagingSpec {
    entities_per_page: i64,
    current_page: i64,
    offset: i64,
}

/// Supported variants of the server's `LATEST` additional filter preset.
#[derive(Clone, Copy)]
enum LatestPreset {
    VersionCreated,
    VersionPipeline,
    PublishedCreated,
    PublishedVersion,
    CutRevision,
}

/// Validated parameters for a Shotgun `read` JSON-RPC request.
struct ReadRequest<'a> {
    latest: Option<LatestPreset>,
    cut_shot_versions: Option<Option<i64>>,
    return_fields: Vec<&'a str>,
    filters: FilterNode<'a>,
    return_only: ReturnOnly,
    include_archived_projects: bool,
    sorts: Vec<SortSpec<'a>>,
    paging: PagingSpec,
}

impl<'a> ReadRequest<'a> {
    /// Parse request parameters that `validate::request` has already checked.
    fn parse(params: Option<&'a Value>) -> ReadResult<Self> {
        let params = params.ok_or_else(|| fault("Missing read parameters"))?;
        let entity_type = params
            .get("type")
            .and_then(Value::as_str)
            .ok_or_else(|| fault("Missing entity type"))?;
        let invalid_preset = || {
            fault(format!(
                "API read() Invalid additional filter preset provided: 
{}",
                ruby_value(params)
            ))
        };
        let mut latest = None;
        let mut cut_shot_versions = None;
        if let Some(raw) = params
            .get("additional_filter_presets")
            .filter(|v| !v.is_null())
        {
            let presets = raw.as_array().ok_or_else(invalid_preset)?;
            for preset in presets {
                match (
                    entity_type,
                    preset.get("preset_name").and_then(Value::as_str),
                ) {
                    ("Version", Some("CUT_SHOT_VERSIONS")) if cut_shot_versions.is_none() => {
                        let cut_id = preset.get("cut_id").and_then(|value| {
                            value
                                .as_i64()
                                .or_else(|| value.as_str().and_then(|s| s.parse().ok()))
                        });
                        cut_shot_versions = Some(cut_id);
                    }
                    (kind, Some("LATEST")) => {
                        latest = Some(
                            match (kind, preset.get("latest_by").and_then(Value::as_str)) {
                                ("Version", Some("ENTITIES_CREATED_AT")) => {
                                    LatestPreset::VersionCreated
                                }
                                (
                                    "Version",
                                    Some("BY_PIPELINE_STEP_NUMBER_AND_ENTITIES_CREATED_AT"),
                                ) => LatestPreset::VersionPipeline,
                                ("PublishedFile", Some("ENTITIES_CREATED_AT")) => {
                                    LatestPreset::PublishedCreated
                                }
                                ("PublishedFile", Some("VERSION_NUMBER")) => {
                                    LatestPreset::PublishedVersion
                                }
                                ("Cut", Some("REVISION_NUMBER")) => LatestPreset::CutRevision,
                                _ => return Err(invalid_preset()),
                            },
                        );
                    }
                    _ => return Err(invalid_preset()),
                }
            }
        }
        // Shotgun returns only `type` and `id` when no return fields are requested.
        let return_fields = match params.get("return_fields") {
            None => Vec::new(),
            Some(fields) => fields
                .as_array()
                .ok_or_else(|| fault("return_fields must be a list"))?
                .iter()
                .map(|value| value.as_str().ok_or_else(|| fault("Invalid return field")))
                .collect::<ReadResult<Vec<_>>>()?,
        };
        let filters = FilterNode::parse(
            params
                .get("filters")
                .ok_or_else(|| fault("Missing filters"))?,
        )?;
        let return_only = match params.get("return_only") {
            None => ReturnOnly::Active,
            Some(value) => ReturnOnly::parse(value.as_str())?,
        };
        // Ruby treats every value except `false` and `nil` as true; `nil` means the default.
        let include_archived_projects = !matches!(
            params.get("include_archived_projects"),
            Some(Value::Bool(false))
        );
        let mut sorts = Vec::new();
        if let Some(raw_sorts) = params.get("sorts").filter(|sorts| !sorts.is_null()) {
            for sort in raw_sorts.as_array().ok_or_else(|| fault("Invalid sorts"))? {
                let field_name = sort
                    .get("field_name")
                    .and_then(Value::as_str)
                    .ok_or_else(|| fault("Invalid sort field"))?;
                let direction =
                    SortDirection::parse(sort.get("direction").and_then(Value::as_str))?;
                sorts.push(SortSpec {
                    field_name,
                    direction,
                });
            }
        }
        let paging = params
            .get("paging")
            .ok_or_else(|| fault("Missing paging"))?;
        let entities_per_page = paging
            .get("entities_per_page")
            .and_then(Value::as_i64)
            .filter(|value| *value > 0)
            .ok_or_else(|| fault("Invalid page size"))?;
        let current_page = paging
            .get("current_page")
            .and_then(Value::as_i64)
            .filter(|value| *value > 0)
            .ok_or_else(|| fault("Invalid page"))?;
        let offset = (current_page - 1)
            .checked_mul(entities_per_page)
            .ok_or_else(|| fault("Page offset is too large"))?;
        Ok(Self {
            latest,
            cut_shot_versions,
            return_fields,
            filters,
            return_only,
            include_archived_projects,
            sorts,
            paging: PagingSpec {
                entities_per_page,
                current_page,
                offset,
            },
        })
    }
}

/// Resolve a requested field against the loaded schema instead of trusting SQL identifiers.
pub(super) fn field<'a>(entity: &'a Entity, name: &str) -> ReadResult<&'a Field> {
    entity
        .fields
        .get(name)
        .ok_or_else(|| fault(format!("Unknown field {name:?}")))
}

/// Resolve a stored scalar column, rejecting fields whose values cannot yet be returned.
pub(super) fn scalar_column<'a>(entity: &'a Entity, name: &str) -> ReadResult<&'a str> {
    if name == "id" {
        return Ok("id");
    }
    let field = field(entity, name)?;
    match &field.data_type {
        FieldType::Text(_)
        | FieldType::Checkbox(_)
        | FieldType::Number(_)
        | FieldType::Float(_)
        | FieldType::Currency(_)
        | FieldType::Duration(_)
        | FieldType::Percent(_)
        | FieldType::Timecode(_)
        | FieldType::List(_)
        | FieldType::StatusList(_)
        | FieldType::Date(_)
        | FieldType::DateTime(_)
        | FieldType::Color(_)
        | FieldType::EntityType(_)
        | FieldType::Jsonb(_)
        | FieldType::Url(_)
        | FieldType::Image(_)
        | FieldType::Serializable(_)
        | FieldType::Uuid(_)
        | FieldType::Password(_)
        | FieldType::Footage(_)
        | FieldType::SystemTaskType(_) => field
            .storage
            .scalar_column()
            .ok_or_else(|| fault(format!("Field {name:?} has no stored value"))),
        FieldType::Entity(_)
        | FieldType::MultiEntity(_)
        | FieldType::Addressing(_)
        | FieldType::TagList(_)
        | FieldType::Calculated(_)
        | FieldType::Summary(_)
        | FieldType::PivotColumn(_)
        | FieldType::UrlTemplate(_)
        | FieldType::Unknown(_) => Err(fault(format!("Reading field {name:?} is not implemented"))),
    }
}

/// Resolve the inferred connection and the two physical endpoint pairs.
pub(super) fn multi_route<'a>(
    schema: &'a Schema,
    owner: &str,
    name: &str,
    link: &'a Field,
) -> ReadResult<MultiRoute<'a>> {
    if let Some(route) = super::derived::route(schema, owner, name, link)? {
        return Ok(route);
    }
    stored_route(schema, owner, name, link)
}

/// Resolve a multi-entity field's route from its own metadata, ignoring any
/// narrower set of links Shotgun shows for it.
pub(super) fn stored_route<'a>(
    schema: &'a Schema,
    owner: &str,
    name: &str,
    link: &'a Field,
) -> ReadResult<MultiRoute<'a>> {
    let FieldType::MultiEntity(metadata) = &link.data_type else {
        return Err(fault("Not a multi-entity field"));
    };
    let symmetric = metadata
        .javascript_inverse_associations()?
        .is_some_and(|peers| peers.contains(&format!("{owner}.{name}").as_str()));
    let Some(join) = metadata.inferred_connection()? else {
        let Some((target, forward)) =
            crate::schema_clone::connections::single_reverse_route(schema, owner, name)?
        else {
            return Err(fault(format!("No connection routing for {owner}.{name}")));
        };
        let (target_name, target_entity) = schema
            .entities
            .get_key_value(&target)
            .ok_or_else(|| fault(format!("Missing reverse entity {target:?}")))?;
        let (kind, id) = entity_columns(field(target_entity, &forward)?)?;
        return Ok(MultiRoute {
            join: target_name,
            symmetric: false,
            reverse_columns: Some((kind, id)),
            source: None,
            source_type: "_fake_sg_reverse_source_type",
            source_id: "_fake_sg_reverse_source_id",
            target_type: "_fake_sg_reverse_target_type",
            target_id: "_fake_sg_reverse_target_id",
        });
    };
    let source = metadata
        .inferred_source_field()?
        .ok_or_else(|| fault("Connection source is missing"))?;
    let target = metadata
        .inferred_target_field()?
        .ok_or_else(|| fault("Connection target is missing"))?;
    let connection = schema
        .entities
        .get(join)
        .ok_or_else(|| fault(format!("Missing connection entity {join:?}")))?;
    let (source_type, source_id) = entity_columns(field(connection, source)?)?;
    let (target_type, target_id) = entity_columns(field(connection, target)?)?;
    Ok(MultiRoute {
        join,
        symmetric,
        reverse_columns: None,
        source: None,
        source_type,
        source_id,
        target_type,
        target_id,
    })
}

/// Read a symmetric relationship in both directions without duplicating self-links.
pub(super) fn route_source(route: &MultiRoute<'_>) -> String {
    if let Some(source) = &route.source {
        return source.clone();
    }
    let table = schema::quote(route.join);
    if let Some((kind, id)) = route.reverse_columns {
        return format!(
            "(SELECT id, {} AS {}, {} AS {}, '{}' AS {}, id AS {} FROM {table})",
            schema::quote(kind),
            schema::quote(route.source_type),
            schema::quote(id),
            schema::quote(route.source_id),
            route.join.replace('\'', "''"),
            schema::quote(route.target_type),
            schema::quote(route.target_id),
        );
    }
    if !route.symmetric {
        return table;
    }
    let source_type = schema::quote(route.source_type);
    let source_id = schema::quote(route.source_id);
    let target_type = schema::quote(route.target_type);
    let target_id = schema::quote(route.target_id);
    format!(
        "(SELECT id, {source_type}, {source_id}, {target_type}, {target_id} FROM {table}
          UNION ALL
          SELECT id, {target_type}, {target_id}, {source_type}, {source_id} FROM {table}
          WHERE NOT ({source_type} IS {target_type} AND {source_id} IS {target_id}))"
    )
}

/// Build the base connection-table subquery for the owning row at SQL `alias`.
fn multi_base_query(
    route: &MultiRoute<'_>,
    owner: &str,
    alias: &str,
    has_retired_table: bool,
) -> SqlExpr {
    let mut expr = SqlExpr::raw(format!(
        "SELECT 1 FROM {} c WHERE c.{} IS ",
        route_source(route),
        schema::quote(route.source_type),
    ));
    expr.push_param(SqlValue::Text(owner.to_owned()));
    expr.push_sql(&format!(
        " AND c.{} = {alias}.id",
        schema::quote(route.source_id)
    ));
    if has_retired_table {
        expr.push_sql(&connection_visibility(route, "c"));
    }
    expr
}

/// Hide retired reverse targets or connections with a retired endpoint.
pub(super) fn connection_visibility(route: &MultiRoute<'_>, alias: &str) -> String {
    if route.reverse_columns.is_some() {
        return format!(
            " AND NOT EXISTS (SELECT 1 FROM _fake_sg_retired_entities r WHERE r.entity_type = '{}' AND r.entity_id = {alias}.id)",
            route.join.replace('\'', "''"),
        );
    }
    format!(
        "{} AND NOT EXISTS (SELECT 1 FROM _fake_sg_retired_entities r WHERE \
         r.entity_type = {alias}.{} AND r.entity_id = {alias}.{})",
        target_visibility(route, alias),
        schema::quote(route.source_type),
        schema::quote(route.source_id),
    )
}

/// Hide retired Connections and links to retired records, but not a retired owner's links.
///
/// Writes use this, because Shotgun replaces a retired record's links as usual.
pub(super) fn target_visibility(route: &MultiRoute<'_>, alias: &str) -> String {
    if route.reverse_columns.is_some() {
        return connection_visibility(route, alias);
    }
    format!(
        " AND NOT EXISTS (SELECT 1 FROM _fake_sg_retired_entities r WHERE \
         (r.entity_type = '{}' AND r.entity_id = {alias}.id) OR \
         (r.entity_type = {alias}.{} AND r.entity_id = {alias}.{}))",
        route.join.replace('\'', "''"),
        schema::quote(route.target_type),
        schema::quote(route.target_id),
    )
}

/// Return the physical type and ID columns of a single-entity reference.
pub(super) fn entity_columns(field: &Field) -> ReadResult<(&str, &str)> {
    field
        .storage
        .entity_columns()
        .ok_or_else(|| fault("Entity field has incomplete storage columns"))
}

/// Return a target entity's cached display-name column or report missing metadata.
pub(super) fn display_column<'a>(schema: &'a Schema, kind: &str) -> ReadResult<&'a str> {
    let target = schema
        .entities
        .get(kind)
        .ok_or_else(|| fault(format!("Unknown linked entity type {kind:?}")))?;
    let display = field(target, "cached_display_name")?;
    display
        .storage
        .scalar_column()
        .ok_or_else(|| fault(format!("No cached display-name column for {kind:?}")))
}

/// Read a page of records, returning paging information expected by shotgun_api3.
///
/// With [`ReadStyle::Rest`], string filter values for numeric and
/// checkbox fields are converted first, as REST reads do.
pub(super) fn read(
    schema: &Schema,
    database: &Database,
    params: Option<&Value>,
    claim: Option<&super::identity::Claim>,
    style: ReadStyle,
) -> ReadResult<Value> {
    let coerced = match (style, params) {
        (ReadStyle::Rest, Some(params)) => {
            let mut params = params.clone();
            validate::coerce_filter_strings(schema, &mut params);
            Some(params)
        }
        _ => None,
    };
    let params = coerced.as_ref().or(params);
    let mut database = database.open_read_only()?;
    let transaction = database.transaction()?;
    super::write::initialize_actor(schema, &transaction, claim)?;
    super::user_state::initialize(&transaction)?;
    let result =
        read_in_transaction_with(schema, &transaction, params, VisibilityMode::Read, style)?;
    transaction.commit()?;
    Ok(result)
}

/// Register custom SQLite scalar functions required by Shotgun filter and read queries.
pub(super) fn register_read_functions(transaction: &Connection) -> ReadResult<()> {
    transaction.create_scalar_function(
        "fake_sg_lower",
        1,
        FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC,
        // Nulls stay null so sorts can still place them last.
        |context| {
            let value: Option<String> = context.get(0)?;
            Ok(value.map(|value| shotgun_lower(&value)))
        },
    )?;
    transaction.create_scalar_function(
        "fake_sg_sort_key",
        1,
        FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC,
        |context| {
            let value: Option<String> = context.get(0)?;
            Ok(value.map(|value| text_sort_key(&value)))
        },
    )?;
    transaction.create_scalar_function(
        "fake_sg_project_days",
        2,
        FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC,
        |context| {
            let start: Option<String> = context.get(0)?;
            let end: Option<String> = context.get(1)?;
            Ok(start
                .zip(end)
                .and_then(|(start, end)| super::derived::project_days(&start, &end)))
        },
    )?;
    for (name, contains) in [
        ("fake_sg_jsonb_equal", false),
        ("fake_sg_jsonb_contains", true),
    ] {
        transaction.create_scalar_function(
            name,
            2,
            FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC,
            move |context| {
                let left: String = context.get(0)?;
                let right: String = context.get(1)?;
                let left: Value = serde_json::from_str(&left)
                    .map_err(|error| rusqlite::Error::UserFunctionError(Box::new(error)))?;
                let right: Value = serde_json::from_str(&right)
                    .map_err(|error| rusqlite::Error::UserFunctionError(Box::new(error)))?;
                let result = if contains {
                    jsonb_contains(&left, &right)
                } else {
                    jsonb_equal(&left, &right)
                };
                result.map_err(rusqlite::Error::UserFunctionError)
            },
        )?;
    }
    Ok(())
}

/// Check whether the database has the `_fake_sg_retired_entities` tracking table.
pub(super) fn has_retired_table(transaction: &Connection) -> ReadResult<bool> {
    let exists: bool = transaction.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='_fake_sg_retired_entities')",
        [],
        |row| row.get(0),
    )?;
    Ok(exists)
}

/// Return the sorted list of enabled, API-visible entity type names for fault messages.
pub(super) fn valid_entity_types(schema: &Schema, prefs: &SitePreferences) -> Vec<Value> {
    schema
        .entities
        .iter()
        .filter(|(etype, entity)| {
            entity.official_schema.is_some() && prefs.is_entity_enabled(etype)
        })
        .map(|(etype, _)| Value::String(etype.clone()))
        .collect()
}

/// Select which visibility checks apply to a read or a mutation result.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum VisibilityMode {
    /// Apply ordinary record and linked-entity visibility.
    Read,
    /// Omit conditional record visibility from a create result.
    CreateResult,
    /// Return an updated record and its single links even if they are no longer visible.
    UpdateResult,
    /// Read a record created on the caller's behalf, such as a `tag_list` or
    /// upload Tag, without the caller's permissions.
    Internal,
}

/// Read every matching record of a request, one page at a time.
///
/// The request is a client-style read payload without `paging`. Features
/// built on reads, such as note threads and page exports, use this to collect
/// all rows without the client's page size limit.
pub(super) fn read_all(
    schema: &Schema,
    transaction: &Connection,
    mut request: Value,
    visibility: VisibilityMode,
) -> ReadResult<Vec<Map<String, Value>>> {
    const PAGE_SIZE: usize = 5000;
    let mut records = Vec::new();
    for page in 1.. {
        request["paging"] = json!({"entities_per_page": PAGE_SIZE, "current_page": page});
        let result = read_in_transaction(schema, transaction, Some(&request), visibility)?;
        let rows = result
            .get("entities")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let count = rows.len();
        records.extend(rows.into_iter().filter_map(|row| match row {
            Value::Object(object) => Some(object),
            _ => None,
        }));
        if count < PAGE_SIZE {
            break;
        }
    }
    Ok(records)
}

/// Read using an existing transaction so writes can project their uncommitted results.
pub(super) fn read_in_transaction(
    schema: &Schema,
    transaction: &Connection,
    params: Option<&Value>,
    visibility: VisibilityMode,
) -> ReadResult<Value> {
    read_in_transaction_with(schema, transaction, params, visibility, ReadStyle::JsonRpc)
}

/// Read in an existing transaction, choosing how string filter values are checked.
fn read_in_transaction_with(
    schema: &Schema,
    transaction: &Connection,
    params: Option<&Value>,
    visibility: VisibilityMode,
    style: ReadStyle,
) -> ReadResult<Value> {
    register_read_functions(transaction)?;
    let prefs = SitePreferences::load(transaction)?;
    let translated = match style {
        ReadStyle::JsonRpc => translate_filters(schema, transaction, &prefs, params)?,
        ReadStyle::Rest => None,
    };
    let params = translated.as_ref().or(params);
    let (name, entity, deferred) = validate::request(schema, &prefs, params, style)?;
    let permissions = if visibility == VisibilityMode::Internal {
        None
    } else {
        super::permissions::ReadPermissions::load(schema, transaction)?
    };
    if let Some(permissions) = &permissions
        && let Some(rule) = permissions.entity_rule(name)?
    {
        return Err(permissions.entity_fault(name, rule)?);
    }
    for (path, error) in deferred.messages {
        if let (Some(permissions), Some(path)) = (&permissions, path)
            && !permissions.path_visible(name, &path)?
        {
            continue;
        }
        return Err(error);
    }
    let has_retired_table: bool = transaction.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='_fake_sg_retired_entities')",
        [],
        |row| row.get(0),
    )?;
    for (path, kind, id) in &deferred.references {
        if let (Some(permissions), Some(path)) = (&permissions, path)
            && !permissions.path_visible(name, path)?
        {
            continue;
        }
        let exists = SqlExpr::wrap("SELECT ", active_entity(kind, *id, has_retired_table), "");
        if transaction.query_row(&exists.sql, params_from_iter(&exists.params), |row| {
            row.get::<_, bool>(0)
        })? {
            return Err(validate::crud_error(name));
        }
    }
    let mut request = ReadRequest::parse(params)?;
    let translate_tag_list = style == ReadStyle::JsonRpc
        && prefs.enable_tag_list_translation()
        && entity.fields.contains_key("tags");
    if let Some(permissions) = &permissions {
        if !request.filters.retain_visible(permissions, name)? {
            request.filters = FilterNode::Group {
                operator: LogicalOperator::And,
                conditions: Vec::new(),
            };
        }
        // A translated `tag_list` is visible exactly when `tags` is.
        let mut visible = Vec::with_capacity(request.return_fields.len());
        for field in &request.return_fields {
            let path = if translate_tag_list && *field == "tag_list" {
                "tags"
            } else {
                field
            };
            if permissions.path_visible(name, path)? {
                visible.push(*field);
            }
        }
        request.return_fields = visible;
        let mut visible_sorts = Vec::with_capacity(request.sorts.len());
        for sort in std::mem::take(&mut request.sorts) {
            if permissions.path_visible(name, sort.field_name)? {
                visible_sorts.push(sort);
            }
        }
        request.sorts = visible_sorts;
    }
    let requested_tag_list = translate_tag_list && request.return_fields.contains(&"tag_list");
    // The source silently omits plain return fields that the entity does not have.
    request.return_fields.retain(|field_name| {
        if *field_name == "tag_list" {
            return translate_tag_list;
        }
        if *field_name == "tags" && requested_tag_list {
            return false;
        }
        field_name.contains('.') || *field_name == "id" || entity.fields.contains_key(*field_name)
    });
    let offset = params
        .and_then(|params| params.get("local_timezone_offset"))
        .and_then(Value::as_i64)
        .filter(|_| style == ReadStyle::Rest);
    let clock: String = match offset {
        Some(hours) => transaction.query_row(
            "SELECT datetime('now', ?1) || ?2",
            (format!("{hours:+} hours"), format!("{hours:+03}:00")),
            |row| row.get(0),
        )?,
        None => transaction.query_row("SELECT datetime('now')", [], |row| row.get(0))?,
    };
    let image_view = super::image_source::View::from_params(params);

    let mut select_columns = vec![SqlExpr::raw("t.id")];
    let mut fields = Vec::with_capacity(request.return_fields.len());
    // REST reads report dotted fields that could not follow their links.
    let mut bubble_columns: Vec<(&str, usize)> = Vec::new();
    for &field_name in &request.return_fields {
        if field_name == "tag_list" && translate_tag_list {
            let tags_field = field(entity, "tags")?;
            multi_route(schema, name, "tags", tags_field)?;
            fields.push(Projection::TagList { field: tags_field });
        } else if field_name.contains('.') {
            // The source leaves out dotted fields it cannot read through single-entity links.
            let Ok(mut dotted) = dotted::DottedPath::resolve(schema, name, entity, field_name)?
            else {
                continue;
            };
            if dotted.has_multi_hop() || !dotted.all_allowed() {
                continue;
            }
            if let Some(permissions) = &permissions {
                dotted.hide_denied_entities(permissions, schema, &clock, has_retired_table)?;
            }
            if style == ReadStyle::Rest {
                bubble_columns.push((field_name, select_columns.len()));
                select_columns.push(dotted::bubble_status(&dotted.hops, "t", has_retired_table)?);
            }
            let (target, leaf) = (dotted.entity, dotted.leaf);
            match dotted.leaf_type()? {
                _ if super::image_source::computed(target, leaf)? => {
                    let target_id_index = select_columns.len();
                    select_columns.push(dotted::scalar_through(
                        &dotted.hops,
                        "t",
                        "id",
                        has_retired_table,
                    )?);
                    fields.push(Projection::DottedComputed {
                        name: field_name,
                        target_name: dotted.owner,
                        target,
                        leaf,
                        target_id_index,
                    });
                }
                Some(FieldType::Entity(_)) => {
                    let (kind, id) = entity_columns(field(target, leaf)?)?;
                    let type_index = select_columns.len();
                    select_columns.push(dotted::scalar_through(
                        &dotted.hops,
                        "t",
                        kind,
                        has_retired_table,
                    )?);
                    let id_index = select_columns.len();
                    select_columns.push(dotted::scalar_through(
                        &dotted.hops,
                        "t",
                        id,
                        has_retired_table,
                    )?);
                    fields.push(Projection::Entity {
                        name: field_name,
                        type_index,
                        id_index,
                    });
                }
                Some(FieldType::MultiEntity(_)) => {
                    let link = field(target, leaf)?;
                    multi_route(schema, dotted.owner, leaf, link)?;
                    let id_index = select_columns.len();
                    select_columns.push(dotted::scalar_through(
                        &dotted.hops,
                        "t",
                        "id",
                        has_retired_table,
                    )?);
                    fields.push(Projection::DottedMulti {
                        name: field_name,
                        owner: dotted.owner,
                        leaf,
                        field: link,
                        id_index,
                    });
                }
                Some(FieldType::Password(_)) => {
                    let column_index = select_columns.len();
                    select_columns.push(dotted::scalar_through(
                        &dotted.hops,
                        "t",
                        "id",
                        has_retired_table,
                    )?);
                    fields.push(Projection::Dotted {
                        name: field_name,
                        owner: dotted.owner,
                        target,
                        leaf,
                        column_index,
                    });
                }
                Some(FieldType::PivotColumn(_)) => {
                    fields.push(Projection::PivotColumn { name: field_name });
                }
                Some(
                    FieldType::Summary(_) | FieldType::Calculated(_) | FieldType::UrlTemplate(_),
                ) => {
                    let target_id_index = select_columns.len();
                    select_columns.push(dotted::scalar_through(
                        &dotted.hops,
                        "t",
                        "id",
                        has_retired_table,
                    )?);
                    fields.push(Projection::DottedComputed {
                        name: field_name,
                        target_name: dotted.owner,
                        target,
                        leaf,
                        target_id_index,
                    });
                }
                _ => {
                    let column_index = select_columns.len();
                    select_columns.push(dotted::shown_through(
                        schema,
                        &dotted.hops,
                        "t",
                        (dotted.owner, target, leaf),
                        has_retired_table,
                    )?);
                    fields.push(Projection::Dotted {
                        name: field_name,
                        owner: dotted.owner,
                        target,
                        leaf,
                        column_index,
                    });
                }
            }
        } else if field_name == "id" {
            let column_index = select_columns.len();
            select_columns.push(SqlExpr::raw(format!("t.{}", schema::quote("id"))));
            fields.push(Projection::Scalar {
                name: field_name,
                column_index,
            });
        } else {
            let target_field = field(entity, field_name)?;
            match &target_field.data_type {
                _ if super::image_source::computed(entity, field_name)? => {
                    fields.push(Projection::Image { name: field_name });
                }
                FieldType::Entity(_) => {
                    let (kind, id) = entity_columns(target_field)?;
                    let type_index = select_columns.len();
                    select_columns.push(SqlExpr::raw(format!("t.{}", schema::quote(kind))));
                    let id_index = select_columns.len();
                    select_columns.push(SqlExpr::raw(format!("t.{}", schema::quote(id))));
                    fields.push(Projection::Entity {
                        name: field_name,
                        type_index,
                        id_index,
                    });
                }
                FieldType::MultiEntity(_) => {
                    multi_route(schema, name, field_name, target_field)?;
                    fields.push(Projection::Multi {
                        name: field_name,
                        field: target_field,
                    });
                }
                FieldType::Password(_) => {
                    fields.push(Projection::Password { name: field_name });
                }
                FieldType::PivotColumn(_) => {
                    fields.push(Projection::PivotColumn { name: field_name });
                }
                FieldType::Summary(metadata) => {
                    fields.push(Projection::Summary {
                        name: field_name,
                        metadata,
                    });
                }
                FieldType::Calculated(metadata) => {
                    fields.push(Projection::Calculated {
                        name: field_name,
                        metadata,
                    });
                }
                FieldType::UrlTemplate(metadata) => {
                    fields.push(Projection::UrlTemplate {
                        name: field_name,
                        metadata,
                    });
                }
                _ => {
                    let column_index = select_columns.len();
                    select_columns.push(SqlExpr::raw(dotted::shown_sql(
                        schema, name, entity, field_name, "t",
                    )?));
                    fields.push(Projection::Scalar {
                        name: field_name,
                        column_index,
                    });
                }
            }
        }
    }

    let table = schema::quote(name);
    let expression = filter(
        schema,
        name,
        entity,
        &request.filters,
        &clock,
        has_retired_table,
        &prefs,
    )?;
    let retired = request.return_only == ReturnOnly::Retired;
    let retirement = if has_retired_table {
        let mut expr = SqlExpr::raw(if retired {
            "EXISTS (SELECT 1 FROM _fake_sg_retired_entities r WHERE r.entity_type = "
        } else {
            "NOT EXISTS (SELECT 1 FROM _fake_sg_retired_entities r WHERE r.entity_type = "
        });
        expr.push_param(SqlValue::Text(name.to_owned()));
        expr.push_sql(" AND r.entity_id = t.id)");
        expr
    } else if retired {
        SqlExpr::raw("0")
    } else {
        SqlExpr::raw("1")
    };
    let archived =
        archived_project_predicate(schema, name, entity, request.include_archived_projects)?;
    let mut predicate = SqlExpr::raw("(");
    predicate.push_expr(expression);
    predicate.push_sql(") AND (");
    predicate.push_expr(retirement);
    predicate.push_sql(") AND (");
    predicate.push_expr(archived);
    predicate.push_sql(")");
    if let Some(condition) = permissions
        .as_ref()
        .map(|permissions| match visibility {
            VisibilityMode::Read => permissions.condition(schema, name, &clock, has_retired_table),
            VisibilityMode::CreateResult => {
                permissions.project_condition(schema, name, has_retired_table)
            }
            VisibilityMode::UpdateResult | VisibilityMode::Internal => Ok(None),
        })
        .transpose()?
        .flatten()
    {
        predicate.push_sql(" AND (");
        predicate.push_expr(condition);
        predicate.push_sql(")");
    }
    // The source hides draft Notes from searches, including their author's.
    if name == "Note"
        && params.and_then(|params| params.get("_fake_sg_include_drafts"))
            != Some(&Value::Bool(true))
        && let Some(column) = entity
            .fields
            .get("publish_status")
            .and_then(|field| field.storage.scalar_column())
    {
        predicate.push_sql(&format!(" AND t.{} IS NOT 'draft'", schema::quote(column)));
    }
    if let Some(cut_id) = request.cut_shot_versions {
        predicate.push_sql(" AND (");
        predicate.push_expr(cut_shot_versions_filter(
            schema,
            entity,
            cut_id,
            has_retired_table,
        )?);
        predicate.push_sql(")");
    }
    if let Some(preset) = request.latest {
        let latest = latest_preset_filter(
            schema,
            entity,
            &table,
            preset,
            &predicate,
            has_retired_table,
        )?;
        predicate.push_sql(" AND (");
        predicate.push_expr(latest);
        predicate.push_sql(")");
    }

    let mut count_query = SqlExpr::raw(format!("SELECT count(*) FROM {table} t WHERE "));
    count_query.push_expr(predicate.clone());
    let count: i64 = transaction.query_row(
        &count_query.sql,
        params_from_iter(&count_query.params),
        |row| row.get(0),
    )?;

    // Shotgun puts nulls last in both directions and breaks ties by ascending ID.
    let mut has_calculated_sort = false;
    let mut sort_exprs: Vec<Option<SqlExpr>> = Vec::with_capacity(request.sorts.len());
    let mut order = Vec::new();
    for sort in &request.sorts {
        match entity
            .fields
            .get(sort.field_name)
            .map(|field| &field.data_type)
        {
            // Shotgun silently ignores ordering on summary fields.
            Some(FieldType::Summary(_)) => {
                sort_exprs.push(None);
                continue;
            }
            Some(FieldType::Calculated(_)) => {
                has_calculated_sort = true;
                sort_exprs.push(None);
                continue;
            }
            _ => {}
        }
        let Some(expression) = sort_expression(
            schema,
            name,
            entity,
            sort.field_name,
            sort.direction,
            "t",
            0,
            has_retired_table,
        )?
        else {
            sort_exprs.push(None);
            continue;
        };
        sort_exprs.push(Some(expression.clone()));
        let mut key = SqlExpr::wrap("(", expression.clone(), ") IS NULL, (");
        key.push_expr(expression);
        key.push_sql(&format!(") {}", sort.direction.as_sql()));
        order.push(key);
    }
    order.push(SqlExpr::raw("t.id ASC"));
    // When sorting in memory for a calculated field, evaluate all non-calculated sort
    // expressions (including dotted, entity, multi-entity, and text collation sorts) in SQL.
    let mut sort_key_columns: Vec<Option<usize>> = Vec::new();
    if has_calculated_sort {
        sort_key_columns.reserve(sort_exprs.len());
        for expr in sort_exprs {
            if let Some(expr) = expr {
                let col_idx = select_columns.len();
                select_columns.push(expr);
                sort_key_columns.push(Some(col_idx));
            } else {
                sort_key_columns.push(None);
            }
        }
    }
    let size = request.paging.entities_per_page;
    let page = request.paging.current_page;
    let offset = request.paging.offset;

    let mut select_query = SqlExpr::raw("SELECT ");
    select_query.push_expr(SqlExpr::join(select_columns, ", "));
    select_query.push_sql(&format!(" FROM {table} t WHERE "));
    select_query.push_expr(predicate);
    select_query.push_sql(" ORDER BY ");
    select_query.push_expr(SqlExpr::join(order, ", "));
    if !has_calculated_sort {
        select_query.push_sql(" LIMIT ");
        select_query.push_param(SqlValue::Integer(size));
        select_query.push_sql(" OFFSET ");
        select_query.push_param(SqlValue::Integer(offset));
    }

    let mut entities = Vec::new();
    let mut row_statuses: Vec<Vec<(&str, String)>> = Vec::new();
    let mut sort_keys: Vec<(i64, Vec<SqlValue>)> = Vec::new();
    let filter_links = |mut value: Value| -> ReadResult<Value> {
        if let Some(permissions) = &permissions {
            permissions.filter_links(schema, transaction, &mut value, &clock, has_retired_table)?;
        }
        Ok(value)
    };
    {
        let mut statement = transaction.prepare(&select_query.sql)?;
        let mut rows = statement.query(params_from_iter(&select_query.params))?;
        while let Some(row) = rows.next()? {
            let record_id: i64 = row.get(0)?;
            let mut record = Map::from_iter([
                ("type".into(), Value::String(name.to_owned())),
                ("id".into(), json!(record_id)),
            ]);
            for projection in &fields {
                match projection {
                    Projection::Scalar {
                        name: field_name,
                        column_index,
                    } => {
                        let value: SqlValue = row.get(*column_index)?;
                        if let Some(value) = super::derived::present(name, field_name, &value) {
                            record.insert((*field_name).into(), value);
                            continue;
                        }
                        if crate::credentials::is_script_key(name, field_name) {
                            record.insert((*field_name).into(), script_key_mask(&value));
                            continue;
                        }
                        let data_type = if *field_name == "id" {
                            None
                        } else {
                            Some(&field(entity, field_name)?.data_type)
                        };
                        record.insert(
                            (*field_name).into(),
                            decode_scalar_value(
                                schema,
                                transaction,
                                field_name,
                                data_type,
                                value,
                                &prefs,
                            )?,
                        );
                    }
                    Projection::Dotted {
                        name: field_name,
                        owner,
                        target,
                        leaf,
                        column_index,
                    } => {
                        let value: SqlValue = row.get(*column_index)?;
                        if let Some(value) = super::derived::present(owner, leaf, &value) {
                            record.insert((*field_name).into(), value);
                            continue;
                        }
                        if schema
                            .entities
                            .get(crate::credentials::SCRIPT_KEY_ENTITY)
                            .is_some_and(|scripts| std::ptr::eq(scripts, *target))
                            && crate::credentials::is_script_key(
                                crate::credentials::SCRIPT_KEY_ENTITY,
                                leaf,
                            )
                        {
                            record.insert((*field_name).into(), script_key_mask(&value));
                            continue;
                        }
                        let data_type = if *leaf == "id" {
                            None
                        } else {
                            Some(&field(target, leaf)?.data_type)
                        };
                        record.insert(
                            (*field_name).into(),
                            decode_scalar_value(
                                schema,
                                transaction,
                                field_name,
                                data_type,
                                value,
                                &prefs,
                            )?,
                        );
                    }
                    Projection::Entity {
                        name: field_name,
                        type_index,
                        id_index,
                    } => {
                        let kind: Option<String> = row.get(*type_index)?;
                        let id: Option<i64> = row.get(*id_index)?;
                        let value = match (kind, id) {
                            (None, None) => Value::Null,
                            (Some(kind), Some(id)) => {
                                let denied = if visibility != VisibilityMode::UpdateResult
                                    && let Some(permissions) = &permissions
                                {
                                    !permissions.record_visible(
                                        schema,
                                        transaction,
                                        &kind,
                                        id,
                                        &clock,
                                        has_retired_table,
                                    )?
                                } else {
                                    false
                                };
                                let retired = has_retired_table && transaction.query_row(
                                    "SELECT EXISTS(SELECT 1 FROM _fake_sg_retired_entities WHERE entity_type = ?1 AND entity_id = ?2)",
                                    (&kind, id),
                                    |row| row.get::<_, bool>(0),
                                )?;
                                if retired || denied {
                                    Value::Null
                                } else {
                                    let display =
                                        lookup_display_name(schema, transaction, &kind, id)?;
                                    json!({"id": id, "name": display, "type": kind})
                                }
                            }
                            _ => {
                                return Err(fault(format!(
                                    "Invalid stored reference for {field_name:?}"
                                )));
                            }
                        };
                        record.insert((*field_name).into(), value);
                    }
                    Projection::DottedMulti {
                        name: field_name,
                        owner,
                        leaf,
                        field: link,
                        id_index,
                    } => {
                        let owner_id: Option<i64> = row.get(*id_index)?;
                        let value = match owner_id {
                            Some(owner_id) => multi_values(
                                schema,
                                transaction,
                                owner,
                                owner_id,
                                leaf,
                                link,
                                has_retired_table,
                            )?,
                            None => Value::Null,
                        };
                        record.insert((*field_name).into(), filter_links(value)?);
                    }
                    Projection::Multi {
                        name: field_name,
                        field: link,
                    } => {
                        record.insert(
                            (*field_name).into(),
                            filter_links(multi_values(
                                schema,
                                transaction,
                                name,
                                record_id,
                                field_name,
                                link,
                                has_retired_table,
                            )?)?,
                        );
                    }
                    Projection::TagList { field: link } => {
                        let tags = filter_links(multi_values(
                            schema,
                            transaction,
                            name,
                            record_id,
                            "tags",
                            link,
                            has_retired_table,
                        )?)?;
                        let names = tags
                            .as_array()
                            .map(|items| {
                                items
                                    .iter()
                                    .filter_map(|item| item.get("name").cloned())
                                    .collect::<Vec<_>>()
                            })
                            .unwrap_or_default();
                        record.insert("tag_list".into(), Value::Array(names));
                    }
                    Projection::Password { name: field_name } => {
                        record.insert((*field_name).into(), Value::String("*******".to_owned()));
                    }
                    Projection::Image { name: field_name } => {
                        record.insert(
                            (*field_name).into(),
                            super::image_source::evaluate(
                                schema,
                                transaction,
                                name,
                                record_id,
                                field_name,
                                image_view,
                                &clock,
                                has_retired_table,
                            )?,
                        );
                    }
                    Projection::PivotColumn { name: field_name } => {
                        record.insert((*field_name).into(), Value::Null);
                    }
                    Projection::Summary {
                        name: field_name,
                        metadata,
                    } => {
                        record.insert(
                            (*field_name).into(),
                            super::computed::evaluate_summary(
                                schema,
                                transaction,
                                name,
                                record_id,
                                metadata,
                                &clock,
                                has_retired_table,
                                request.include_archived_projects,
                            )?,
                        );
                    }
                    Projection::Calculated {
                        name: field_name,
                        metadata,
                    } => {
                        record.insert(
                            (*field_name).into(),
                            super::computed::evaluate_calculated(
                                schema,
                                transaction,
                                name,
                                entity,
                                record_id,
                                field_name,
                                metadata,
                                &clock,
                                has_retired_table,
                                request.include_archived_projects,
                            )?,
                        );
                    }
                    Projection::UrlTemplate {
                        name: field_name,
                        metadata,
                    } => {
                        record.insert(
                            (*field_name).into(),
                            super::url_template::evaluate(
                                schema,
                                transaction,
                                name,
                                entity,
                                record_id,
                                metadata,
                                &clock,
                                has_retired_table,
                                request.include_archived_projects,
                            )?,
                        );
                    }
                    Projection::DottedComputed {
                        name: field_name,
                        target_name,
                        target,
                        leaf,
                        target_id_index,
                    } => {
                        let target_id: Option<i64> = row.get(*target_id_index)?;
                        let value = match target_id {
                            None => Value::Null,
                            Some(target_id) if super::image_source::computed(target, leaf)? => {
                                super::image_source::evaluate(
                                    schema,
                                    transaction,
                                    target_name,
                                    target_id,
                                    leaf,
                                    image_view,
                                    &clock,
                                    has_retired_table,
                                )?
                            }
                            Some(target_id) => match &field(target, leaf)?.data_type {
                                FieldType::Summary(metadata) => super::computed::evaluate_summary(
                                    schema,
                                    transaction,
                                    target_name,
                                    target_id,
                                    metadata,
                                    &clock,
                                    has_retired_table,
                                    request.include_archived_projects,
                                )?,
                                FieldType::Calculated(metadata) => {
                                    super::computed::evaluate_calculated(
                                        schema,
                                        transaction,
                                        target_name,
                                        target,
                                        target_id,
                                        leaf,
                                        metadata,
                                        &clock,
                                        has_retired_table,
                                        request.include_archived_projects,
                                    )?
                                }
                                FieldType::UrlTemplate(metadata) => super::url_template::evaluate(
                                    schema,
                                    transaction,
                                    target_name,
                                    target,
                                    target_id,
                                    metadata,
                                    &clock,
                                    has_retired_table,
                                    request.include_archived_projects,
                                )?,
                                _ => Value::Null,
                            },
                        };
                        record.insert((*field_name).into(), value);
                    }
                }
            }
            if has_calculated_sort {
                let mut keys = Vec::with_capacity(request.sorts.len());
                for (sort_idx, sort) in request.sorts.iter().enumerate() {
                    if let Some(col_idx) = sort_key_columns[sort_idx] {
                        keys.push(row.get::<_, SqlValue>(col_idx)?);
                    } else if let Some(FieldType::Calculated(metadata)) = entity
                        .fields
                        .get(sort.field_name)
                        .map(|field| &field.data_type)
                    {
                        let computed = super::computed::evaluate_calculated(
                            schema,
                            transaction,
                            name,
                            entity,
                            record_id,
                            sort.field_name,
                            metadata,
                            &clock,
                            has_retired_table,
                            request.include_archived_projects,
                        )?;
                        keys.push(json_to_sort_sql_value(&computed));
                    } else {
                        keys.push(SqlValue::Null);
                    }
                }
                sort_keys.push((record_id, keys));
            }
            let mut statuses = Vec::new();
            for &(field_name, column_index) in &bubble_columns {
                if let Some(status) = row.get::<_, Option<String>>(column_index)? {
                    statuses.push((field_name, status));
                }
            }
            row_statuses.push(statuses);
            entities.push(Value::Object(record));
        }
    }
    if has_calculated_sort {
        let mut indices: Vec<usize> = (0..entities.len()).collect();
        indices.sort_by(|&a, &b| {
            for (idx, sort) in request.sorts.iter().enumerate() {
                let ord =
                    compare_sort_values(&sort_keys[a].1[idx], &sort_keys[b].1[idx], sort.direction);
                if ord.is_ne() {
                    return ord;
                }
            }
            sort_keys[a].0.cmp(&sort_keys[b].0)
        });
        let start = usize::try_from(offset)
            .unwrap_or(usize::MAX)
            .min(indices.len());
        let end = start
            .saturating_add(usize::try_from(size).unwrap_or(0))
            .min(indices.len());
        let mut slots: Vec<Option<Value>> = entities.into_iter().map(Some).collect();
        entities = indices[start..end]
            .iter()
            .filter_map(|&idx| slots[idx].take())
            .collect();
        row_statuses = indices[start..end]
            .iter()
            .map(|&idx| std::mem::take(&mut row_statuses[idx]))
            .collect();
    }
    let mut result = json!({
        "entities": entities,
        "paging_info": {
            "entity_count": count,
            "current_page": page,
            "page_count": if count <= 0 { 0 } else { (count - 1) / size + 1 },
            "has_next_page": offset.checked_add(size).is_some_and(|end| count > end)
        }
    });
    if style == ReadStyle::Rest {
        // Rows are listed by their index in the page, per field in request order.
        let mut statuses = Map::new();
        for &(field_name, _) in &bubble_columns {
            let rows: Vec<Value> = row_statuses
                .iter()
                .enumerate()
                .flat_map(|(index, statuses)| {
                    statuses
                        .iter()
                        .filter(|(name, _)| *name == field_name)
                        .map(move |(_, status)| json!([index, status]))
                })
                .collect();
            if !rows.is_empty() {
                statuses.insert(field_name.to_owned(), Value::Array(rows));
            }
        }
        result["statuses"] = Value::Object(statuses);
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    //! Exercise relative date SQL with a fixed clock and boundary values.

    use super::filter::relative_date_filter;
    use super::*;

    /// Run one generated relative-date expression against known nullable dates.
    fn matching_dates(
        relation: RelativeDateRelation,
        values: &[Value],
        clock: &str,
    ) -> Vec<Option<String>> {
        let database = Connection::open_in_memory().unwrap();
        database
            .execute_batch(
                "CREATE TABLE dates (value TEXT);
                 INSERT INTO dates VALUES
                   ('2024-02-28'), ('2024-02-29'), ('2024-03-30'),
                   ('2024-03-31'), ('2024-04-01'), (NULL);",
            )
            .unwrap();
        let expression =
            relative_date_filter(&SqlExpr::raw("value"), relation, values, clock, false).unwrap();
        let mut statement = database
            .prepare(&format!(
                "SELECT value FROM dates WHERE {} ORDER BY value",
                expression.sql
            ))
            .unwrap();
        statement
            .query_map(params_from_iter(&expression.params), |row| row.get(0))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap()
    }

    /// Relative windows include their endpoints and negative filters include nulls.
    #[test]
    fn relative_date_windows() {
        let clock = "2024-03-31 12:00:00";
        let values = [json!(1), json!("MONTH")];
        assert_eq!(
            matching_dates(RelativeDateRelation::InLast, &values, clock),
            vec![
                Some("2024-02-29".into()),
                Some("2024-03-30".into()),
                Some("2024-03-31".into())
            ]
        );
        assert_eq!(
            matching_dates(RelativeDateRelation::NotInLast, &values, clock),
            vec![None, Some("2024-02-28".into()), Some("2024-04-01".into())]
        );
        assert_eq!(
            matching_dates(
                RelativeDateRelation::InNext,
                &[json!(1), json!("DAY")],
                clock
            ),
            vec![Some("2024-03-31".into()), Some("2024-04-01".into())]
        );
    }

    /// Empty windows match nothing, and their negations match every record.
    #[test]
    fn zero_width_date_windows() {
        let clock = "2024-03-31 12:00:00";
        for unit in ["HOUR", "DAY", "WEEK", "MONTH", "YEAR"] {
            let values = [json!(0), json!(unit)];
            for (relation, count) in [
                (RelativeDateRelation::InLast, 0),
                (RelativeDateRelation::InNext, 0),
                (RelativeDateRelation::NotInLast, 6),
                (RelativeDateRelation::NotInNext, 6),
            ] {
                assert_eq!(matching_dates(relation, &values, clock).len(), count);
            }
        }
    }

    /// Calendar days follow the clock's offset, and dates are compared as they are.
    #[test]
    fn calendar_days_follow_local_offsets() {
        let database = Connection::open_in_memory().unwrap();
        let matches = |clock: &str, day: i64| -> bool {
            let expression = relative_date_filter(
                &SqlExpr::raw("'2024-03-30T23:30:00Z'"),
                RelativeDateRelation::Calendar(CalendarPeriod::Day),
                &[json!(day)],
                clock,
                true,
            )
            .unwrap();
            database
                .query_row(
                    &format!("SELECT {}", expression.sql),
                    params_from_iter(&expression.params),
                    |row| row.get(0),
                )
                .unwrap()
        };
        // It is 01:51 UTC, so 23:30 UTC was yesterday there but today at -8 and +8.
        assert!(!matches("2024-03-31 01:51:00", 0));
        assert!(matches("2024-03-31 01:51:00", -1));
        assert!(!matches("2024-03-31 01:51:00+00:00", 0));
        assert!(matches("2024-03-30 17:51:00-08:00", 0));
        assert!(matches("2024-03-31 09:51:00+08:00", 0));
        assert_eq!(
            matching_dates(
                RelativeDateRelation::Calendar(CalendarPeriod::Day),
                &[json!(0)],
                "2024-03-30 17:51:00-08:00"
            ),
            vec![Some("2024-03-30".into())]
        );
    }

    /// Calendar offsets choose the previous, current, or next period by sign.
    #[test]
    fn calendar_date_offsets() {
        let clock = "2024-03-31 12:00:00";
        assert_eq!(
            matching_dates(
                RelativeDateRelation::Calendar(CalendarPeriod::Day),
                &[json!(-2)],
                clock
            ),
            vec![Some("2024-03-30".into())]
        );
        assert_eq!(
            matching_dates(
                RelativeDateRelation::Calendar(CalendarPeriod::Month),
                &[json!(2)],
                clock
            ),
            vec![Some("2024-04-01".into())]
        );
        assert_eq!(
            matching_dates(
                RelativeDateRelation::Calendar(CalendarPeriod::Year),
                &[json!(0)],
                clock
            )
            .len(),
            5
        );
    }

    /// Calendar weeks start Sunday in UTC and offsets cover consecutive whole weeks.
    #[test]
    fn calendar_week_boundaries() {
        let database = Connection::open_in_memory().unwrap();
        database
            .execute_batch(
                "CREATE TABLE weeks (date_value TEXT, datetime_value TEXT);
                 INSERT INTO weeks VALUES
                   ('2024-12-15', '2024-12-15T00:00:00Z'),
                   ('2024-12-21', '2024-12-21T23:59:59Z'),
                   ('2024-12-22', '2024-12-22T00:00:00Z'),
                   ('2024-12-28', '2024-12-28T23:59:59Z'),
                   ('2024-12-29', '2024-12-29T00:00:00Z'),
                   ('2025-01-04', '2025-01-04T23:59:59Z'),
                   ('2025-01-05', '2025-01-05T00:00:00Z'),
                   ('2025-01-11', '2025-01-11T23:59:59Z'),
                   ('2025-01-12', '2025-01-12T00:00:00Z'),
                   ('2025-01-18', '2025-01-18T23:59:59Z'),
                   (NULL, NULL);",
            )
            .unwrap();
        for clock in ["2024-12-29 00:00:00", "2025-01-04 23:59:59"] {
            for (offset, expected) in [
                (
                    -2,
                    vec!["2024-12-15", "2024-12-21", "2024-12-22", "2024-12-28"],
                ),
                (-1, vec!["2024-12-22", "2024-12-28"]),
                (0, vec!["2024-12-29", "2025-01-04"]),
                (1, vec!["2025-01-05", "2025-01-11"]),
                (
                    2,
                    vec!["2025-01-05", "2025-01-11", "2025-01-12", "2025-01-18"],
                ),
            ] {
                for (column, is_datetime) in [("date_value", false), ("datetime_value", true)] {
                    let expression = relative_date_filter(
                        &SqlExpr::raw(column),
                        RelativeDateRelation::Calendar(CalendarPeriod::Week),
                        &[json!(offset)],
                        clock,
                        is_datetime,
                    )
                    .unwrap();
                    let mut statement = database
                        .prepare(&format!(
                            "SELECT date_value FROM weeks WHERE {} ORDER BY date_value",
                            expression.sql
                        ))
                        .unwrap();
                    let actual = statement
                        .query_map(params_from_iter(&expression.params), |row| {
                            row.get::<_, String>(0)
                        })
                        .unwrap()
                        .collect::<Result<Vec<_>, _>>()
                        .unwrap();
                    assert_eq!(actual, expected, "{clock} {column} offset {offset}");
                }
            }
        }
    }

    /// Datetime windows use the time of day; calendar periods span entire UTC days.
    #[test]
    fn relative_datetime_windows_and_calendar_days() {
        let database = Connection::open_in_memory().unwrap();
        database
            .execute_batch(
                "CREATE TABLE moments (value TEXT);
             INSERT INTO moments VALUES
               ('2024-03-30T12:00:00Z'), ('2024-03-31T11:59:59Z'),
               ('2024-03-31T12:00:01Z'), ('2024-04-01T00:00:00Z'), (NULL);",
            )
            .unwrap();
        let expression = relative_date_filter(
            &SqlExpr::raw("value"),
            RelativeDateRelation::InLast,
            &[json!(1), json!("DAY")],
            "2024-03-31 12:00:00",
            true,
        )
        .unwrap();
        let mut statement = database
            .prepare(&format!(
                "SELECT value FROM moments WHERE {} ORDER BY value",
                expression.sql
            ))
            .unwrap();
        let results = statement
            .query_map(params_from_iter(&expression.params), |row| {
                row.get::<_, String>(0)
            })
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(results, ["2024-03-30T12:00:00Z", "2024-03-31T11:59:59Z"]);

        let expression = relative_date_filter(
            &SqlExpr::raw("value"),
            RelativeDateRelation::Calendar(CalendarPeriod::Day),
            &[json!(0)],
            "2024-03-31 12:00:00",
            true,
        )
        .unwrap();
        let count: i64 = database
            .query_row(
                &format!("SELECT count(*) FROM moments WHERE {}", expression.sql),
                params_from_iter(&expression.params),
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(count, 2);
    }

    /// Build a minimal SQLite database and schema for exercising `read()` edge cases.
    fn sample_read_db() -> (tempfile::TempDir, std::path::PathBuf, Schema) {
        use crate::schema::{Entity, Field, FieldStorage, Metadata};
        use std::collections::BTreeMap;

        let make_field = |data_type: &str, storage: FieldStorage, inferred: Option<Value>| Field {
            display_column_id: None,
            data_type: FieldType::new(data_type, Metadata::new(Some(json!({})), None, inferred))
                .unwrap(),
            display_name: None,
            description: None,
            storage,
        };

        let mut schema = Schema::default();
        schema.entities.insert(
            "Project".into(),
            Entity {
                official_schema: Some(json!({})),
                fields: BTreeMap::from([
                    (
                        "id".into(),
                        make_field("number", FieldStorage::Scalar("id".into()), None),
                    ),
                    (
                        "archived".into(),
                        make_field("checkbox", FieldStorage::Scalar("archived".into()), None),
                    ),
                    (
                        "cached_display_name".into(),
                        make_field(
                            "text",
                            FieldStorage::Scalar("cached_display_name".into()),
                            None,
                        ),
                    ),
                ]),
                ..Entity::default()
            },
        );
        schema.entities.insert(
            "Parent".into(),
            Entity {
                official_schema: Some(json!({})),
                fields: BTreeMap::from([
                    (
                        "id".into(),
                        make_field("number", FieldStorage::Scalar("id".into()), None),
                    ),
                    (
                        "active".into(),
                        make_field("checkbox", FieldStorage::Scalar("active".into()), None),
                    ),
                    (
                        "tc".into(),
                        make_field("timecode", FieldStorage::Scalar("tc".into()), None),
                    ),
                    (
                        "due".into(),
                        make_field("date", FieldStorage::Scalar("due".into()), None),
                    ),
                    (
                        "cached_display_name".into(),
                        make_field(
                            "text",
                            FieldStorage::Scalar("cached_display_name".into()),
                            None,
                        ),
                    ),
                ]),
                ..Entity::default()
            },
        );
        schema.entities.insert(
            "Link".into(),
            Entity {
                official_schema: Some(json!({})),
                fields: BTreeMap::from([
                    (
                        "id".into(),
                        make_field("number", FieldStorage::Scalar("id".into()), None),
                    ),
                    (
                        "src".into(),
                        make_field(
                            "entity",
                            FieldStorage::EntityRef {
                                type_column: "src__type".into(),
                                id_column: "src__id".into(),
                            },
                            None,
                        ),
                    ),
                    (
                        "dst".into(),
                        make_field(
                            "entity",
                            FieldStorage::EntityRef {
                                type_column: "dst__type".into(),
                                id_column: "dst__id".into(),
                            },
                            None,
                        ),
                    ),
                ]),
                ..Entity::default()
            },
        );
        schema.entities.insert(
            "Child".into(),
            Entity {
                official_schema: Some(json!({})),
                fields: BTreeMap::from([
                    (
                        "id".into(),
                        make_field("number", FieldStorage::Scalar("id".into()), None),
                    ),
                    (
                        "count".into(),
                        make_field("number", FieldStorage::Scalar("count".into()), None),
                    ),
                    (
                        "parent".into(),
                        make_field(
                            "entity",
                            FieldStorage::EntityRef {
                                type_column: "parent__type".into(),
                                id_column: "parent__id".into(),
                            },
                            Some(json!({"allowed_entity_types": ["Parent"]})),
                        ),
                    ),
                    (
                        "parents".into(),
                        make_field(
                            "multi_entity",
                            FieldStorage::None,
                            Some(json!({
                                "allowed_entity_types": ["Parent"],
                                "through_join_entity_type": "Link",
                                "fake_sg_source_field": "src",
                                "fake_sg_target_field": "dst"
                            })),
                        ),
                    ),
                ]),
                ..Entity::default()
            },
        );

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("read_test.sqlite");
        schema.write(&path).unwrap();
        let db = Connection::open(&path).unwrap();
        db.execute_batch(
            "INSERT INTO Parent (id, active, tc, due, cached_display_name) VALUES (1, 1, '10', '2099-01-01', 'P1');
             INSERT INTO Child (id, count, parent__type, parent__id) VALUES (1, 5, 'Parent', 1);
             INSERT INTO Child (id, count, parent__type, parent__id) VALUES (2, 6, 'Parent', 1);
             INSERT INTO Link (id, src__type, src__id, dst__type, dst__id) VALUES (1, 'Child', 1, 'Parent', 1);",
        )
        .unwrap();
        (dir, path, schema)
    }

    /// Reject TEXT values stored in numeric columns instead of returning them as strings.
    #[test]
    fn rejects_text_stored_in_numeric_column() {
        let (_dir, path, schema) = sample_read_db();
        let db = Connection::open(&path).unwrap();
        db.execute("UPDATE Child SET count = 'not-a-number' WHERE id = 1", [])
            .unwrap();
        let params = json!({
            "type": "Child",
            "return_fields": ["count"],
            "filters": {"logical_operator": "and", "conditions": []},
            "return_only": "active",
            "paging": {"entities_per_page": 10, "current_page": 1}
        });
        assert!(
            read(
                &schema,
                &Database::file(path.clone()),
                Some(&params),
                None,
                ReadStyle::JsonRpc
            )
            .is_err()
        );
    }

    /// Treat any include_archived_projects value except `false` as true, like Shotgun.
    #[test]
    fn non_boolean_include_archived_projects_includes_archived() {
        let (_dir, path, schema) = sample_read_db();
        let params = json!({
            "type": "Child",
            "return_fields": ["id"],
            "filters": {"logical_operator": "and", "conditions": []},
            "return_only": "active",
            "include_archived_projects": "false",
            "paging": {"entities_per_page": 10, "current_page": 1}
        });
        assert!(
            read(
                &schema,
                &Database::file(path.clone()),
                Some(&params),
                None,
                ReadStyle::JsonRpc
            )
            .is_ok()
        );
    }

    /// Compute paging_info without overflowing when entities_per_page is i64::MAX.
    #[test]
    fn paging_info_handles_max_page_size_without_overflow() {
        let (_dir, path, schema) = sample_read_db();
        let mut conn = Connection::open(&path).unwrap();
        let prefs = SitePreferences::from_get_prefs_sanitized(&json!({
            "sorted_keys": ["api_max_entities_per_page"],
            "prefs": {
                "api_max_entities_per_page": {
                    "value": i64::MAX,
                    "default_value": 5000,
                    "options": "number"
                }
            },
            "ld_online": false,
            "ld_prefs": []
        }))
        .unwrap();
        let tx = conn.transaction().unwrap();
        prefs.write_to_transaction(&tx).unwrap();
        tx.commit().unwrap();
        let params = json!({
            "type": "Child",
            "return_fields": ["id"],
            "filters": {"logical_operator": "and", "conditions": []},
            "return_only": "active",
            "paging": {"entities_per_page": i64::MAX, "current_page": 1}
        });
        let result = read(
            &schema,
            &Database::file(path.clone()),
            Some(&params),
            None,
            ReadStyle::JsonRpc,
        )
        .unwrap();
        assert_eq!(result["paging_info"]["page_count"], 1);
        assert_eq!(result["paging_info"]["has_next_page"], false);
    }

    /// Support dotted timecode filters and report relation errors for dotted checkbox filters.
    #[test]
    fn dotted_timecode_and_checkbox_relation_errors() {
        let (_dir, path, schema) = sample_read_db();
        let tc_params = json!({
            "type": "Child",
            "return_fields": ["id"],
            "filters": {
                "logical_operator": "and",
                "conditions": [{"path": "parent.Parent.tc", "relation": "is", "values": [10]}]
            },
            "return_only": "active",
            "paging": {"entities_per_page": 10, "current_page": 1}
        });
        let tc_result = read(
            &schema,
            &Database::file(path.clone()),
            Some(&tc_params),
            None,
            ReadStyle::JsonRpc,
        )
        .unwrap();
        assert_eq!(tc_result["entities"].as_array().unwrap().len(), 2);

        let bad_cb_params = json!({
            "type": "Child",
            "return_fields": ["id"],
            "filters": {
                "logical_operator": "and",
                "conditions": [{"path": "parent.Parent.active", "relation": "in", "values": [true]}]
            },
            "return_only": "active",
            "paging": {"entities_per_page": 10, "current_page": 1}
        });
        let err = read(
            &schema,
            &Database::file(path.clone()),
            Some(&bad_cb_params),
            None,
            ReadStyle::JsonRpc,
        )
        .unwrap_err()
        .to_string();
        assert!(
            !err.contains("Dotted field type is not implemented"),
            "unexpected error: {err}"
        );
    }

    /// Support relative date relations on dotted multi-entity date paths.
    #[test]
    fn multi_dotted_filter_supports_relative_date_relations() {
        let (_dir, path, schema) = sample_read_db();
        let params = json!({
            "type": "Child",
            "return_fields": ["id"],
            "filters": {
                "logical_operator": "and",
                "conditions": [{"path": "parents.Parent.due", "relation": "in_next", "values": [100, "YEAR"]}]
            },
            "return_only": "active",
            "paging": {"entities_per_page": 10, "current_page": 1}
        });
        let result = read(
            &schema,
            &Database::file(path.clone()),
            Some(&params),
            None,
            ReadStyle::JsonRpc,
        )
        .unwrap();
        assert_eq!(result["entities"].as_array().unwrap().len(), 1);
    }

    /// Return null display names instead of failing when entity references point to missing rows.
    #[test]
    fn dangling_entity_and_multi_references_do_not_fail_read() {
        let (_dir, path, schema) = sample_read_db();
        let db = Connection::open(&path).unwrap();
        db.execute_batch(
            "INSERT INTO Child (id, count, parent__type, parent__id) VALUES (3, 7, 'Parent', 999);
             INSERT INTO Link (id, src__type, src__id, dst__type, dst__id) VALUES (2, 'Child', 3, 'Parent', 999);",
        )
        .unwrap();
        let params = json!({
            "type": "Child",
            "return_fields": ["parent", "parents"],
            "filters": {
                "logical_operator": "and",
                "conditions": [{"path": "id", "relation": "is", "values": [3]}]
            },
            "return_only": "active",
            "paging": {"entities_per_page": 10, "current_page": 1}
        });
        let result = read(
            &schema,
            &Database::file(path.clone()),
            Some(&params),
            None,
            ReadStyle::JsonRpc,
        )
        .unwrap();
        let row = &result["entities"][0];
        assert_eq!(
            row["parent"],
            json!({"type": "Parent", "id": 999, "name": null})
        );
        assert_eq!(
            row["parents"],
            json!([{"type": "Parent", "id": 999, "name": null}])
        );
    }

    /// Verify `text_sort_key` matches Shotgun's PostgreSQL `LOWER(col)` `en_US.UTF-8` collation.
    #[test]
    fn text_sort_key_matches_shotgun_collation() {
        // Case-only variants produce identical sort keys so secondary sorts break ties.
        assert_eq!(text_sort_key("a"), text_sort_key("A"));
        assert_eq!(text_sort_key("Ab"), text_sort_key("aB"));
        assert_eq!(text_sort_key("Á"), text_sort_key("á"));

        // Shifted punctuation, position weights, digits, currency, and diacritics.
        let expected_punct = [
            "!", "!!", "01", "02", "1", "10", "2", "!a", "a", "a!", "a$b", "a0b", "a-1", "a_1",
            "a1", "a1-", "a1b", "aab", "-ab", "_ab", "a-b", "a_b", "ab", "ab-", "ab_", "a-b-c",
            "a-bc", "ab-c", "abc", "e-a", "ea", "é-a", "éa", "e-b",
        ];
        let mut actual_punct = expected_punct;
        actual_punct.reverse();
        actual_punct.sort_by_key(|value| text_sort_key(value));
        assert_eq!(actual_punct, expected_punct);

        // Single ASCII characters: punctuation in ASCII order, then $, then digits, then letters.
        let expected_ascii = [
            "!", "#", "%", "&", "'", "(", ")", "*", "+", ",", "-", ".", "/", ":", ";", "<", "=",
            ">", "?", "@", "[", "\\", "]", "^", "_", "`", "{", "|", "}", "~", "$", "0", "9", "a",
            "z",
        ];
        let mut actual_ascii = expected_ascii;
        actual_ascii.reverse();
        actual_ascii.sort_by_key(|value| text_sort_key(value));
        assert_eq!(actual_ascii, expected_ascii);

        // Accented Latin letters and sharp-s expansion.
        let expected_unicode = [
            "a", "á", "à", "â", "ä", "b", "e", "é", "è", "ê", "f", "n", "ñ", "o", "ss", "ß", "z",
        ];
        let mut actual_unicode = expected_unicode;
        actual_unicode.reverse();
        actual_unicode.sort_by_key(|value| text_sort_key(value));
        assert_eq!(actual_unicode, expected_unicode);
    }
}
