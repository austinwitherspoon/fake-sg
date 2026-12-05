//! Read supported Shotgun fields from a cloned SQLite database.

use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
    str::FromStr,
};

use bigdecimal::BigDecimal;
use rusqlite::{
    Connection, OptionalExtension, functions::FunctionFlags, params_from_iter,
    types::Value as SqlValue,
};
use serde_json::{Map, Value, json};

use crate::{
    database::Database,
    preferences::SitePreferences,
    schema::{self, Entity, Field, FieldType, Schema},
};

pub(super) mod dotted;
mod validate;

/// Distinct error categories for Shotgun `read` execution.
#[derive(Debug)]
pub(super) enum ReadError {
    /// Client-facing Shotgun API fault (returned as HTTP 200 JSON exception code 104).
    Fault(String),
    /// Internal server or SQLite failure (returned as HTTP 500).
    Internal(Box<dyn std::error::Error + Send + Sync>),
}

impl fmt::Display for ReadError {
    /// Render the underlying fault message or internal error description.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Fault(message) => formatter.write_str(message),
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
        Ok(Self::Condition {
            path,
            relation: ParsedRelation::parse(relation),
            values: values.as_slice(),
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
        | FieldType::Unknown(_) => Err(fault(format!("Reading field {name:?} is not implemented"))),
    }
}

/// Parse and compile a raw JSON filter object into a parameterized SQL predicate.
pub(super) fn compile_filter_value(
    schema: &Schema,
    entity_name: &str,
    entity: &Entity,
    raw_filter: &Value,
    clock: &str,
    has_retired_table: bool,
) -> ReadResult<SqlExpr> {
    let node = FilterNode::parse(raw_filter)?;
    filter(
        schema,
        entity_name,
        entity,
        &node,
        clock,
        has_retired_table,
        &SitePreferences::default(),
    )
}

/// Compile a summary filter after removing conditions on fields hidden from the caller.
pub(super) fn compile_visible_filter_value(
    schema: &Schema,
    entity_name: &str,
    entity: &Entity,
    raw_filter: &Value,
    clock: &str,
    has_retired_table: bool,
    permissions: Option<&super::permissions::ReadPermissions>,
) -> ReadResult<SqlExpr> {
    let mut node = FilterNode::parse(raw_filter)?;
    if let Some(permissions) = permissions
        && !node.retain_visible(permissions, entity_name)?
    {
        node = FilterNode::Group {
            operator: LogicalOperator::And,
            conditions: Vec::new(),
        };
    }
    filter(
        schema,
        entity_name,
        entity,
        &node,
        clock,
        has_retired_table,
        &SitePreferences::default(),
    )
}

/// Build the archived-project exclusion SQL predicate for an entity query.
pub(super) fn archived_project_predicate(
    schema: &Schema,
    entity_name: &str,
    entity: &Entity,
    include_archived_projects: bool,
) -> ReadResult<SqlExpr> {
    if include_archived_projects {
        return Ok(SqlExpr::raw("1"));
    }
    let project = schema
        .entities
        .get("Project")
        .ok_or_else(|| fault("Project schema is missing"))?;
    let archived_column = schema::quote(scalar_column(project, "archived")?);
    if entity_name == "Project" {
        Ok(SqlExpr::raw(format!("t.{archived_column} IS NOT 1")))
    } else if let Some(link) = entity.fields.get("project") {
        if !matches!(link.data_type, FieldType::Entity(_)) {
            return Err(fault("Project field is not an entity reference"));
        }
        let (kind, id) = entity_columns(link)?;
        Ok(SqlExpr::raw(format!(
            "(t.{} IS NULL OR (t.{} IS 'Project' AND EXISTS (SELECT 1 FROM {} p WHERE p.id = t.{} AND p.{archived_column} IS NOT 1)))",
            schema::quote(kind),
            schema::quote(kind),
            schema::quote("Project"),
            schema::quote(id)
        )))
    } else {
        Ok(SqlExpr::raw("1"))
    }
}

/// Build a parameterized filter expression for supported fields and nested groups.
fn filter(
    schema: &Schema,
    entity_name: &str,
    entity: &Entity,
    node: &FilterNode<'_>,
    clock: &str,
    has_retired_table: bool,
    prefs: &SitePreferences,
) -> ReadResult<SqlExpr> {
    match node {
        FilterNode::Group {
            operator,
            conditions,
        } => {
            if conditions.is_empty() {
                return Ok(SqlExpr::raw(operator.empty_identity()));
            }
            if matches!(operator, LogicalOperator::And)
                && prefs.enable_strong_and_multi_entity_filtering()
            {
                return strong_and_filter(
                    schema,
                    entity_name,
                    entity,
                    conditions,
                    clock,
                    has_retired_table,
                    prefs,
                );
            }
            let expressions = conditions
                .iter()
                .map(|child| {
                    filter(
                        schema,
                        entity_name,
                        entity,
                        child,
                        clock,
                        has_retired_table,
                        prefs,
                    )
                })
                .collect::<ReadResult<Vec<_>>>()?;
            Ok(SqlExpr::wrap(
                "(",
                SqlExpr::join(expressions, operator.sql_separator()),
                ")",
            ))
        }
        FilterNode::Condition {
            path: name,
            relation,
            values,
        } => {
            let name = *name;
            let relation = *relation;
            let values = *values;
            if name == "tag_list" || name.starts_with("tag_list.") {
                return tag_list_filter(
                    schema,
                    entity_name,
                    entity,
                    name,
                    relation,
                    values,
                    clock,
                    has_retired_table,
                    prefs,
                );
            }
            if name != "id" && !name.contains('.') && !entity.fields.contains_key(name) {
                return Err(fault(format!(
                    "API read() {entity_name}.{name} doesn't exist:\n{}",
                    ruby_condition(name, relation.as_str(), values)
                )));
            }
            if let Some(error) = unfilterable(schema, entity_name, name, relation, values) {
                return Err(error);
            }
            if name.contains('.') {
                return dotted::filter(
                    schema,
                    entity_name,
                    entity,
                    name,
                    relation,
                    values,
                    clock,
                    has_retired_table,
                );
            }
            if name == "id" {
                return number_filter(
                    entity_name,
                    entity,
                    name,
                    "number",
                    NumericKind::Integer,
                    relation,
                    values,
                    None,
                );
            }
            let target_field = field(entity, name)?;
            match &target_field.data_type {
                FieldType::Number(_) | FieldType::Duration(_) | FieldType::Percent(_) => {
                    number_filter(
                        entity_name,
                        entity,
                        name,
                        target_field.data_type.as_str(),
                        NumericKind::Integer,
                        relation,
                        values,
                        None,
                    )
                }
                FieldType::Float(_) | FieldType::Currency(_) => number_filter(
                    entity_name,
                    entity,
                    name,
                    target_field.data_type.as_str(),
                    NumericKind::Real,
                    relation,
                    values,
                    None,
                ),
                FieldType::Timecode(_) => number_filter(
                    entity_name,
                    entity,
                    name,
                    target_field.data_type.as_str(),
                    NumericKind::Integer,
                    relation,
                    values,
                    None,
                ),
                FieldType::Footage(_) => number_filter(
                    entity_name,
                    entity,
                    name,
                    target_field.data_type.as_str(),
                    NumericKind::Footage,
                    relation,
                    values,
                    None,
                ),
                FieldType::Text(_) => text_filter(
                    entity_name,
                    entity,
                    name,
                    target_field.data_type.as_str(),
                    false,
                    relation,
                    values,
                    None,
                ),
                FieldType::List(_) | FieldType::StatusList(_) => text_filter(
                    entity_name,
                    entity,
                    name,
                    target_field.data_type.as_str(),
                    true,
                    relation,
                    values,
                    super::user_state::expression(entity_name, name).map(SqlExpr::raw),
                ),
                FieldType::EntityType(_) => {
                    entity_type_filter(entity, name, relation, values, None)
                }
                FieldType::Jsonb(_) => jsonb_filter(entity, name, relation, values, None),
                FieldType::Image(_) => image_filter(
                    entity_name,
                    name,
                    relation,
                    values,
                    SqlExpr::raw(schema::quote(scalar_column(entity, name)?)),
                ),
                FieldType::Color(_) => color_filter(
                    entity_name,
                    name,
                    relation,
                    values,
                    SqlExpr::raw(schema::quote(scalar_column(entity, name)?)),
                ),
                FieldType::Date(_) => date_filter(
                    entity_name,
                    entity,
                    name,
                    false,
                    relation,
                    values,
                    clock,
                    None,
                ),
                FieldType::DateTime(_) => date_filter(
                    entity_name,
                    entity,
                    name,
                    true,
                    relation,
                    values,
                    clock,
                    super::user_state::expression(entity_name, name).map(SqlExpr::raw),
                ),
                FieldType::Entity(_) => entity_filter(
                    schema,
                    LinkContext {
                        root: entity_name,
                        owner: entity_name,
                        alias: "t",
                        path: name,
                    },
                    target_field,
                    relation,
                    values,
                    has_retired_table,
                ),
                FieldType::MultiEntity(_) => multi_filter(
                    schema,
                    LinkContext {
                        root: entity_name,
                        owner: entity_name,
                        alias: "t",
                        path: name,
                    },
                    target_field,
                    relation,
                    values,
                    has_retired_table,
                ),
                FieldType::Checkbox(_) => checkbox_filter(
                    entity,
                    name,
                    relation,
                    values,
                    super::user_state::expression(entity_name, name).map(SqlExpr::raw),
                ),
                FieldType::Uuid(_) => uuid_filter(
                    entity_name,
                    entity_name,
                    name,
                    relation,
                    values,
                    SqlExpr::raw(schema::quote(scalar_column(entity, name)?)),
                ),
                FieldType::PivotColumn(_) => Err(fault(
                    "API read() of data type 'pivot_column' not supported in API",
                )),
                FieldType::Url(_)
                | FieldType::Serializable(_)
                | FieldType::Password(_)
                | FieldType::Addressing(_)
                | FieldType::TagList(_)
                | FieldType::SystemTaskType(_)
                | FieldType::Calculated(_)
                | FieldType::Summary(_)
                | FieldType::Unknown(_) => Err(fault(format!(
                    "Filtering field {name:?} is not implemented"
                ))),
            }
        }
    }
}

/// Compile filters targeting `tag_list` (or `tag_list.*`) according to
/// `enable_tag_list_translation`.
#[allow(clippy::too_many_arguments)]
fn tag_list_filter(
    schema: &Schema,
    entity_name: &str,
    entity: &Entity,
    name: &str,
    relation: ParsedRelation<'_>,
    values: &[Value],
    clock: &str,
    has_retired_table: bool,
    prefs: &SitePreferences,
) -> ReadResult<SqlExpr> {
    if !prefs.enable_tag_list_translation() || !entity.fields.contains_key("tags") {
        return Err(fault(format!(
            "API read() {entity_name}.{name} doesn't exist:\n{}",
            ruby_condition(name, relation.as_str(), values)
        )));
    }
    let tags_field = field(entity, "tags")?;
    if let Some(rest) = name.strip_prefix("tag_list.") {
        let rewritten = format!("tags.{rest}");
        return dotted::filter(
            schema,
            entity_name,
            entity,
            &rewritten,
            relation,
            values,
            clock,
            has_retired_table,
        );
    }
    if values == [Value::Null]
        || matches!(
            relation,
            ParsedRelation::Known(
                Relation::NameIs | Relation::NameContains | Relation::NameNotContains
            )
        )
    {
        return multi_filter(
            schema,
            LinkContext {
                root: entity_name,
                owner: entity_name,
                alias: "t",
                path: "tags",
            },
            tags_field,
            relation,
            values,
            has_retired_table,
        );
    }
    if values.iter().any(|v| !v.is_string() && !v.is_null()) {
        return Err(fault(
            "Uncaught exception! Name List must be a string or array of strings",
        ));
    }
    dotted::filter(
        schema,
        entity_name,
        entity,
        "tags.Tag.name",
        relation,
        values,
        clock,
        has_retired_table,
    )
}

/// Compile an `AND` filter group with `enable_strong_and_multi_entity_filtering`
/// enabled, merging sibling dotted conditions on the same multi-entity route into
/// a single `EXISTS` subquery so all conditions must match the same linked record.
fn strong_and_filter(
    schema: &Schema,
    entity_name: &str,
    entity: &Entity,
    conditions: &[FilterNode<'_>],
    clock: &str,
    has_retired_table: bool,
    prefs: &SitePreferences,
) -> ReadResult<SqlExpr> {
    // Group sibling dotted multi-entity conditions by (first_field, target_entity_type).
    let mut grouped_indices: BTreeMap<(&str, &str), Vec<usize>> = BTreeMap::new();
    for (idx, child) in conditions.iter().enumerate() {
        if let FilterNode::Condition { path, .. } = child {
            let parts: Vec<_> = path.split('.').collect();
            if parts.len() >= 3
                && !parts.len().is_multiple_of(2)
                && let Some(first_field) = entity.fields.get(parts[0])
                && matches!(first_field.data_type, FieldType::MultiEntity(_))
            {
                grouped_indices
                    .entry((parts[0], parts[1]))
                    .or_default()
                    .push(idx);
            }
        }
    }

    let mut consumed = BTreeSet::new();
    let mut expressions = Vec::new();

    for ((first, target_name), indices) in &grouped_indices {
        if indices.len() < 2 {
            continue;
        }
        let first_field = field(entity, first)?;
        let FieldType::MultiEntity(metadata) = &first_field.data_type else {
            continue;
        };
        if metadata
            .allowed_types()?
            .is_some_and(|types| !types.contains(target_name))
        {
            return Err(fault(format!(
                "Entity type {target_name:?} is not allowed in dotted path"
            )));
        }
        let target = schema
            .entities
            .get(*target_name)
            .ok_or_else(|| fault(format!("Unknown dotted entity type {target_name:?}")))?;
        let route = multi_route(schema, entity_name, first, first_field)?;

        let mut leaf_predicates = Vec::with_capacity(indices.len());
        let mut all_simple = true;
        for &idx in indices {
            let FilterNode::Condition {
                path,
                relation,
                values,
            } = &conditions[idx]
            else {
                unreachable!();
            };
            let parts: Vec<_> = path.split('.').collect();
            let rest = parts[2..].join(".");
            let (leaf_entity, leaf_name, column) = if !rest.contains('.') {
                let col = if rest == "id" {
                    "id"
                } else {
                    scalar_column(target, &rest)?
                };
                (
                    target,
                    parts[2],
                    SqlExpr::raw(format!("m.{}", schema::quote(col))),
                )
            } else {
                let Ok(sub) = dotted::DottedPath::resolve(schema, target_name, target, &rest)?
                else {
                    all_simple = false;
                    break;
                };
                if sub.has_multi_hop() {
                    all_simple = false;
                    break;
                }
                let col = if sub.leaf == "id" {
                    "id"
                } else {
                    scalar_column(sub.entity, sub.leaf)?
                };
                let expr = dotted::scalar_through(&sub.hops, "m", col, has_retired_table)?;
                (sub.entity, sub.leaf, expr)
            };
            let predicate = scalar_filter(
                entity_name,
                entity_name,
                leaf_entity,
                leaf_name,
                path,
                *relation,
                values,
                clock,
                column,
            )?;
            leaf_predicates.push(predicate);
        }
        if !all_simple {
            continue;
        }
        for &idx in indices {
            consumed.insert(idx);
        }

        let mut expr = SqlExpr::raw("EXISTS (SELECT 1 FROM ");
        expr.push_sql(&format!(
            "{} c JOIN {} m ON c.{} IS ",
            route_source(&route),
            schema::quote(target_name),
            schema::quote(route.target_type),
        ));
        expr.push_param(SqlValue::Text((*target_name).to_owned()));
        expr.push_sql(&format!(
            " AND m.id = c.{} WHERE c.{} IS ",
            schema::quote(route.target_id),
            schema::quote(route.source_type),
        ));
        expr.push_param(SqlValue::Text(entity_name.to_owned()));
        expr.push_sql(&format!(" AND c.{} = t.id", schema::quote(route.source_id)));
        if has_retired_table {
            expr.push_sql(&connection_visibility(&route, "c"));
        }
        for predicate in leaf_predicates {
            expr.push_sql(" AND (");
            expr.push_expr(predicate);
            expr.push_sql(")");
        }
        expr.push_sql(")");
        expressions.push(expr);
    }

    for (idx, child) in conditions.iter().enumerate() {
        if consumed.contains(&idx) {
            continue;
        }
        expressions.push(filter(
            schema,
            entity_name,
            entity,
            child,
            clock,
            has_retired_table,
            prefs,
        )?);
    }

    Ok(SqlExpr::wrap(
        "(",
        SqlExpr::join(expressions, LogicalOperator::And.sql_separator()),
        ")",
    ))
}

/// Match boolean checkbox filters with `is` / `is_not` and null support.
fn checkbox_filter(
    entity: &Entity,
    name: &str,
    relation: ParsedRelation<'_>,
    values: &[Value],
    column: Option<SqlExpr>,
) -> ReadResult<SqlExpr> {
    let Some(eq) = EqualityRelation::from_parsed(relation) else {
        return Err(fault(format!(
            "Filter {:?} is not implemented",
            relation.as_str()
        )));
    };
    let [raw_value] = values else {
        return Err(fault("Filter requires one value"));
    };
    let column = match column {
        Some(column) => column,
        None => SqlExpr::raw(schema::quote(scalar_column(entity, name)?)),
    };
    let value = match raw_value {
        Value::Null => SqlValue::Null,
        Value::Bool(flag) => SqlValue::Integer(i64::from(*flag)),
        _ => return Err(fault(format!("Unsupported filter value for {name:?}"))),
    };
    let mut expr = SqlExpr::raw(if eq == EqualityRelation::IsNot {
        "NOT ("
    } else {
        "("
    });
    expr.push_expr(column);
    expr.push_sql(" IS ");
    expr.push_param(value);
    expr.push_sql(")");
    Ok(expr)
}

/// Apply supported scalar filters to a resolved dotted field expression.
///
/// `entity_name` and `name` identify the final field, and `path` is the full
/// dotted path that Shotgun echoes in faults.
#[allow(
    clippy::too_many_arguments,
    reason = "The filter needs the final field, its full path, operation, and reference clock"
)]
fn scalar_filter(
    root_entity: &str,
    entity_name: &str,
    entity: &Entity,
    name: &str,
    path: &str,
    relation: ParsedRelation<'_>,
    values: &[Value],
    clock: &str,
    column: SqlExpr,
) -> ReadResult<SqlExpr> {
    let column = Some(column);
    if name == "id" {
        return number_filter(
            entity_name,
            entity,
            path,
            "number",
            NumericKind::Integer,
            relation,
            values,
            column,
        );
    }
    let target_field = field(entity, name)?;
    let data_type = target_field.data_type.as_str();
    match &target_field.data_type {
        FieldType::Number(_) | FieldType::Duration(_) | FieldType::Percent(_) => number_filter(
            entity_name,
            entity,
            path,
            data_type,
            NumericKind::Integer,
            relation,
            values,
            column,
        ),
        FieldType::Float(_) | FieldType::Currency(_) => number_filter(
            entity_name,
            entity,
            path,
            data_type,
            NumericKind::Real,
            relation,
            values,
            column,
        ),
        FieldType::Timecode(_) => number_filter(
            entity_name,
            entity,
            path,
            data_type,
            NumericKind::Integer,
            relation,
            values,
            column,
        ),
        FieldType::Footage(_) => number_filter(
            entity_name,
            entity,
            path,
            data_type,
            NumericKind::Footage,
            relation,
            values,
            column,
        ),
        FieldType::Text(_) => text_filter(
            entity_name,
            entity,
            path,
            data_type,
            false,
            relation,
            values,
            column,
        ),
        FieldType::List(_) | FieldType::StatusList(_) => text_filter(
            entity_name,
            entity,
            path,
            data_type,
            true,
            relation,
            values,
            column,
        ),
        FieldType::EntityType(_) => entity_type_filter(entity, path, relation, values, column),
        FieldType::Jsonb(_) => jsonb_filter(entity, path, relation, values, column),
        FieldType::Date(_) => date_filter(
            entity_name,
            entity,
            path,
            false,
            relation,
            values,
            clock,
            column,
        ),
        FieldType::DateTime(_) => date_filter(
            entity_name,
            entity,
            path,
            true,
            relation,
            values,
            clock,
            column,
        ),
        FieldType::Checkbox(_) => checkbox_filter(entity, path, relation, values, column),
        FieldType::Image(_) => image_filter(
            entity_name,
            path,
            relation,
            values,
            column.ok_or_else(|| fault("Missing dotted column"))?,
        ),
        FieldType::Color(_) => color_filter(
            entity_name,
            path,
            relation,
            values,
            column.ok_or_else(|| fault("Missing dotted column"))?,
        ),
        FieldType::Uuid(_) => uuid_filter(
            root_entity,
            entity_name,
            path,
            relation,
            values,
            column.ok_or_else(|| fault("Missing dotted column"))?,
        ),
        FieldType::PivotColumn(_) => Err(fault(
            "API read() of data type 'pivot_column' not supported in API",
        )),
        FieldType::Url(_)
        | FieldType::Serializable(_)
        | FieldType::Password(_)
        | FieldType::Entity(_)
        | FieldType::MultiEntity(_)
        | FieldType::Addressing(_)
        | FieldType::TagList(_)
        | FieldType::SystemTaskType(_)
        | FieldType::Calculated(_)
        | FieldType::Summary(_)
        | FieldType::Unknown(_) => Err(fault("Dotted field type is not implemented")),
    }
}

/// Match image presence, the only image filter Shotgun accepts.
fn image_filter(
    entity_name: &str,
    path: &str,
    relation: ParsedRelation<'_>,
    values: &[Value],
    column: SqlExpr,
) -> ReadResult<SqlExpr> {
    let Some(eq) = EqualityRelation::from_parsed(relation) else {
        return Err(unsupported_relation(
            entity_name,
            path,
            "image",
            &[Relation::Is, Relation::IsNot],
            relation,
            values,
        ));
    };
    if values != [Value::Null] {
        return Err(fault(format!(
            "API read() '{}' 'relation' expects a nil value for 'image' data type:\n{}",
            relation.as_str(),
            ruby_value(&Value::Array(values.to_vec()))
        )));
    }
    Ok(SqlExpr::wrap(
        "(",
        column,
        if eq == EqualityRelation::IsNot {
            " IS NOT NULL)"
        } else {
            " IS NULL)"
        },
    ))
}

/// Parse a PostgreSQL UUID string into its canonical lowercase hyphenated form.
///
/// Matches PostgreSQL's `uuid` input syntax: optional matching `{...}` braces,
/// optional case-insensitive `urn:uuid:` prefix, and 32 ASCII hex digits either
/// contiguous or separated by hyphens (with no leading, trailing, or adjacent
/// hyphens, and no surrounding whitespace).
fn parse_pg_uuid(input: &str) -> Option<String> {
    let body = if let Some(inner) = input.strip_prefix('{') {
        inner.strip_suffix('}')?
    } else if input.ends_with('}') {
        return None;
    } else {
        input
    };
    let body = if body.len() >= 9 && body[..9].eq_ignore_ascii_case("urn:uuid:") {
        &body[9..]
    } else {
        body
    };
    let mut hex = String::with_capacity(32);
    let mut prev_hyphen = true;
    for byte in body.bytes() {
        if byte == b'-' {
            if prev_hyphen {
                return None;
            }
            prev_hyphen = true;
        } else if byte.is_ascii_hexdigit() {
            hex.push((byte as char).to_ascii_lowercase());
            prev_hyphen = false;
        } else {
            return None;
        }
    }
    if prev_hyphen || hex.len() != 32 {
        return None;
    }
    Some(format!(
        "{}-{}-{}-{}-{}",
        &hex[0..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..32]
    ))
}

/// Compile `is`, `is_not`, `in`, and `not_in` filters on `uuid` fields.
///
/// Shotgun accepts only non-null string values, treats an empty string as
/// `NULL` on `is` and `is_not`, and validates other strings with PostgreSQL's
/// `uuid` syntax.
#[allow(
    clippy::too_many_arguments,
    reason = "The filter needs root and leaf entity names for Shotgun-compatible faults"
)]
fn uuid_filter(
    root_entity: &str,
    entity_name: &str,
    path: &str,
    relation: ParsedRelation<'_>,
    values: &[Value],
    column: SqlExpr,
) -> ReadResult<SqlExpr> {
    const VALID: &[Relation] = &[Relation::Is, Relation::IsNot, Relation::In, Relation::NotIn];
    let ParsedRelation::Known(
        known @ (Relation::Is | Relation::IsNot | Relation::In | Relation::NotIn),
    ) = relation
    else {
        return Err(unsupported_relation(
            entity_name,
            path,
            "uuid",
            VALID,
            relation,
            values,
        ));
    };
    let rel = relation.as_str();
    match known {
        Relation::Is | Relation::IsNot if values.len() != 1 => {
            return Err(fault(format!(
                "API read() '{rel}' 'relation' expects a 1-element array:\n{}",
                ruby_value(&Value::Array(values.to_vec()))
            )));
        }
        Relation::In | Relation::NotIn if values.is_empty() => {
            return Err(fault(format!(
                "API read() '{rel}' 'relation' expects at least a 1-element array:\n{}",
                ruby_value(&Value::Array(values.to_vec()))
            )));
        }
        _ => {}
    }
    let mut texts = Vec::with_capacity(values.len());
    for value in values {
        let Some(text) = value.as_str() else {
            return Err(invalid_value(entity_name, path, "String", value));
        };
        texts.push(text);
    }
    match known {
        Relation::Is | Relation::IsNot => {
            let text = texts[0];
            if text.is_empty() {
                return Ok(SqlExpr::wrap(
                    "(",
                    column,
                    if known == Relation::IsNot {
                        " IS NOT NULL)"
                    } else {
                        " IS NULL)"
                    },
                ));
            }
            let normalized = parse_pg_uuid(text).ok_or_else(|| {
                fault(format!(
                    "API read() CRUD ERROR #10: Please check your filters for possible invalid value, invalid input syntax for type uuid: \"{text}\". -- Read failed for entity type [{root_entity}]"
                ))
            })?;
            let mut expr = SqlExpr::raw("(");
            if known == Relation::IsNot {
                expr.push_expr(column.clone());
                expr.push_sql(" IS NULL OR lower(");
                expr.push_expr(column);
                expr.push_sql(") != ");
            } else {
                expr.push_sql("lower(");
                expr.push_expr(column);
                expr.push_sql(") = ");
            }
            expr.push_param(SqlValue::Text(normalized));
            expr.push_sql(")");
            Ok(expr)
        }
        Relation::In | Relation::NotIn => {
            let mut normalized = Vec::with_capacity(texts.len());
            for text in texts {
                let uuid = parse_pg_uuid(text).ok_or_else(|| {
                    fault(format!(
                        "API read() CRUD ERROR #10: Please check your filters for possible invalid value, invalid input syntax for type uuid: \"{text}\". -- Read failed for entity type [{root_entity}]"
                    ))
                })?;
                normalized.push(uuid);
            }
            let mut expr = SqlExpr::raw("(");
            if known == Relation::NotIn {
                expr.push_expr(column.clone());
                expr.push_sql(" IS NULL OR lower(");
                expr.push_expr(column);
                expr.push_sql(") NOT IN (");
            } else {
                expr.push_sql("lower(");
                expr.push_expr(column);
                expr.push_sql(") IN (");
            }
            for (index, uuid) in normalized.into_iter().enumerate() {
                if index > 0 {
                    expr.push_sql(", ");
                }
                expr.push_param(SqlValue::Text(uuid));
            }
            expr.push_sql("))");
            Ok(expr)
        }
        _ => unreachable!(),
    }
}

/// Match stored color strings exactly, validating `r,g,b` values outside Task.
///
/// Task colors also accept `pipeline_step` and legacy names, and Shotgun does
/// not validate Task color filter values at all.
fn color_filter(
    entity_name: &str,
    path: &str,
    relation: ParsedRelation<'_>,
    values: &[Value],
    column: SqlExpr,
) -> ReadResult<SqlExpr> {
    const VALID: &[Relation] = &[Relation::Is, Relation::IsNot, Relation::In, Relation::NotIn];
    let ParsedRelation::Known(
        known @ (Relation::Is | Relation::IsNot | Relation::In | Relation::NotIn),
    ) = relation
    else {
        return Err(unsupported_relation(
            entity_name,
            path,
            "color",
            VALID,
            relation,
            values,
        ));
    };
    for value in values {
        let text = match value {
            Value::Null => continue,
            Value::String(text) => text,
            _ => return Err(invalid_value(entity_name, path, "String, NilClass", value)),
        };
        if entity_name == "Task" {
            continue;
        }
        let parts: Vec<_> = text.split(',').collect();
        let is_format = parts.len() == 3
            && parts
                .iter()
                .all(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()));
        if !is_format || parts.iter().any(|part| part.parse::<u8>().is_err()) {
            return Err(fault(format!(
                "API read() invalid {} color value:\n{}\nCorrect format is '127,127,127' with values from 0 to 255 inclusive.",
                if is_format { "range in" } else { "format for" },
                ruby_value(value)
            )));
        }
    }
    if matches!(known, Relation::Is | Relation::IsNot) && values.len() != 1 {
        return Err(fault(format!(
            "Color filter {:?} requires one value",
            relation.as_str()
        )));
    }
    let mut choices = Vec::new();
    for value in values {
        let mut choice = SqlExpr::raw("(");
        choice.push_expr(column.clone());
        choice.push_sql(" IS ");
        choice.push_param(match value {
            Value::String(text) => SqlValue::Text(text.clone()),
            _ => SqlValue::Null,
        });
        choice.push_sql(")");
        choices.push(choice);
    }
    let matched = if choices.is_empty() {
        SqlExpr::raw("0")
    } else {
        SqlExpr::wrap("(", SqlExpr::join(choices, " OR "), ")")
    };
    Ok(if matches!(known, Relation::IsNot | Relation::NotIn) {
        SqlExpr::wrap("NOT ", matched, "")
    } else {
        matched
    })
}

/// Resolve the inferred connection and the two physical endpoint pairs.
pub(super) fn multi_route<'a>(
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
        source_type,
        source_id,
        target_type,
        target_id,
    })
}

/// Read a symmetric relationship in both directions without duplicating self-links.
pub(super) fn route_source(route: &MultiRoute<'_>) -> String {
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
        " AND NOT EXISTS (SELECT 1 FROM _fake_sg_retired_entities r WHERE \
         (r.entity_type = '{}' AND r.entity_id = {alias}.id) OR \
         (r.entity_type = {alias}.{} AND r.entity_id = {alias}.{}) OR \
         (r.entity_type = {alias}.{} AND r.entity_id = {alias}.{}))",
        route.join.replace('\'', "''"),
        schema::quote(route.source_type),
        schema::quote(route.source_id),
        schema::quote(route.target_type),
        schema::quote(route.target_id),
    )
}

/// Where a link filter applies, for SQL correlation and Shotgun's fault text.
#[derive(Clone, Copy)]
struct LinkContext<'a> {
    /// The entity type being queried, named in `CRUD ERROR` faults.
    root: &'a str,
    /// The entity type that owns the link field.
    owner: &'a str,
    /// SQL alias of the owning row.
    alias: &'a str,
    /// Full filter path, which ends at the link field.
    path: &'a str,
}

impl LinkContext<'_> {
    /// Shotgun's generic fault for filter values its query builder cannot handle.
    fn read_failed(&self) -> ReadError {
        fault(format!(
            "API read() CRUD ERROR #10: Read failed for entity type [{}]",
            self.root
        ))
    }
}

/// Treat `type_is None` like `is None`, which is how Shotgun compares an empty link's type.
fn null_type_relation(relation: EntityRelation, values: &[Value]) -> EntityRelation {
    match relation {
        EntityRelation::TypeIs if values == [Value::Null] => EntityRelation::Is,
        EntityRelation::TypeIsNot if values == [Value::Null] => EntityRelation::IsNot,
        relation => relation,
    }
}

/// Filter a connection-backed multi-entity field with any-match semantics.
fn multi_filter(
    schema: &Schema,
    context: LinkContext<'_>,
    link: &Field,
    relation: ParsedRelation<'_>,
    values: &[Value],
    has_retired_table: bool,
) -> ReadResult<SqlExpr> {
    let LinkContext {
        owner, alias, path, ..
    } = context;
    let name = leaf_name(path);
    let route = multi_route(schema, owner, name, link)?;
    let Some(entity_relation) = EntityRelation::from_parsed(relation) else {
        return Err(unsupported_relation(
            owner,
            path,
            "multi_entity",
            EntityRelation::MULTI_VALID,
            relation,
            values,
        ));
    };
    if matches!(entity_relation, EntityRelation::Is | EntityRelation::IsNot) && values.len() != 1 {
        return Err(unsupported_relation(
            owner,
            path,
            "multi_entity",
            EntityRelation::MULTI_VALID,
            relation,
            values,
        ));
    }
    validate_entity_values(schema, owner, path, entity_relation, values, true)?;
    // Wrong-type references in strict `in` / `not_in` filters fail the read only
    // when they exist; `validate::request` reports those before SQL runs.
    let entity_relation = null_type_relation(entity_relation, values);
    let kind = format!("c.{}", schema::quote(route.target_type));
    let id = format!("c.{}", schema::quote(route.target_id));
    // An empty name always matches `name_contains`, even without links, and never
    // matches `name_not_contains`, like the source.
    if matches!(
        entity_relation,
        EntityRelation::NameContains | EntityRelation::NameNotContains
    ) && values == [json!("")]
    {
        return Ok(SqlExpr::raw(
            if entity_relation == EntityRelation::NameContains {
                "1"
            } else {
                "0"
            },
        ));
    }
    // A null link, or an empty type name, matches records with no links.
    let empty_type = matches!(
        entity_relation,
        EntityRelation::TypeIs | EntityRelation::TypeIsNot
    ) && values == [json!("")];
    if (matches!(entity_relation, EntityRelation::Is | EntityRelation::IsNot)
        && values == [Value::Null])
        || empty_type
    {
        return Ok(SqlExpr::wrap(
            if matches!(entity_relation, EntityRelation::Is | EntityRelation::TypeIs) {
                "NOT EXISTS ("
            } else {
                "EXISTS ("
            },
            multi_base_query(&route, owner, alias, has_retired_table),
            ")",
        ));
    }
    let negate = matches!(
        entity_relation,
        EntityRelation::IsNot
            | EntityRelation::NotIn
            | EntityRelation::TypeIsNot
            | EntityRelation::NameNotContains
    );
    let predicate = match entity_relation {
        EntityRelation::TypeIs | EntityRelation::TypeIsNot => {
            let [value] = values else {
                return Err(fault("Multi-entity type filter requires one type"));
            };
            let mut expr = SqlExpr::raw(format!("{kind} IS "));
            expr.push_param(match value {
                Value::String(value) => SqlValue::Text(value.clone()),
                _ => SqlValue::Null,
            });
            expr
        }
        EntityRelation::NameIs | EntityRelation::NameContains | EntityRelation::NameNotContains => {
            let [Value::String(value)] = values else {
                return Err(fault("Multi-entity name filter requires one string"));
            };
            let FieldType::MultiEntity(metadata) = &link.data_type else {
                return Err(fault("Not a multi-entity field"));
            };
            let types = metadata
                .allowed_types()?
                .ok_or_else(|| fault("Multi-entity name filter requires allowed target types"))?;
            let mut choices = Vec::new();
            // Types missing from a partial schema cannot have records to match.
            for target in types
                .into_iter()
                .filter(|target| schema.entities.contains_key(*target))
            {
                let display = schema::quote(display_column(schema, target)?);
                let mut choice = SqlExpr::raw(format!("({kind} IS "));
                choice.push_param(SqlValue::Text(target.to_owned()));
                choice.push_sql(&format!(
                    " AND EXISTS (SELECT 1 FROM {} j WHERE j.id = {id} AND ",
                    schema::quote(target)
                ));
                if entity_relation == EntityRelation::NameIs {
                    choice.push_sql(&format!(
                        "fake_sg_lower(COALESCE(j.{display}, '')) = fake_sg_lower("
                    ));
                    choice.push_param(SqlValue::Text(value.clone()));
                    choice.push_sql(")))");
                } else {
                    choice.push_sql(&format!(
                        "instr(fake_sg_lower(COALESCE(j.{display}, '')), fake_sg_lower("
                    ));
                    choice.push_param(SqlValue::Text(value.clone()));
                    choice.push_sql(")) > 0))");
                }
                choices.push(choice);
            }
            if choices.is_empty() {
                SqlExpr::raw("0")
            } else {
                SqlExpr::wrap("(", SqlExpr::join(choices, " OR "), ")")
            }
        }
        EntityRelation::Is | EntityRelation::IsNot | EntityRelation::In | EntityRelation::NotIn => {
            if values.is_empty() {
                return Ok(SqlExpr::raw(if entity_relation == EntityRelation::In {
                    "0"
                } else {
                    "1"
                }));
            }
            let mut choices = Vec::new();
            for value in values {
                let target = value
                    .get("type")
                    .and_then(Value::as_str)
                    .ok_or_else(|| fault("Multi-entity filter requires a type"))?;
                let target_id = value
                    .get("id")
                    .and_then(Value::as_i64)
                    .ok_or_else(|| fault("Multi-entity filter requires an ID"))?;
                let mut choice = SqlExpr::raw(format!("({kind} IS "));
                choice.push_param(SqlValue::Text(target.to_owned()));
                choice.push_sql(&format!(" AND {id} IS "));
                choice.push_param(SqlValue::Integer(target_id));
                choice.push_sql(")");
                choices.push(choice);
            }
            SqlExpr::wrap("(", SqlExpr::join(choices, " OR "), ")")
        }
    };
    let mut matched = SqlExpr::raw("EXISTS (");
    matched.push_expr(multi_base_query(&route, owner, alias, has_retired_table));
    matched.push_sql(" AND ");
    matched.push_expr(predicate);
    matched.push_sql(")");
    // With no referenced entity existing, strict fields fall back to link presence:
    // `in` matches records without links and `not_in` matches records with them.
    if route.reverse_columns.is_none()
        && matches!(entity_relation, EntityRelation::In | EntityRelation::NotIn)
        && validate::strict_link_type(owner, name, link)?.is_some()
    {
        let mut any_exists = Vec::new();
        for value in values {
            if let (Some(kind), Some(target_id)) = (
                value.get("type").and_then(Value::as_str),
                value.get("id").and_then(Value::as_i64),
            ) && schema.entities.contains_key(kind)
            {
                any_exists.push(active_entity(kind, target_id, has_retired_table));
            }
        }
        let mut expr = SqlExpr::raw(if negate { "NOT (" } else { "(" });
        expr.push_expr(matched);
        expr.push_sql(" OR (NOT EXISTS (");
        expr.push_expr(multi_base_query(&route, owner, alias, has_retired_table));
        expr.push_sql(")");
        if !any_exists.is_empty() {
            expr.push_sql(" AND NOT (");
            expr.push_expr(SqlExpr::join(any_exists, " OR "));
            expr.push_sql(")");
        }
        expr.push_sql("))");
        return Ok(expr);
    }
    Ok(SqlExpr::wrap(
        if negate { "NOT (" } else { "(" },
        matched,
        ")",
    ))
}

/// Build an `EXISTS` test for one active (stored and not retired) entity.
fn active_entity(kind: &str, id: i64, has_retired_table: bool) -> SqlExpr {
    let mut expr = SqlExpr::raw(format!(
        "EXISTS (SELECT 1 FROM {} e WHERE e.id = ",
        schema::quote(kind)
    ));
    expr.push_param(SqlValue::Integer(id));
    if has_retired_table {
        expr.push_sql(
            " AND NOT EXISTS (SELECT 1 FROM _fake_sg_retired_entities r WHERE r.entity_type = ",
        );
        expr.push_param(SqlValue::Text(kind.to_owned()));
        expr.push_sql(" AND r.entity_id = e.id)");
    }
    expr.push_sql(")");
    expr
}

/// Format JSON values like the source's Ruby `pp` output in fault messages.
pub(super) fn ruby_value(value: &Value) -> String {
    super::ruby::pretty(value)
}

/// Render a source filter condition using its compact or multiline Ruby layout.
fn ruby_condition(name: &str, relation: &str, values: &[Value]) -> String {
    let values = format!(
        "[{}]",
        values.iter().map(ruby_value).collect::<Vec<_>>().join(", ")
    );
    let parts = [
        format!("\"path\" => {name:?}"),
        format!("\"relation\" => {relation:?}"),
        format!("\"values\" => {values}"),
    ];
    let compact = format!("{{{}}}", parts.join(", "));
    if compact.chars().count() <= 79 {
        compact
    } else {
        format!("{{{},\n {},\n {}}}", parts[0], parts[1], parts[2])
    }
}

/// Format a source-compatible error for unsupported filter relations.
fn unsupported_relation(
    entity: &str,
    name: &str,
    data_type: &str,
    valid: &[Relation],
    relation: ParsedRelation<'_>,
    values: &[Value],
) -> ReadError {
    let rendered = valid
        .iter()
        .map(|value| format!("{:?}", value.as_str()))
        .collect::<Vec<_>>();
    let compact = format!("[{}]", rendered.join(", "));
    let relations = if compact.chars().count() <= 79 {
        compact
    } else {
        format!("[{}]", rendered.join(",\n "))
    };
    let relation_str = relation.as_str();
    let field = leaf_name(name);
    fault(format!(
        "API read() {entity}.{field}'s '{data_type}' data type doesn't support '{relation_str}' 'relation':\n{}\nValid relations:\n{relations}",
        ruby_condition(name, relation_str, values)
    ))
}

/// Report Shotgun's fault for a filter on a field type that it can't filter.
///
/// Dotted paths name the entity type and field at the end of the path, while
/// the echoed condition keeps the full path. Returns `None` for other fields.
fn unfilterable(
    schema: &Schema,
    entity_name: &str,
    path: &str,
    relation: ParsedRelation<'_>,
    values: &[Value],
) -> Option<ReadError> {
    let parts: Vec<_> = path.split('.').collect();
    let (owner, name) = match parts.as_slice() {
        [name] => (entity_name, *name),
        [.., owner, name] if parts.len() % 2 == 1 => (*owner, *name),
        _ => return None,
    };
    let data_type = &schema.entities.get(owner)?.fields.get(name)?.data_type;
    if !matches!(
        data_type,
        FieldType::Url(_)
            | FieldType::Serializable(_)
            | FieldType::Password(_)
            | FieldType::Calculated(_)
            | FieldType::Summary(_)
    ) {
        return None;
    }
    Some(fault(format!(
        "API read() {owner}.{name}'s '{}' data type cannot be used in a filter:
{}",
        data_type.as_str(),
        ruby_condition(path, relation.as_str(), values)
    )))
}

/// Describe an invalid filter value using the source's Ruby type names.
fn invalid_value(entity: &str, name: &str, expected: &str, value: &Value) -> ReadError {
    let kind = match value {
        Value::Null => "NilClass",
        Value::Bool(true) => "TrueClass",
        Value::Bool(false) => "FalseClass",
        Value::Number(number) if number.is_i64() || number.is_u64() => "Integer",
        Value::Number(_) => "Float",
        Value::String(_) => "String",
        Value::Array(_) => "Array",
        Value::Object(_) => "Hash",
    };
    fault(format!(
        "API read() {entity}.{} expected [{expected}] data type(s) but got {kind}:
{}",
        leaf_name(name),
        ruby_value(value)
    ))
}

/// Return the final field of a possibly dotted filter path.
fn leaf_name(path: &str) -> &str {
    path.rsplit('.').next().unwrap_or(path)
}

/// Reject entity filter values with Shotgun's messages before building SQL.
///
/// `owner` and `path` identify the link field; `multi` selects the
/// multi-entity wording for values that are not entity hashes.
fn validate_entity_values(
    schema: &Schema,
    owner: &str,
    path: &str,
    relation: EntityRelation,
    values: &[Value],
    multi: bool,
) -> ReadResult<()> {
    let field = leaf_name(path);
    for value in values {
        match relation {
            EntityRelation::Is
            | EntityRelation::IsNot
            | EntityRelation::In
            | EntityRelation::NotIn => {
                if value.is_null() {
                    continue;
                }
                if !multi && !value.is_object() {
                    return Err(fault(format!(
                        "API read() {owner}.{field} expected [Hash,\n ActiveSupport::HashWithIndifferentAccess,\n ActionDispatch::Http::Parameters,\n ActionDispatch::Http::ParamsHashWithIndifferentAccess,\n NilClass] data type(s) but got {}:\n{}",
                        super::write::ruby_class(value),
                        ruby_value(value)
                    )));
                }
                super::write::entity_hash(schema, "read", value)?;
            }
            EntityRelation::TypeIs | EntityRelation::TypeIsNot => {
                if !value.is_null() && !value.is_string() {
                    return Err(invalid_value(owner, path, "String, NilClass", value));
                }
            }
            EntityRelation::NameIs
            | EntityRelation::NameContains
            | EntityRelation::NameNotContains => {
                if !value.is_string() {
                    return Err(fault(format!(
                        "API read() {owner}.{field} expected [String] data type(s) but got {}:\n{}",
                        super::write::ruby_class(value),
                        ruby_value(value)
                    )));
                }
            }
        }
    }
    Ok(())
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

/// Match entity IDs, types, and cached display names, including null-aware negatives.
fn entity_filter(
    schema: &Schema,
    context: LinkContext<'_>,
    link: &Field,
    relation: ParsedRelation<'_>,
    values: &[Value],
    has_retired_table: bool,
) -> ReadResult<SqlExpr> {
    let LinkContext {
        owner, alias, path, ..
    } = context;
    let (kind, id) = entity_columns(link)?;
    let kind = format!("{alias}.{}", schema::quote(kind));
    let id = format!("{alias}.{}", schema::quote(id));
    let (kind, id) = if has_retired_table {
        let visible = format!(
            "NOT EXISTS (SELECT 1 FROM _fake_sg_retired_entities r WHERE r.entity_type = {kind} AND r.entity_id = {id})"
        );
        (
            format!("(CASE WHEN {visible} THEN {kind} END)"),
            format!("(CASE WHEN {visible} THEN {id} END)"),
        )
    } else {
        (kind, id)
    };
    let Some(entity_relation) = EntityRelation::from_parsed(relation) else {
        return Err(unsupported_relation(
            owner,
            path,
            "entity",
            EntityRelation::MULTI_VALID,
            relation,
            values,
        ));
    };
    validate_entity_values(schema, owner, path, entity_relation, values, false)?;
    if matches!(entity_relation, EntityRelation::In | EntityRelation::NotIn)
        && values.iter().any(Value::is_null)
    {
        return Err(context.read_failed());
    }
    match entity_relation {
        EntityRelation::NameIs | EntityRelation::NameContains | EntityRelation::NameNotContains => {
            let [Value::String(value)] = values else {
                return Err(fault("Entity name filter requires one string"));
            };
            let FieldType::Entity(metadata) = &link.data_type else {
                return Err(fault("Not an entity field"));
            };
            let types = metadata
                .allowed_types()?
                .ok_or_else(|| fault("Entity name filter requires allowed target types"))?;
            let mut choices = Vec::new();
            // Types missing from a partial schema cannot have records to match.
            for target in types
                .into_iter()
                .filter(|target| schema.entities.contains_key(*target))
            {
                let display = schema::quote(display_column(schema, target)?);
                let mut choice = SqlExpr::raw(format!("({kind} IS "));
                choice.push_param(SqlValue::Text(target.to_owned()));
                choice.push_sql(&format!(
                    " AND EXISTS (SELECT 1 FROM {} j WHERE j.id = {id} AND ",
                    schema::quote(target)
                ));
                if entity_relation == EntityRelation::NameIs {
                    choice.push_sql(&format!(
                        "fake_sg_lower(COALESCE(j.{display}, '')) = fake_sg_lower("
                    ));
                    choice.push_param(SqlValue::Text(value.clone()));
                    choice.push_sql(")))");
                } else {
                    choice.push_sql(&format!(
                        "instr(fake_sg_lower(COALESCE(j.{display}, '')), fake_sg_lower("
                    ));
                    choice.push_param(SqlValue::Text(value.clone()));
                    choice.push_sql(")) > 0))");
                }
                choices.push(choice);
            }
            let matched = if choices.is_empty() {
                SqlExpr::raw("0")
            } else {
                SqlExpr::join(choices, " OR ")
            };
            Ok(SqlExpr::wrap(
                if entity_relation == EntityRelation::NameNotContains {
                    "NOT ("
                } else {
                    "("
                },
                matched,
                ")",
            ))
        }
        EntityRelation::TypeIs | EntityRelation::TypeIsNot => {
            let [value] = values else {
                return Err(fault("Entity type filter requires one type"));
            };
            let mut expr = SqlExpr::raw(if entity_relation == EntityRelation::TypeIsNot {
                format!("NOT ({kind} IS ")
            } else {
                format!("({kind} IS ")
            });
            expr.push_param(match value {
                Value::String(value) => SqlValue::Text(value.clone()),
                _ => SqlValue::Null,
            });
            expr.push_sql(")");
            Ok(expr)
        }
        EntityRelation::Is | EntityRelation::IsNot | EntityRelation::In | EntityRelation::NotIn => {
            if matches!(entity_relation, EntityRelation::Is | EntityRelation::IsNot)
                && values.len() != 1
            {
                return Err(fault(format!(
                    "Entity filter {:?} is not implemented",
                    relation.as_str()
                )));
            }
            if values.is_empty() {
                return Ok(SqlExpr::raw(if entity_relation == EntityRelation::In {
                    "0"
                } else {
                    "1"
                }));
            }
            let mut choices = Vec::new();
            for value in values {
                let (target, target_id) = if value.is_null() {
                    (SqlValue::Null, SqlValue::Null)
                } else {
                    (
                        SqlValue::Text(
                            value
                                .get("type")
                                .and_then(Value::as_str)
                                .ok_or_else(|| fault("Entity filter requires a type"))?
                                .to_owned(),
                        ),
                        SqlValue::Integer(
                            value
                                .get("id")
                                .and_then(Value::as_i64)
                                .ok_or_else(|| fault("Entity filter requires an ID"))?,
                        ),
                    )
                };
                let mut choice = SqlExpr::raw(format!("({kind} IS "));
                choice.push_param(target);
                choice.push_sql(&format!(" AND {id} IS "));
                choice.push_param(target_id);
                choice.push_sql(")");
                choices.push(choice);
            }
            Ok(SqlExpr::wrap(
                if matches!(
                    entity_relation,
                    EntityRelation::IsNot | EntityRelation::NotIn
                ) {
                    "NOT ("
                } else {
                    "("
                },
                SqlExpr::join(choices, " OR "),
                ")",
            ))
        }
    }
}

/// Validate a calendar date before comparing its sortable ISO representation.
pub(super) fn valid_date(value: &str) -> bool {
    let bytes = value.as_bytes();
    if bytes.len() != 10
        || bytes[4] != b'-'
        || bytes[7] != b'-'
        || !bytes
            .iter()
            .enumerate()
            .all(|(index, byte)| index == 4 || index == 7 || byte.is_ascii_digit())
    {
        return false;
    }
    let Ok(year) = value[..4].parse::<u32>() else {
        return false;
    };
    let Ok(month) = value[5..7].parse::<u32>() else {
        return false;
    };
    let Ok(day) = value[8..].parse::<u32>() else {
        return false;
    };
    let days = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if year % 400 == 0 || (year % 4 == 0 && year % 100 != 0) => 29,
        2 => 28,
        _ => return false,
    };
    year > 0 && (1..=days).contains(&day)
}

/// Validate the UTC second-precision datetime format used by the Python client.
pub(super) fn valid_datetime(value: &str) -> bool {
    let bytes = value.as_bytes();
    if bytes.len() != 20
        || bytes[10] != b'T'
        || bytes[13] != b':'
        || bytes[16] != b':'
        || bytes[19] != b'Z'
        || !bytes.iter().enumerate().all(|(index, byte)| {
            matches!(index, 4 | 7 | 10 | 13 | 16 | 19) || byte.is_ascii_digit()
        })
    {
        return false;
    }
    valid_date(&value[..10])
        && value[11..13].parse::<u32>().is_ok_and(|hour| hour < 24)
        && value[14..16].parse::<u32>().is_ok_and(|minute| minute < 60)
        && value[17..19].parse::<u32>().is_ok_and(|second| second < 60)
}

/// Match supported date and datetime filters using their sortable ISO representation.
#[allow(
    clippy::too_many_arguments,
    reason = "The filter needs the field, its type, operation, and reference clock"
)]
fn date_filter(
    entity_name: &str,
    entity: &Entity,
    name: &str,
    is_datetime: bool,
    relation: ParsedRelation<'_>,
    values: &[Value],
    clock: &str,
    column: Option<SqlExpr>,
) -> ReadResult<SqlExpr> {
    let column = match column {
        Some(column) => column,
        None => SqlExpr::raw(schema::quote(scalar_column(entity, name)?)),
    };
    let Some(date_relation) = DateRelation::from_parsed(relation) else {
        return Err(unsupported_relation(
            entity_name,
            name,
            if is_datetime { "date_time" } else { "date" },
            DateRelation::VALID,
            relation,
            values,
        ));
    };
    if let DateRelation::Relative(relative) = date_relation {
        return relative_date_filter(&column, relative, values, clock, is_datetime);
    }
    let mut sql_values = Vec::with_capacity(values.len());
    for value in values {
        sql_values.push(match value {
            Value::Null => SqlValue::Null,
            // Shotgun treats an empty date as null.
            Value::String(value) if !is_datetime && value.is_empty() => SqlValue::Null,
            Value::String(value) if !is_datetime && valid_date(value) => {
                SqlValue::Text(value.clone())
            }
            Value::String(value) if is_datetime => SqlValue::Text(
                validate::utc_datetime(value)
                    .ok_or_else(|| fault("Datetime filter requires UTC ISO datetimes"))?,
            ),
            Value::String(value) if !is_datetime => {
                return Err(fault(format!(
                    "Invalid date format: {value}. Correct format is: 2011-01-21"
                )));
            }
            _ => {
                return Err(fault(if is_datetime {
                    "Datetime filter requires UTC ISO datetimes"
                } else {
                    "Date filter requires ISO calendar dates"
                }));
            }
        });
    }
    match date_relation {
        DateRelation::Is | DateRelation::IsNot => {
            let [value] = sql_values.as_slice() else {
                return Err(fault(format!(
                    "Date filter {:?} is not implemented",
                    relation.as_str()
                )));
            };
            let mut expr = SqlExpr::raw(if date_relation == DateRelation::IsNot {
                "NOT ("
            } else {
                "("
            });
            expr.push_expr(column);
            expr.push_sql(" IS ");
            expr.push_param(value.clone());
            expr.push_sql(")");
            Ok(expr)
        }
        DateRelation::GreaterThan | DateRelation::LessThan => {
            let [value] = sql_values.as_slice() else {
                return Err(fault(format!(
                    "Date filter {:?} is not implemented",
                    relation.as_str()
                )));
            };
            let mut expr = column;
            expr.push_sql(if date_relation == DateRelation::GreaterThan {
                " > "
            } else {
                " < "
            });
            expr.push_param(value.clone());
            Ok(expr)
        }
        DateRelation::Between => {
            let [low, high] = sql_values.as_slice() else {
                return Err(fault(format!(
                    "Date filter {:?} is not implemented",
                    relation.as_str()
                )));
            };
            let mut expr = column;
            expr.push_sql(" BETWEEN ");
            expr.push_param(low.clone());
            expr.push_sql(" AND ");
            expr.push_param(high.clone());
            Ok(expr)
        }
        DateRelation::In | DateRelation::NotIn => {
            if sql_values.is_empty() {
                return Ok(SqlExpr::raw(if date_relation == DateRelation::In {
                    "0"
                } else {
                    "1"
                }));
            }
            let parts = sql_values
                .into_iter()
                .map(|value| {
                    let mut part = column.clone();
                    part.push_sql(" IS ");
                    part.push_param(value);
                    part
                })
                .collect();
            Ok(SqlExpr::wrap(
                if date_relation == DateRelation::NotIn {
                    "NOT ("
                } else {
                    "("
                },
                SqlExpr::join(parts, " OR "),
                ")",
            ))
        }
        DateRelation::Relative(_) => unreachable!("handled above"),
    }
}

/// Match UTC date or datetime ranges, including nulls in negative filters.
fn relative_date_filter(
    column: &SqlExpr,
    relation: RelativeDateRelation,
    values: &[Value],
    clock: &str,
    is_datetime: bool,
) -> ReadResult<SqlExpr> {
    match relation {
        RelativeDateRelation::InLast
        | RelativeDateRelation::NotInLast
        | RelativeDateRelation::InNext
        | RelativeDateRelation::NotInNext => {
            let [Value::Number(count), Value::String(unit)] = values else {
                return Err(fault("Relative date filter requires a count and unit"));
            };
            let count = count
                .as_i64()
                .filter(|count| *count >= 0)
                .ok_or_else(|| fault("Relative date count must be a nonnegative integer"))?;
            let (count, unit) = RelativeDateUnit::parse(unit)?.to_sqlite_modifier(count)?;
            let past = matches!(
                relation,
                RelativeDateRelation::InLast | RelativeDateRelation::NotInLast
            );
            let negative = matches!(
                relation,
                RelativeDateRelation::NotInLast | RelativeDateRelation::NotInNext
            );
            let modifier = format!("{}{count} {unit}", if past { "-" } else { "+" });
            let function = if is_datetime { "julianday" } else { "date" };
            let col = if is_datetime {
                SqlExpr::wrap("julianday(", column.clone(), ")")
            } else {
                column.clone()
            };
            let mut range = SqlExpr::raw("(");
            range.push_expr(col.clone());
            range.push_sql(&format!(" {} {function}(", if past { ">=" } else { "<=" }));
            range.push_param(SqlValue::Text(clock.to_owned()));
            range.push_sql(", ");
            range.push_param(SqlValue::Text(modifier));
            range.push_sql(", 'floor') AND ");
            range.push_expr(col);
            range.push_sql(&format!(" {} {function}(", if past { "<=" } else { ">=" }));
            range.push_param(SqlValue::Text(clock.to_owned()));
            range.push_sql("))");
            Ok(if negative {
                SqlExpr::wrap("NOT COALESCE(", range, ", 0)")
            } else {
                range
            })
        }
        RelativeDateRelation::Calendar(period) => {
            let [Value::Number(offset)] = values else {
                return Err(fault("Calendar filter requires one offset"));
            };
            let offset = offset
                .as_i64()
                .ok_or_else(|| fault("Calendar offset must be an integer"))?;
            let col = if is_datetime {
                SqlExpr::wrap("date(", column.clone(), ")")
            } else {
                column.clone()
            };
            match period {
                CalendarPeriod::Day => {
                    let mut expr = col;
                    expr.push_sql(" = date(");
                    expr.push_param(SqlValue::Text(clock.to_owned()));
                    expr.push_sql(", ");
                    expr.push_param(SqlValue::Text(format!("{:+} days", offset.signum())));
                    expr.push_sql(")");
                    Ok(expr)
                }
                CalendarPeriod::Week | CalendarPeriod::Month | CalendarPeriod::Year => {
                    let (start, first, next) = match period {
                        CalendarPeriod::Week => {
                            if !(-52_000..=52_000).contains(&offset) {
                                return Err(fault("Calendar week offset is too large"));
                            }
                            let (first, next) = match offset {
                                offset if offset < 0 => (offset * 7, 0),
                                0 => (0, 7),
                                offset => (7, (offset + 1) * 7),
                            };
                            (
                                "'-6 days', 'weekday 0'",
                                format!("{first:+} days"),
                                format!("{next:+} days"),
                            )
                        }
                        CalendarPeriod::Month => (
                            "'start of month'",
                            format!("{:+} months", offset.signum()),
                            format!("{:+} months", offset.signum() + 1),
                        ),
                        CalendarPeriod::Year => (
                            "'start of year'",
                            format!("{:+} years", offset.signum()),
                            format!("{:+} years", offset.signum() + 1),
                        ),
                        CalendarPeriod::Day => unreachable!("handled above"),
                    };
                    let mut expr = SqlExpr::raw("(");
                    expr.push_expr(col.clone());
                    expr.push_sql(" >= date(");
                    expr.push_param(SqlValue::Text(clock.to_owned()));
                    expr.push_sql(&format!(", {start}, "));
                    expr.push_param(SqlValue::Text(first));
                    expr.push_sql(") AND ");
                    expr.push_expr(col);
                    expr.push_sql(" < date(");
                    expr.push_param(SqlValue::Text(clock.to_owned()));
                    expr.push_sql(&format!(", {start}, "));
                    expr.push_param(SqlValue::Text(next));
                    expr.push_sql("))");
                    Ok(expr)
                }
            }
        }
    }
}

/// Match entity-type names case-sensitively, including null-aware negative filters.
fn entity_type_filter(
    entity: &Entity,
    name: &str,
    relation: ParsedRelation<'_>,
    values: &[Value],
    column: Option<SqlExpr>,
) -> ReadResult<SqlExpr> {
    let (membership, negative) = match relation {
        ParsedRelation::Known(Relation::Is) => (false, false),
        ParsedRelation::Known(Relation::IsNot) => (false, true),
        ParsedRelation::Known(Relation::In) => (true, false),
        ParsedRelation::Known(Relation::NotIn) => (true, true),
        _ => return Err(fault("Unsupported entity-type filter relation")),
    };
    if values.is_empty() || (!membership && values.len() != 1) {
        return Err(fault("Invalid entity-type filter values"));
    }
    let column = match column {
        Some(column) => column,
        None => SqlExpr::raw(schema::quote(scalar_column(entity, name)?)),
    };
    let mut comparisons = Vec::new();
    for value in values {
        let operand = match value {
            Value::Null if !membership => SqlValue::Null,
            Value::String(value) if !membership && value.is_empty() => SqlValue::Null,
            Value::String(value) => SqlValue::Text(value.clone()),
            _ => return Err(fault("Invalid entity-type filter value")),
        };
        let mut comparison = column.clone();
        comparison.push_sql(" IS ");
        comparison.push_param(operand);
        comparisons.push(comparison);
    }
    Ok(SqlExpr::wrap(
        if negative { "NOT (" } else { "(" },
        SqlExpr::join(comparisons, " OR "),
        ")",
    ))
}

/// Build JSONB equality or containment filters using PostgreSQL-style structural comparison.
fn jsonb_filter(
    entity: &Entity,
    name: &str,
    relation: ParsedRelation<'_>,
    values: &[Value],
    column: Option<SqlExpr>,
) -> ReadResult<SqlExpr> {
    let (contains, negative) = match relation {
        ParsedRelation::Known(Relation::Is) => (false, false),
        ParsedRelation::Known(Relation::IsNot) => (false, true),
        ParsedRelation::Known(Relation::Contains) => (true, false),
        ParsedRelation::Known(Relation::NotContains) => (true, true),
        _ => return Err(fault("Unsupported JSONB filter relation")),
    };
    let [value] = values else {
        return Err(fault("JSONB filter requires one value"));
    };
    let operand = match value {
        Value::Null if !contains => None,
        Value::String(value) if value.is_empty() && contains => {
            return Ok(SqlExpr::raw(if column.is_some() && !negative {
                "1"
            } else {
                "0"
            }));
        }
        Value::String(value) if value.is_empty() => None,
        Value::String(value) => Some(
            serde_json::from_str::<Value>(value)
                .map_err(|_| fault("Invalid JSONB filter value"))?,
        ),
        Value::Object(_) => Some(value.clone()),
        _ => return Err(fault("Invalid JSONB filter value")),
    };
    let column = match column {
        Some(column) => column,
        None => SqlExpr::raw(schema::quote(scalar_column(entity, name)?)),
    };
    let Some(operand) = operand else {
        let mut expression = column;
        expression.push_sql(if negative { " IS NOT NULL" } else { " IS NULL" });
        return Ok(expression);
    };
    let mut expression = SqlExpr::raw(if negative { "NOT (" } else { "(" });
    expression.push_expr(column.clone());
    expression.push_sql(" IS NOT NULL AND ");
    expression.push_sql(if contains {
        "fake_sg_jsonb_contains("
    } else {
        "fake_sg_jsonb_equal("
    });
    expression.push_expr(column);
    expression.push_sql(", ");
    expression.push_param(SqlValue::Text(operand.to_string()));
    expression.push_sql("))");
    Ok(expression)
}

/// Compare JSON values structurally, with decimal numbers compared by numeric value.
fn jsonb_equal(
    left: &Value,
    right: &Value,
) -> Result<bool, Box<dyn std::error::Error + Send + Sync>> {
    Ok(match (left, right) {
        (Value::Number(a), Value::Number(b)) => {
            BigDecimal::from_str(&a.to_string())? == BigDecimal::from_str(&b.to_string())?
        }
        (Value::Array(a), Value::Array(b)) => {
            if a.len() != b.len() {
                false
            } else {
                let mut equal = true;
                for (left, right) in a.iter().zip(b) {
                    if !jsonb_equal(left, right)? {
                        equal = false;
                        break;
                    }
                }
                equal
            }
        }
        (Value::Object(a), Value::Object(b)) => {
            if a.len() != b.len() {
                false
            } else {
                let mut equal = true;
                for (key, left) in a {
                    match b.get(key) {
                        Some(right) if jsonb_equal(left, right)? => {}
                        _ => {
                            equal = false;
                            break;
                        }
                    }
                }
                equal
            }
        }
        _ => left == right,
    })
}

/// Match JSONB containment recursively, ignoring array order and duplicate elements.
fn jsonb_contains(
    left: &Value,
    right: &Value,
) -> Result<bool, Box<dyn std::error::Error + Send + Sync>> {
    match (left, right) {
        (Value::Object(a), Value::Object(b)) => {
            for (key, value) in b {
                match a.get(key) {
                    Some(candidate)
                        if match (candidate, value) {
                            (Value::Array(_), Value::Array(_))
                            | (Value::Object(_), Value::Object(_)) => {
                                jsonb_contains(candidate, value)?
                            }
                            _ => jsonb_equal(candidate, value)?,
                        } => {}
                    _ => return Ok(false),
                }
            }
            Ok(true)
        }
        (Value::Array(a), Value::Array(b)) => {
            for value in b {
                let mut found = false;
                for candidate in a {
                    let matches = match (candidate, value) {
                        (Value::Array(_), Value::Array(_))
                        | (Value::Object(_), Value::Object(_)) => jsonb_contains(candidate, value)?,
                        _ => jsonb_equal(candidate, value)?,
                    };
                    if matches {
                        found = true;
                        break;
                    }
                }
                if !found {
                    return Ok(false);
                }
            }
            Ok(true)
        }
        (Value::Array(a), value) if !value.is_array() && !value.is_object() => {
            for candidate in a {
                if jsonb_equal(candidate, value)? {
                    return Ok(true);
                }
            }
            Ok(false)
        }
        _ => jsonb_equal(left, right),
    }
}

/// Match text case-insensitively while treating null and empty text alike.
#[allow(
    clippy::too_many_arguments,
    reason = "The filter needs entity/type metadata for source-compatible faults"
)]
fn text_filter(
    entity_name: &str,
    entity: &Entity,
    name: &str,
    data_type: &str,
    list_only: bool,
    relation: ParsedRelation<'_>,
    values: &[Value],
    column: Option<SqlExpr>,
) -> ReadResult<SqlExpr> {
    let Some(text_relation) = TextRelation::from_parsed(relation, list_only) else {
        let valid = if list_only {
            TextRelation::LIST_VALID
        } else {
            TextRelation::VALID
        };
        return Err(unsupported_relation(
            entity_name,
            name,
            data_type,
            valid,
            relation,
            values,
        ));
    };
    let direct = column.is_none();
    let column = match column {
        Some(column) => column,
        None => SqlExpr::raw(schema::quote(scalar_column(entity, name)?)),
    };
    let stored = column.clone();
    let column = SqlExpr::wrap("COALESCE(", column, ", '')");
    // Direct `in` compares stored text literally, so an empty string never matches
    // null; through a single-entity link, an empty string matches null like `is`.
    let in_operand = if direct {
        stored.clone()
    } else {
        column.clone()
    };
    let mut operands = Vec::new();
    for value in values {
        operands.push(match value {
            Value::Null => String::new(),
            Value::String(value) => value.clone(),
            _ => return Err(invalid_value(entity_name, name, "String, NilClass", value)),
        });
    }
    match text_relation {
        TextRelation::Is | TextRelation::IsNot => {
            let [operand] = operands.as_slice() else {
                return Err(fault(format!(
                    "Text filter {:?} is not implemented",
                    relation.as_str()
                )));
            };
            let mut expr = SqlExpr::raw(if text_relation == TextRelation::IsNot {
                "NOT ("
            } else {
                "("
            });
            expr.push_sql("fake_sg_lower(");
            expr.push_expr(column);
            expr.push_sql(") = fake_sg_lower(");
            expr.push_param(SqlValue::Text(operand.clone()));
            expr.push_sql("))");
            Ok(expr)
        }
        TextRelation::In | TextRelation::NotIn => {
            if operands.is_empty() {
                return Ok(SqlExpr::raw(if text_relation == TextRelation::In {
                    "0"
                } else {
                    "1"
                }));
            }
            let parts = operands
                .into_iter()
                .map(|operand| {
                    let mut part = SqlExpr::wrap("(", in_operand.clone(), " IS NOT NULL AND ");
                    part.push_sql("fake_sg_lower(");
                    part.push_expr(in_operand.clone());
                    part.push_sql(") = fake_sg_lower(");
                    part.push_param(SqlValue::Text(operand));
                    part.push_sql("))");
                    part
                })
                .collect();
            Ok(SqlExpr::wrap(
                if text_relation == TextRelation::NotIn {
                    "NOT ("
                } else {
                    "("
                },
                SqlExpr::join(parts, " OR "),
                ")",
            ))
        }
        TextRelation::Contains | TextRelation::NotContains | TextRelation::StartsWith => {
            let [operand] = operands.as_slice() else {
                return Err(fault(format!(
                    "Text filter {:?} is not implemented",
                    relation.as_str()
                )));
            };
            let comparison = if text_relation == TextRelation::StartsWith {
                "= 1"
            } else {
                "> 0"
            };
            // Stored nulls never contain text, even an empty string.
            let mut expr = SqlExpr::raw(if text_relation == TextRelation::NotContains {
                "NOT ("
            } else {
                "("
            });
            expr.push_expr(stored);
            expr.push_sql(" IS NOT NULL AND instr(fake_sg_lower(");
            expr.push_expr(column);
            expr.push_sql("), fake_sg_lower(");
            expr.push_param(SqlValue::Text(operand.clone()));
            expr.push_sql(&format!(")) {comparison})"));
            Ok(expr)
        }
        TextRelation::EndsWith => {
            let [operand] = operands.as_slice() else {
                return Err(fault(format!(
                    "Text filter {:?} is not implemented",
                    relation.as_str()
                )));
            };
            if operand.is_empty() {
                return Ok(SqlExpr::wrap("(", stored, " IS NOT NULL)"));
            }
            let mut expr = SqlExpr::raw("substr(fake_sg_lower(");
            expr.push_expr(column);
            expr.push_sql("), -length(");
            expr.push_param(SqlValue::Text(operand.clone()));
            expr.push_sql(")) = fake_sg_lower(");
            expr.push_param(SqlValue::Text(operand.clone()));
            expr.push_sql(")");
            Ok(expr)
        }
    }
}

/// Match numeric filters with inclusive ranges and null-aware negative membership.
#[allow(
    clippy::too_many_arguments,
    reason = "The filter needs numeric kind and metadata for faults"
)]
fn number_filter(
    entity_name: &str,
    entity: &Entity,
    name: &str,
    data_type: &str,
    kind: NumericKind,
    relation: ParsedRelation<'_>,
    values: &[Value],
    column: Option<SqlExpr>,
) -> ReadResult<SqlExpr> {
    let Some(numeric_relation) = NumericRelation::from_parsed(relation) else {
        return Err(unsupported_relation(
            entity_name,
            name,
            data_type,
            NumericRelation::VALID,
            relation,
            values,
        ));
    };
    let raw_column = match column {
        Some(column) => column,
        None => SqlExpr::raw(schema::quote(scalar_column(entity, name)?)),
    };
    let column = raw_column;
    let mut sql_values = Vec::with_capacity(values.len());
    for value in values {
        sql_values.push(match (kind, value) {
            (_, Value::Null) => SqlValue::Null,
            (NumericKind::Footage, _) => match super::footage::filter_frames(value) {
                Some(super::footage::Frames::Count(frames)) => SqlValue::Integer(frames),
                Some(super::footage::Frames::Overflow) | Some(super::footage::Frames::Blank) => {
                    return Err(fault(format!(
                        "API read() CRUD ERROR #10: Read failed for entity type [{entity_name}]"
                    )));
                }
                None => {
                    return Err(invalid_value(
                        entity_name,
                        name,
                        "Integer, NilClass, String, Float, BigDecimal",
                        value,
                    ));
                }
            },
            (NumericKind::Real, Value::Number(value)) if value.is_f64() => {
                SqlValue::Real(super::decimal::round(value, data_type)?)
            }
            // Durations also accept floats, compared by numeric value.
            (NumericKind::Integer, Value::Number(value)) if value.is_f64() => {
                SqlValue::Real(value.as_f64().unwrap_or_default())
            }
            (NumericKind::Integer, Value::Number(value)) => {
                SqlValue::Integer(value.as_i64().ok_or_else(|| {
                    invalid_value(
                        entity_name,
                        name,
                        "Integer, NilClass",
                        &Value::Number(value.clone()),
                    )
                })?)
            }
            (NumericKind::Real, _) => {
                return Err(invalid_value(entity_name, name, "Float, NilClass", value));
            }
            (NumericKind::Integer, _) => {
                return Err(invalid_value(entity_name, name, "Integer, NilClass", value));
            }
        });
    }
    match numeric_relation {
        NumericRelation::Is | NumericRelation::IsNot => {
            let [value] = sql_values.as_slice() else {
                return Err(fault(format!(
                    "Number filter {:?} is not implemented",
                    relation.as_str()
                )));
            };
            let mut expr = SqlExpr::raw(if numeric_relation == NumericRelation::IsNot {
                "NOT ("
            } else {
                "("
            });
            expr.push_expr(column);
            expr.push_sql(" IS ");
            expr.push_param(value.clone());
            expr.push_sql(")");
            Ok(expr)
        }
        NumericRelation::GreaterThan | NumericRelation::LessThan => {
            let [value] = sql_values.as_slice() else {
                return Err(fault(format!(
                    "Number filter {:?} is not implemented",
                    relation.as_str()
                )));
            };
            let mut expr = column;
            expr.push_sql(if numeric_relation == NumericRelation::GreaterThan {
                " > "
            } else {
                " < "
            });
            expr.push_param(value.clone());
            Ok(expr)
        }
        NumericRelation::Between => {
            let [low, high] = sql_values.as_slice() else {
                return Err(fault(format!(
                    "Number filter {:?} is not implemented",
                    relation.as_str()
                )));
            };
            let mut expr = column;
            expr.push_sql(" BETWEEN ");
            expr.push_param(low.clone());
            expr.push_sql(" AND ");
            expr.push_param(high.clone());
            Ok(expr)
        }
        NumericRelation::In | NumericRelation::NotIn => {
            if sql_values.is_empty() {
                return Ok(SqlExpr::raw(if numeric_relation == NumericRelation::In {
                    "0"
                } else {
                    "1"
                }));
            }
            let parts = sql_values
                .into_iter()
                .map(|value| {
                    let mut part = column.clone();
                    part.push_sql(" IS ");
                    part.push_param(value);
                    part
                })
                .collect();
            Ok(SqlExpr::wrap(
                if numeric_relation == NumericRelation::NotIn {
                    "NOT ("
                } else {
                    "("
                },
                SqlExpr::join(parts, " OR "),
                ")",
            ))
        }
    }
}

/// A requested output field bound to its exact column index(es) in the `SELECT` row.
enum Projection<'a> {
    Scalar {
        name: &'a str,
        column_index: usize,
    },
    Dotted {
        name: &'a str,
        target: &'a Entity,
        leaf: &'a str,
        column_index: usize,
    },
    Entity {
        name: &'a str,
        type_index: usize,
        id_index: usize,
    },
    Multi {
        name: &'a str,
        field: &'a Field,
    },
    /// A multi-entity field read after single-entity hops; `id_index` holds
    /// the owning record's ID, or `NULL` when the hops do not reach one.
    DottedMulti {
        name: &'a str,
        owner: &'a str,
        leaf: &'a str,
        field: &'a Field,
        id_index: usize,
    },
    Password {
        name: &'a str,
    },
    PivotColumn {
        name: &'a str,
    },
    Summary {
        name: &'a str,
        metadata: &'a crate::schema::SummaryMetadata,
    },
    Calculated {
        name: &'a str,
        metadata: &'a crate::schema::CalculatedMetadata,
    },
    DottedComputed {
        name: &'a str,
        target_name: &'a str,
        target: &'a Entity,
        leaf: &'a str,
        target_id_index: usize,
    },
    TagList {
        field: &'a Field,
    },
}

/// Look up an entity's cached display name, returning `None` if the referenced row is missing.
pub(super) fn lookup_display_name(
    schema: &Schema,
    database: &Connection,
    kind: &str,
    id: i64,
) -> ReadResult<Option<String>> {
    if !schema.entities.contains_key(kind) {
        if kind == "DisplayColumn" {
            let has_table: bool = database.query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='_fake_sg_display_column_ids')",
                [],
                |row| row.get(0),
            )?;
            if has_table {
                return Ok(database
                    .query_row(
                        "SELECT field_name FROM _fake_sg_display_column_ids WHERE display_column_id = ?1",
                        [id],
                        |row| row.get::<_, String>(0),
                    )
                    .optional()?);
            }
        }
        return Ok(None);
    }
    let column = schema::quote(display_column(schema, kind)?);
    let display: Option<Option<String>> = database
        .query_row(
            &format!("SELECT {column} FROM {} WHERE id = ?1", schema::quote(kind)),
            [id],
            |row| row.get(0),
        )
        .optional()?;
    // Reply links name an empty reply with an empty string, unlike its null display field.
    if kind == "Reply" {
        return Ok(display.map(Option::unwrap_or_default));
    }
    Ok(display.flatten())
}

/// Read the template Task ID of a linked Task, if the schema stores one.
fn template_task_id(schema: &Schema, database: &Connection, id: i64) -> ReadResult<Option<i64>> {
    let Some((_, id_column)) = schema
        .entities
        .get("Task")
        .and_then(|task| task.fields.get("template_task"))
        .and_then(|field| field.storage.entity_columns())
    else {
        return Ok(None);
    };
    let template: Option<Option<i64>> = database
        .query_row(
            &format!(
                "SELECT {} FROM \"Task\" WHERE id = ?1",
                schema::quote(id_column)
            ),
            [id],
            |row| row.get(0),
        )
        .optional()?;
    Ok(template.flatten())
}

/// Read connection endpoints and their display names for one multi-entity value.
pub(super) fn multi_values(
    schema: &Schema,
    database: &Connection,
    owner: &str,
    owner_id: i64,
    name: &str,
    link: &Field,
    has_retired_table: bool,
) -> ReadResult<Value> {
    let route = multi_route(schema, owner, name, link)?;
    let visibility = if has_retired_table {
        connection_visibility(&route, "c")
    } else {
        String::new()
    };
    let mut statement = database.prepare(&format!(
        "SELECT c.{}, c.{} FROM {} c WHERE c.{} = ?1 AND c.{} = ?2{} ORDER BY c.{}, c.{}",
        schema::quote(route.target_type),
        schema::quote(route.target_id),
        route_source(&route),
        schema::quote(route.source_type),
        schema::quote(route.source_id),
        visibility,
        schema::quote(route.target_type),
        schema::quote(route.target_id)
    ))?;
    let links = statement
        .query_map((owner, owner_id), |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    let mut values = Vec::new();
    for (kind, id) in links {
        let display = lookup_display_name(schema, database, &kind, id)?;
        values.push((kind, id, display));
    }
    // The source orders linked entities by case-insensitive display name, then ID.
    values.sort_by_cached_key(|(_, id, display)| {
        (
            display.as_deref().unwrap_or_default().to_ascii_lowercase(),
            *id,
        )
    });
    let mut results = Vec::with_capacity(values.len());
    for (kind, id, display) in values {
        let mut link = serde_json::Map::new();
        link.insert("id".to_owned(), json!(id));
        // Connection-backed Task links also expose the Task's template.
        if kind == "Task" && route.reverse_columns.is_none() {
            link.insert(
                "template_task_id".to_owned(),
                template_task_id(schema, database, id)?.map_or(Value::Null, Value::from),
            );
        }
        link.insert("name".to_owned(), json!(display));
        link.insert("type".to_owned(), json!(kind));
        results.push(Value::Object(link));
    }
    Ok(Value::Array(results))
}

/// Return a script key as the source reads it: empty when unset, otherwise a mask.
fn script_key_mask(value: &SqlValue) -> Value {
    match value {
        SqlValue::Null => Value::String(String::new()),
        SqlValue::Text(text) if text.is_empty() => Value::String(String::new()),
        _ => Value::String("*******".to_owned()),
    }
}

/// Decode a SQLite scalar value according to its schema `FieldType`.
pub(super) fn decode_scalar_value(
    schema: &Schema,
    database: &Connection,
    field_name: &str,
    data_type: Option<&FieldType>,
    value: SqlValue,
    prefs: &SitePreferences,
) -> ReadResult<Value> {
    if matches!(value, SqlValue::Null) {
        return Ok(Value::Null);
    }
    match (data_type, value) {
        (None, SqlValue::Integer(value)) => Ok(json!(value)),
        (
            Some(FieldType::Number(_) | FieldType::Duration(_) | FieldType::Timecode(_)),
            SqlValue::Integer(value),
        ) => Ok(json!(value)),
        (Some(FieldType::Footage(_)), SqlValue::Integer(frames)) => {
            Ok(super::footage::format_with(
                frames,
                prefs.format_footage_fields(),
                prefs.frames_per_foot(),
            ))
        }
        (Some(FieldType::Float(_) | FieldType::Currency(_)), SqlValue::Real(value))
            if value.is_finite() =>
        {
            Ok(json!(value))
        }
        (Some(FieldType::Percent(_)), SqlValue::Real(value)) if value.is_finite() => {
            if value.fract() == 0.0 && value >= i64::MIN as f64 && value < -(i64::MIN as f64) {
                Ok(json!(value as i64))
            } else {
                Ok(json!(value))
            }
        }
        (Some(FieldType::Checkbox(_)), SqlValue::Integer(0)) => Ok(json!(false)),
        (Some(FieldType::Checkbox(_)), SqlValue::Integer(1)) => Ok(json!(true)),
        (Some(FieldType::Password(_)), _) => Ok(Value::String("*******".to_owned())),
        (Some(FieldType::Url(_)), SqlValue::Text(value)) => {
            let parsed: Value = serde_json::from_str(&value)
                .map_err(|_| fault(format!("Invalid stored URL for {field_name:?}")))?;
            if !parsed.is_object() {
                return Err(fault(format!("Invalid stored URL for {field_name:?}")));
            }
            super::url::materialize(schema, database, parsed)
        }
        (Some(FieldType::Jsonb(_)), SqlValue::Text(value)) => serde_json::from_str(&value)
            .map_err(|_| fault(format!("Invalid stored JSONB for {field_name:?}"))),
        (Some(FieldType::Serializable(_)), SqlValue::Text(value)) => {
            let leaf_name = field_name.rsplit('.').next().unwrap_or(field_name);
            if matches!(
                leaf_name,
                "tracking_settings" | "filters" | "splits" | "split_durations"
            ) {
                let parsed: Value = serde_json::from_str(&value)
                    .map_err(|_| fault(format!("Invalid stored value for {field_name:?}")))?;
                let valid = match leaf_name {
                    "tracking_settings" => parsed.is_object(),
                    "filters" => parsed.is_object() || parsed.is_array(),
                    "splits" | "split_durations" => parsed.is_array(),
                    _ => false,
                };
                if !valid {
                    return Err(fault(format!("Invalid stored value for {field_name:?}")));
                }
                Ok(parsed)
            } else {
                Ok(serde_json::from_str(&value).unwrap_or(Value::String(value)))
            }
        }
        (Some(FieldType::Serializable(_)), SqlValue::Integer(value)) => Ok(json!(value)),
        (Some(FieldType::Serializable(_)), SqlValue::Real(value)) if value.is_finite() => {
            Ok(json!(value))
        }
        (
            Some(
                FieldType::Text(_)
                | FieldType::Uuid(_)
                | FieldType::List(_)
                | FieldType::StatusList(_)
                | FieldType::Date(_)
                | FieldType::DateTime(_)
                | FieldType::Color(_)
                | FieldType::EntityType(_)
                | FieldType::Image(_)
                | FieldType::SystemTaskType(_),
            ),
            SqlValue::Text(value),
        ) => Ok(json!(value)),
        _ => Err(fault(format!("Invalid stored value for {field_name:?}"))),
    }
}

/// Match Versions linked to active CutItems belonging to the requested Cut.
fn cut_shot_versions_filter(
    schema: &Schema,
    entity: &Entity,
    cut_id: Option<i64>,
    has_retired_table: bool,
) -> ReadResult<SqlExpr> {
    let Some(cut_id) = cut_id else {
        return Ok(SqlExpr::raw("0"));
    };
    let (version_kind, version_id) = entity_columns(field(entity, "entity")?)?;
    let cut_item = schema
        .entities
        .get("CutItem")
        .ok_or_else(|| fault("CutItem schema is missing"))?;
    let (cut_kind, cut_column) = entity_columns(field(cut_item, "cut")?)?;
    let (shot_kind, shot_column) = entity_columns(field(cut_item, "shot")?)?;
    let mut expr = SqlExpr::raw(format!(
        "(t.{} = 'Shot' AND EXISTS (SELECT 1 FROM {} ci WHERE ci.{} = 'Cut' AND ci.{} = ",
        schema::quote(version_kind),
        schema::quote("CutItem"),
        schema::quote(cut_kind),
        schema::quote(cut_column),
    ));
    expr.push_param(SqlValue::Integer(cut_id));
    expr.push_sql(&format!(
        " AND ci.{} = 'Shot' AND ci.{} = t.{}",
        schema::quote(shot_kind),
        schema::quote(shot_column),
        schema::quote(version_id),
    ));
    if has_retired_table {
        expr.push_sql(&format!(
            " AND NOT EXISTS (SELECT 1 FROM _fake_sg_retired_entities r WHERE \
             (r.entity_type = 'CutItem' AND r.entity_id = ci.id) OR \
             (r.entity_type = 'Shot' AND r.entity_id = t.{}))",
            schema::quote(version_id)
        ));
    }
    expr.push_sql("))");
    Ok(expr)
}

/// Rank the already-filtered candidates using the selected server preset.
fn latest_preset_filter(
    schema: &Schema,
    entity: &Entity,
    table: &str,
    preset: LatestPreset,
    predicate: &SqlExpr,
    has_retired_table: bool,
) -> ReadResult<SqlExpr> {
    let (entity_kind, entity_id) = entity_columns(field(entity, "entity")?)?;
    let entity_kind = schema::quote(entity_kind);
    let entity_id = schema::quote(entity_id);
    let mut partition = vec![format!("t.{entity_kind}"), format!("t.{entity_id}")];
    let mut required = String::new();
    let order = match preset {
        LatestPreset::VersionCreated | LatestPreset::VersionPipeline => {
            required.push_str(&format!(
                "t.{entity_kind} IS NOT NULL AND t.{entity_id} IS NOT NULL AND "
            ));
            if has_retired_table {
                required.push_str(&format!(
                    "NOT EXISTS (SELECT 1 FROM _fake_sg_retired_entities r WHERE r.entity_type = t.{entity_kind} AND r.entity_id = t.{entity_id}) AND "
                ));
            }
            let created = schema::quote(scalar_column(entity, "created_at")?);
            let step_order = if matches!(preset, LatestPreset::VersionPipeline) {
                let (task_kind, task_id) = entity_columns(field(entity, "sg_task")?)?;
                let task = schema
                    .entities
                    .get("Task")
                    .ok_or_else(|| fault("Task schema is missing"))?;
                let (step_kind, step_id) = entity_columns(field(task, "step")?)?;
                let step = schema
                    .entities
                    .get("Step")
                    .ok_or_else(|| fault("Step schema is missing"))?;
                let list_order = schema::quote(scalar_column(step, "list_order")?);
                format!(
                    "(SELECT s.{list_order} FROM {} q JOIN {} s ON q.{} = 'Step' AND s.id = q.{} WHERE t.{} = 'Task' AND q.id = t.{}) DESC, ",
                    schema::quote("Task"),
                    schema::quote("Step"),
                    schema::quote(step_kind),
                    schema::quote(step_id),
                    schema::quote(task_kind),
                    schema::quote(task_id)
                )
            } else {
                String::new()
            };
            format!("{step_order}t.{created} DESC, t.id DESC")
        }
        LatestPreset::CutRevision => {
            partition.push(format!(
                "t.{}",
                schema::quote(scalar_column(entity, "code")?)
            ));
            let revision = schema::quote(scalar_column(entity, "revision_number")?);
            format!("t.{revision} DESC, t.id DESC")
        }
        LatestPreset::PublishedCreated | LatestPreset::PublishedVersion => {
            let name = schema::quote(scalar_column(entity, "name")?);
            partition.push(format!("t.{name}"));
            required.push_str(&format!("t.{entity_kind} IS NOT NULL AND t.{entity_id} IS NOT NULL AND t.{name} IS NOT NULL AND "));
            for link_name in ["task", "published_file_type"] {
                let (kind, id) = entity_columns(field(entity, link_name)?)?;
                let kind = schema::quote(kind);
                let id = schema::quote(id);
                partition.extend([format!("t.{kind}"), format!("t.{id}")]);
                required.push_str(&format!("t.{kind} IS NOT NULL AND t.{id} IS NOT NULL AND "));
            }
            let field_name = if matches!(preset, LatestPreset::PublishedVersion) {
                "version_number"
            } else {
                "created_at"
            };
            let column = schema::quote(scalar_column(entity, field_name)?);
            let id_order = if matches!(preset, LatestPreset::PublishedCreated) {
                "DESC"
            } else {
                "ASC"
            };
            format!("t.{column} DESC, t.id {id_order}")
        }
    };
    let mut latest = SqlExpr::raw(format!(
        "t.id IN (SELECT id FROM (SELECT t.id, ROW_NUMBER() OVER \
         (PARTITION BY {} ORDER BY {order}) AS position FROM {table} t WHERE {required}(",
        partition.join(", ")
    ));
    latest.push_expr(predicate.clone());
    latest.push_sql(")) ranked WHERE position = 1)");
    Ok(latest)
}

/// Read a page of records, returning paging information expected by shotgun_api3.
pub(super) fn read(
    schema: &Schema,
    database: &Database,
    params: Option<&Value>,
    claim: Option<&super::identity::Claim>,
) -> ReadResult<Value> {
    let mut database = database.open_read_only()?;
    let transaction = database.transaction()?;
    super::write::initialize_actor(schema, &transaction, claim)?;
    super::user_state::initialize(&transaction)?;
    let result = read_in_transaction(schema, &transaction, params, VisibilityMode::Read)?;
    transaction.commit()?;
    Ok(result)
}

/// Lowercase text the way Shotgun's PostgreSQL `LOWER()` does.
fn shotgun_lower(value: &str) -> String {
    value
        .chars()
        .flat_map(|character| {
            if character == '\u{130}' {
                'i'.to_lowercase()
            } else {
                character.to_lowercase()
            }
        })
        .collect()
}

/// Map a lowercased character to its Latin base primary weights and secondary diacritic weight.
///
/// Returns `None` for variable punctuation/whitespace (which are ignored at primary and
/// secondary levels and compared by position and code point at the quaternary level).
fn collation_weights(ch: char) -> Option<(Vec<u32>, u16)> {
    use unicode_general_category::{GeneralCategory, get_general_category};

    // Match glibc `en_US.UTF-8`: ASCII punctuation, spaces, and non-currency symbols
    // are variable; `$` is a currency symbol that sorts after punctuation and before digits.
    if ch.is_ascii() {
        return match ch {
            '$' => Some((vec![0x0100], 1)),
            '0'..='9' => Some((vec![0x0200 + u32::from(ch as u8 - b'0')], 1)),
            'a'..='z' => Some((vec![0x0300 + u32::from(ch as u8 - b'a')], 1)),
            _ => None,
        };
    }

    // Common Latin-1 / Latin Extended accented letters and expansions in `en_US.UTF-8` order.
    let latin = |base: char, sec: u16| Some((vec![0x0300 + u32::from(base as u8 - b'a')], sec));
    match ch {
        'á' => return latin('a', 2),
        'à' => return latin('a', 3),
        'â' => return latin('a', 5),
        'ã' => return latin('a', 6),
        'ä' => return latin('a', 7),
        'å' => return latin('a', 8),
        'æ' => return Some((vec![0x0300, 0x0304], 16)),
        'ç' => return latin('c', 9),
        'é' => return latin('e', 2),
        'è' => return latin('e', 3),
        'ê' => return latin('e', 5),
        'ë' => return latin('e', 7),
        'í' => return latin('i', 2),
        'ì' => return latin('i', 3),
        'î' => return latin('i', 5),
        'ï' => return latin('i', 7),
        'ñ' => return latin('n', 6),
        'ó' => return latin('o', 2),
        'ò' => return latin('o', 3),
        'ô' => return latin('o', 5),
        'õ' => return latin('o', 6),
        'ö' => return latin('o', 7),
        'ø' => return latin('o', 10),
        'œ' => return Some((vec![0x030E, 0x0304], 16)),
        'ß' => return Some((vec![0x0312, 0x0312], 16)),
        'ú' => return latin('u', 2),
        'ù' => return latin('u', 3),
        'û' => return latin('u', 5),
        'ü' => return latin('u', 7),
        'ý' => return latin('y', 2),
        'ÿ' => return latin('y', 7),
        _ => {}
    }

    match get_general_category(ch) {
        GeneralCategory::CurrencySymbol => Some((vec![0x0101 + (ch as u32 & 0xFFFF)], 1)),
        GeneralCategory::SpaceSeparator
        | GeneralCategory::LineSeparator
        | GeneralCategory::ParagraphSeparator
        | GeneralCategory::Control
        | GeneralCategory::Format
        | GeneralCategory::ConnectorPunctuation
        | GeneralCategory::DashPunctuation
        | GeneralCategory::OpenPunctuation
        | GeneralCategory::ClosePunctuation
        | GeneralCategory::InitialPunctuation
        | GeneralCategory::FinalPunctuation
        | GeneralCategory::OtherPunctuation
        | GeneralCategory::MathSymbol
        | GeneralCategory::ModifierSymbol
        | GeneralCategory::OtherSymbol => None,
        _ => Some((vec![0x0400 + ch as u32], 1)),
    }
}

/// Build a byte-comparable sort key matching Shotgun's PostgreSQL `LOWER(col)` `en_US.UTF-8` collation.
///
/// Primary weights ignore variable punctuation and compare currency, digits, and base letters;
/// secondary weights distinguish diacritics and expansions (`á < à < â < ä`, `ss < ß`);
/// quaternary weights record variable punctuation by position and code point (`-ab < _ab < a-b < ab < ab-`).
/// Case differences fold away before weighting so case-only variants tie for secondary sorts.
pub(super) fn text_sort_key(value: &str) -> Vec<u8> {
    let lowered = shotgun_lower(value);
    let mut primary = Vec::new();
    let mut secondary = Vec::new();
    let mut quaternary = Vec::new();

    for ch in lowered.chars() {
        if let Some((primaries, sec)) = collation_weights(ch) {
            for p in primaries {
                primary.extend_from_slice(&p.to_be_bytes());
                secondary.extend_from_slice(&sec.to_be_bytes());
            }
            quaternary.extend_from_slice(&u32::MAX.to_be_bytes());
        } else {
            quaternary.extend_from_slice(&(ch as u32).to_be_bytes());
        }
    }

    let mut key = Vec::with_capacity(primary.len() + secondary.len() + quaternary.len() + 6);
    key.extend_from_slice(&primary);
    key.extend_from_slice(&[0, 0, 0, 0]);
    key.extend_from_slice(&secondary);
    key.extend_from_slice(&[0, 0]);
    key.extend_from_slice(&quaternary);
    key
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
    register_read_functions(transaction)?;
    let prefs = SitePreferences::load(transaction)?;
    let (name, entity, deferred) = validate::request(schema, &prefs, params)?;
    let permissions = if visibility == VisibilityMode::Internal {
        None
    } else {
        super::permissions::ReadPermissions::load(schema, transaction)?
    };
    if let Some(permissions) = &permissions
        && let Some(rule) = permissions.entity_rule(name)?
    {
        return Err(fault(permissions.entity_fault(name, rule)?));
    }
    for (path, message) in deferred.messages {
        if let (Some(permissions), Some(path)) = (&permissions, path)
            && !permissions.path_visible(name, &path)?
        {
            continue;
        }
        return Err(fault(message));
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
            return Err(fault(validate::crud_error(name)));
        }
    }
    let mut request = ReadRequest::parse(params)?;
    if let Some(permissions) = &permissions {
        if !request.filters.retain_visible(permissions, name)? {
            request.filters = FilterNode::Group {
                operator: LogicalOperator::And,
                conditions: Vec::new(),
            };
        }
        // A translated `tag_list` is visible exactly when `tags` is.
        let tag_list_alias =
            prefs.enable_tag_list_translation() && entity.fields.contains_key("tags");
        let mut visible = Vec::with_capacity(request.return_fields.len());
        for field in &request.return_fields {
            let path = if tag_list_alias && *field == "tag_list" {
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
    let translate_tag_list =
        prefs.enable_tag_list_translation() && entity.fields.contains_key("tags");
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
    let clock: String = transaction.query_row("SELECT datetime('now')", [], |row| row.get(0))?;

    let mut select_columns = vec![SqlExpr::raw("t.id")];
    let mut fields = Vec::with_capacity(request.return_fields.len());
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
            let (target, leaf) = (dotted.entity, dotted.leaf);
            match dotted.leaf_type()? {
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
                        target,
                        leaf,
                        column_index,
                    });
                }
                Some(FieldType::PivotColumn(_)) => {
                    fields.push(Projection::PivotColumn { name: field_name });
                }
                Some(FieldType::Summary(_) | FieldType::Calculated(_)) => {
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
                    let column = if leaf == "id" {
                        "id"
                    } else {
                        scalar_column(target, leaf)?
                    };
                    let column_index = select_columns.len();
                    select_columns.push(dotted::scalar_through(
                        &dotted.hops,
                        "t",
                        column,
                        has_retired_table,
                    )?);
                    fields.push(Projection::Dotted {
                        name: field_name,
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
                _ if super::user_state::kind(name, field_name).is_some() => {
                    let column_index = select_columns.len();
                    select_columns.push(SqlExpr::raw(
                        super::user_state::expression(name, field_name)
                            .ok_or_else(|| fault("Per-user field has no expression"))?,
                    ));
                    fields.push(Projection::Scalar {
                        name: field_name,
                        column_index,
                    });
                }
                _ => {
                    let column = scalar_column(entity, field_name)?;
                    let column_index = select_columns.len();
                    select_columns.push(SqlExpr::raw(format!("t.{}", schema::quote(column))));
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
                        target,
                        leaf,
                        column_index,
                    } => {
                        let value: SqlValue = row.get(*column_index)?;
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
    }
    Ok(json!({
        "entities": entities,
        "paging_info": {
            "entity_count": count,
            "current_page": page,
            "page_count": if count <= 0 { 0 } else { (count - 1) / size + 1 },
            "has_next_page": offset.checked_add(size).is_some_and(|end| count > end)
        }
    }))
}

/// Build the value one sort entry orders by, or `None` when Shotgun ignores it.
///
/// Shotgun ignores unknown fields and paths that don't resolve through
/// single-entity links to allowed types, fails a query whose sort path hops
/// through a multi-entity field, orders entity fields by the linked entity's
/// display name, and orders multi-entity fields by the minimum (ascending) or
/// maximum (descending) active linked display name. Text compares
/// case-insensitively, like the source's database collation.
#[allow(clippy::too_many_arguments)]
fn sort_expression(
    schema: &Schema,
    entity_name: &str,
    entity: &Entity,
    path: &str,
    direction: SortDirection,
    alias: &str,
    depth: usize,
    has_retired_table: bool,
) -> ReadResult<Option<SqlExpr>> {
    let (name, rest) = match path.split_once('.') {
        Some((name, rest)) => (name, Some(rest)),
        None => (path, None),
    };
    if name == "id" && rest.is_none() {
        return Ok(Some(SqlExpr::raw(format!("{alias}.id"))));
    }
    let Some(link) = entity.fields.get(name) else {
        return Ok(None);
    };
    let Some(rest) = rest else {
        return match &link.data_type {
            FieldType::Entity(metadata) => {
                let (kind_column, id_column) = entity_columns(link)?;
                let mut choices = Vec::new();
                for target in metadata.allowed_types()?.unwrap_or_default() {
                    if !schema.entities.contains_key(target) {
                        continue;
                    }
                    let display = schema::quote(display_column(schema, target)?);
                    let mut choice =
                        SqlExpr::raw(format!("WHEN {alias}.{} IS ", schema::quote(kind_column)));
                    choice.push_param(SqlValue::Text(target.to_owned()));
                    choice.push_sql(&format!(
                        " THEN (SELECT fake_sg_sort_key(j.{display}) FROM {} j WHERE j.id = {alias}.{})",
                        schema::quote(target),
                        schema::quote(id_column)
                    ));
                    choices.push(choice);
                }
                if choices.is_empty() {
                    return Ok(Some(SqlExpr::raw("NULL")));
                }
                Ok(Some(SqlExpr::wrap(
                    "(CASE ",
                    SqlExpr::join(choices, " "),
                    " END)",
                )))
            }
            FieldType::MultiEntity(metadata) => {
                let route = multi_route(schema, entity_name, name, link)?;
                let mut choices = Vec::new();
                let target_type_col = schema::quote(route.target_type);
                let target_id_col = schema::quote(route.target_id);
                for target in metadata.allowed_types()?.unwrap_or_default() {
                    if !schema.entities.contains_key(target) {
                        continue;
                    }
                    let display = schema::quote(display_column(schema, target)?);
                    let mut choice = SqlExpr::raw(format!("WHEN c.{target_type_col} IS "));
                    choice.push_param(SqlValue::Text(target.to_owned()));
                    choice.push_sql(&format!(
                        " THEN (SELECT fake_sg_sort_key(j.{display}) FROM {} j WHERE j.id = c.{target_id_col})",
                        schema::quote(target),
                    ));
                    choices.push(choice);
                }
                if choices.is_empty() {
                    return Ok(Some(SqlExpr::raw("NULL")));
                }
                let aggregate = match direction {
                    SortDirection::Asc => "MIN",
                    SortDirection::Desc => "MAX",
                };
                let mut expr = SqlExpr::raw(format!("(SELECT {aggregate}(CASE "));
                expr.push_expr(SqlExpr::join(choices, " "));
                expr.push_sql(&format!(
                    " END) FROM {} c WHERE c.{} IS ",
                    route_source(&route),
                    schema::quote(route.source_type),
                ));
                expr.push_param(SqlValue::Text(entity_name.to_owned()));
                expr.push_sql(&format!(
                    " AND c.{} = {alias}.id",
                    schema::quote(route.source_id),
                ));
                if has_retired_table {
                    expr.push_sql(&connection_visibility(&route, "c"));
                }
                expr.push_sql(")");
                Ok(Some(expr))
            }
            // Values computed outside SQL can't be sorted through links.
            FieldType::Summary(_) | FieldType::Calculated(_) => Ok(None),
            FieldType::Timecode(_) => Ok(Some(SqlExpr::raw(format!(
                "CAST({alias}.{} AS INTEGER)",
                schema::quote(scalar_column(entity, name)?)
            )))),
            FieldType::Text(_)
            | FieldType::List(_)
            | FieldType::StatusList(_)
            | FieldType::EntityType(_) => Ok(Some(SqlExpr::raw(format!(
                "fake_sg_sort_key({alias}.{})",
                schema::quote(scalar_column(entity, name)?)
            )))),
            _ => Ok(Some(SqlExpr::raw(format!(
                "{alias}.{}",
                schema::quote(scalar_column(entity, name)?)
            )))),
        };
    };
    let Some((target_name, rest)) = rest.split_once('.') else {
        return Ok(None);
    };
    let allowed = match &link.data_type {
        FieldType::Entity(metadata) => metadata.allowed_types()?,
        FieldType::MultiEntity(_) => return Err(fault(validate::crud_error(entity_name))),
        _ => return Ok(None),
    };
    if allowed.is_some_and(|types| !types.contains(&target_name)) {
        return Ok(None);
    }
    let Some((target_name, target)) = schema
        .entities
        .get_key_value(target_name)
        .filter(|(_, target)| target.official_schema.is_some())
    else {
        return Ok(None);
    };
    let child_alias = format!("s{depth}");
    let Some(inner) = sort_expression(
        schema,
        target_name,
        target,
        rest,
        direction,
        &child_alias,
        depth + 1,
        has_retired_table,
    )?
    else {
        return Ok(None);
    };
    let (kind_column, id_column) = entity_columns(link)?;
    let mut expr = SqlExpr::raw("(SELECT ");
    expr.push_expr(inner);
    expr.push_sql(&format!(
        " FROM {} {child_alias} WHERE {alias}.{} IS ",
        schema::quote(target_name),
        schema::quote(kind_column),
    ));
    expr.push_param(SqlValue::Text(target_name.to_owned()));
    expr.push_sql(&format!(
        " AND {child_alias}.id = {alias}.{}",
        schema::quote(id_column)
    ));
    if has_retired_table {
        expr.push_sql(&format!(
            " AND NOT EXISTS (SELECT 1 FROM _fake_sg_retired_entities r WHERE r.entity_type = {alias}.{} AND r.entity_id = {alias}.{})",
            schema::quote(kind_column), schema::quote(id_column)
        ));
    }
    expr.push_sql(")");
    Ok(Some(expr))
}

/// Convert an in-memory JSON calculated value into a comparable `SqlValue` sort key.
fn json_to_sort_sql_value(value: &Value) -> SqlValue {
    match value {
        Value::Null => SqlValue::Null,
        Value::Bool(flag) => SqlValue::Integer(i64::from(*flag)),
        Value::Number(number) => {
            if let Some(int) = number.as_i64() {
                SqlValue::Integer(int)
            } else {
                SqlValue::Real(number.as_f64().unwrap_or(0.0))
            }
        }
        Value::String(text) => SqlValue::Blob(text_sort_key(text)),
        other => SqlValue::Text(other.to_string()),
    }
}

/// Compare two SQLite sort key values using Shotgun's null ordering (nulls last in both directions).
fn compare_sort_values(
    left: &SqlValue,
    right: &SqlValue,
    direction: SortDirection,
) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    match (left, right) {
        (SqlValue::Null, SqlValue::Null) => Ordering::Equal,
        (SqlValue::Null, _) => Ordering::Greater,
        (_, SqlValue::Null) => Ordering::Less,
        _ => {
            let base = match (left, right) {
                (SqlValue::Integer(a), SqlValue::Integer(b)) => a.cmp(b),
                (SqlValue::Real(a), SqlValue::Real(b)) => a.total_cmp(b),
                (SqlValue::Integer(a), SqlValue::Real(b)) => (*a as f64).total_cmp(b),
                (SqlValue::Real(a), SqlValue::Integer(b)) => a.total_cmp(&(*b as f64)),
                (SqlValue::Text(a), SqlValue::Text(b)) => a.cmp(b),
                (SqlValue::Blob(a), SqlValue::Blob(b)) => a.cmp(b),
                _ => format!("{left:?}").cmp(&format!("{right:?}")),
            };
            match direction {
                SortDirection::Asc => base,
                SortDirection::Desc => base.reverse(),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    //! Exercise relative date SQL with a fixed clock and boundary values.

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
        assert!(read(&schema, &Database::file(path.clone()), Some(&params), None).is_err());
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
        assert!(read(&schema, &Database::file(path.clone()), Some(&params), None).is_ok());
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
        let result = read(&schema, &Database::file(path.clone()), Some(&params), None).unwrap();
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
        let result = read(&schema, &Database::file(path.clone()), Some(&params), None).unwrap();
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
        let result = read(&schema, &Database::file(path.clone()), Some(&params), None).unwrap();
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
