//! Read supported Shotgun fields from a cloned SQLite database.

use std::{collections::BTreeSet, io, path::Path};

use rusqlite::{Connection, OpenFlags, params_from_iter, types::Value as SqlValue};
use serde_json::{Map, Value, json};

use crate::schema::{self, Entity, Field, FieldType, Schema};

/// Return an explicit fault for an unsupported or malformed read request.
fn fault(message: impl Into<String>) -> Box<dyn std::error::Error + Send + Sync> {
    io::Error::other(message.into()).into()
}

/// Logical combinator for nested filter groups.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LogicalOperator {
    And,
    Or,
}

impl LogicalOperator {
    /// Parse a Shotgun filter group operator string.
    fn parse(raw: Option<&str>) -> schema::Result<Self> {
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
    Timecode,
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
    fn parse(raw: &str) -> schema::Result<Self> {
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
    fn to_sqlite_modifier(self, count: i64) -> schema::Result<(i64, &'static str)> {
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
    fn parse(raw: Option<&str>) -> schema::Result<Self> {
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
    fn parse(raw: Option<&str>) -> schema::Result<Self> {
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
    fn parse(value: &'a Value) -> schema::Result<Self> {
        if let Some(conditions) = value.get("conditions") {
            let conditions = conditions
                .as_array()
                .ok_or_else(|| fault("Filter conditions must be a list"))?;
            let operator =
                LogicalOperator::parse(value.get("logical_operator").and_then(Value::as_str))?;
            let conditions = conditions
                .iter()
                .map(Self::parse)
                .collect::<schema::Result<Vec<_>>>()?;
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

    /// Collect all leaf filter paths in this tree.
    fn collect_paths(&self, names: &mut BTreeSet<&'a str>) {
        match self {
            Self::Group { conditions, .. } => {
                for child in conditions {
                    child.collect_paths(names);
                }
            }
            Self::Condition { path, .. } => {
                names.insert(path);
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

/// Validated parameters for a Shotgun `read` JSON-RPC request.
struct ReadRequest<'a> {
    entity_type: &'a str,
    return_fields: Vec<&'a str>,
    filters: FilterNode<'a>,
    return_only: ReturnOnly,
    include_archived_projects: bool,
    sorts: Vec<SortSpec<'a>>,
    paging: PagingSpec,
}

impl<'a> ReadRequest<'a> {
    /// Parse and validate all request parameters up front before building SQL.
    fn parse(params: Option<&'a Value>) -> schema::Result<Self> {
        let params = params.ok_or_else(|| fault("Missing read parameters"))?;
        let entity_type = params
            .get("type")
            .and_then(Value::as_str)
            .ok_or_else(|| fault("Missing entity type"))?;
        if params.get("additional_filter_presets").is_some() {
            return Err(fault("Requested read options are not implemented"));
        }
        let return_fields = params
            .get("return_fields")
            .and_then(Value::as_array)
            .ok_or_else(|| fault("return_fields must be a list"))?
            .iter()
            .map(|value| value.as_str().ok_or_else(|| fault("Invalid return field")))
            .collect::<schema::Result<Vec<_>>>()?;
        let filters = FilterNode::parse(
            params
                .get("filters")
                .ok_or_else(|| fault("Missing filters"))?,
        )?;
        let return_only = ReturnOnly::parse(params.get("return_only").and_then(Value::as_str))?;
        let include_archived_projects = match params.get("include_archived_projects") {
            None => true,
            Some(Value::Bool(flag)) => *flag,
            Some(_) => return Err(fault("Invalid include_archived_projects")),
        };
        let mut sorts = Vec::new();
        if let Some(raw_sorts) = params.get("sorts") {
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
            entity_type,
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
fn field<'a>(entity: &'a Entity, name: &str) -> schema::Result<&'a Field> {
    entity
        .fields
        .get(name)
        .ok_or_else(|| fault(format!("Unknown field {name:?}")))
}

/// Resolve a stored scalar column, rejecting fields whose values cannot yet be returned.
fn scalar_column<'a>(entity: &'a Entity, name: &str) -> schema::Result<&'a str> {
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
        | FieldType::DateTime(_) => field
            .storage
            .scalar_column()
            .ok_or_else(|| fault(format!("Field {name:?} has no stored value"))),
        FieldType::Image(_)
        | FieldType::Url(_)
        | FieldType::Serializable(_)
        | FieldType::EntityType(_)
        | FieldType::Color(_)
        | FieldType::Uuid(_)
        | FieldType::Password(_)
        | FieldType::Jsonb(_)
        | FieldType::Entity(_)
        | FieldType::MultiEntity(_)
        | FieldType::Addressing(_)
        | FieldType::TagList(_)
        | FieldType::Footage(_)
        | FieldType::SystemTaskType(_)
        | FieldType::Calculated(_)
        | FieldType::Summary(_)
        | FieldType::PivotColumn(_)
        | FieldType::Unknown(_) => Err(fault(format!("Reading field {name:?} is not implemented"))),
    }
}

/// Build a parameterized filter expression for supported fields and nested groups.
fn filter(
    schema: &Schema,
    entity_name: &str,
    entity: &Entity,
    node: &FilterNode<'_>,
    parameters: &mut Vec<SqlValue>,
) -> schema::Result<String> {
    match node {
        FilterNode::Group {
            operator,
            conditions,
        } => {
            if conditions.is_empty() {
                return Ok(operator.empty_identity().into());
            }
            let expressions = conditions
                .iter()
                .map(|child| filter(schema, entity_name, entity, child, parameters))
                .collect::<schema::Result<Vec<_>>>()?;
            Ok(format!("({})", expressions.join(operator.sql_separator())))
        }
        FilterNode::Condition {
            path: name,
            relation,
            values,
        } => {
            let name = *name;
            let relation = *relation;
            let values = *values;
            if name != "id" && !name.contains('.') && !entity.fields.contains_key(name) {
                return Err(fault(format!(
                    "API read() {entity_name}.{name} doesn't exist:\n{}",
                    ruby_condition(name, relation.as_str(), values)
                )));
            }
            if name.contains('.') {
                let first = name
                    .split('.')
                    .next()
                    .ok_or_else(|| fault("Invalid dotted path"))?;
                let first_field = field(entity, first)?;
                if matches!(first_field.data_type, FieldType::MultiEntity(_)) {
                    return multi_dotted_filter(
                        schema,
                        entity_name,
                        first,
                        first_field,
                        name,
                        relation,
                        values,
                        parameters,
                    );
                }
                let (target, leaf, column) = dotted_scalar(schema, entity, name, "t")?;
                return scalar_filter(
                    entity_name,
                    target,
                    leaf,
                    relation,
                    values,
                    parameters,
                    Some(&column),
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
                    parameters,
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
                        parameters,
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
                    parameters,
                    None,
                ),
                FieldType::Timecode(_) => number_filter(
                    entity_name,
                    entity,
                    name,
                    target_field.data_type.as_str(),
                    NumericKind::Timecode,
                    relation,
                    values,
                    parameters,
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
                    parameters,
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
                    parameters,
                    None,
                ),
                FieldType::Image(_) => {
                    let Some(eq) = EqualityRelation::from_parsed(relation) else {
                        return Err(fault("Only image presence filters are implemented"));
                    };
                    if values != [Value::Null] {
                        return Err(fault("Only image presence filters are implemented"));
                    }
                    let column = target_field
                        .storage
                        .scalar_column()
                        .ok_or_else(|| fault("Image field has no stored value"))?;
                    Ok(format!(
                        "{} IS {}NULL",
                        schema::quote(column),
                        if eq == EqualityRelation::IsNot {
                            "NOT "
                        } else {
                            ""
                        }
                    ))
                }
                FieldType::Date(_) => {
                    date_filter(entity, name, false, relation, values, parameters, None)
                }
                FieldType::DateTime(_) => {
                    date_filter(entity, name, true, relation, values, parameters, None)
                }
                FieldType::Entity(_) => {
                    entity_filter(schema, target_field, relation, values, parameters)
                }
                FieldType::MultiEntity(_) => multi_filter(
                    schema,
                    entity_name,
                    name,
                    target_field,
                    relation,
                    values,
                    parameters,
                ),
                FieldType::Checkbox(_) => {
                    checkbox_filter(entity, name, relation, values, parameters, None)
                }
                FieldType::Url(_)
                | FieldType::Serializable(_)
                | FieldType::EntityType(_)
                | FieldType::Color(_)
                | FieldType::Uuid(_)
                | FieldType::Password(_)
                | FieldType::Jsonb(_)
                | FieldType::Addressing(_)
                | FieldType::TagList(_)
                | FieldType::Footage(_)
                | FieldType::SystemTaskType(_)
                | FieldType::Calculated(_)
                | FieldType::Summary(_)
                | FieldType::PivotColumn(_)
                | FieldType::Unknown(_) => Err(fault(format!(
                    "Filtering field {name:?} is not implemented"
                ))),
            }
        }
    }
}

/// Match boolean checkbox filters with `is` / `is_not` and null support.
fn checkbox_filter(
    entity: &Entity,
    name: &str,
    relation: ParsedRelation<'_>,
    values: &[Value],
    parameters: &mut Vec<SqlValue>,
    column: Option<&str>,
) -> schema::Result<String> {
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
        Some(column) => column.to_owned(),
        None => schema::quote(scalar_column(entity, name)?),
    };
    let value = match raw_value {
        Value::Null => SqlValue::Null,
        Value::Bool(flag) => SqlValue::Integer(i64::from(*flag)),
        _ => return Err(fault(format!("Unsupported filter value for {name:?}"))),
    };
    parameters.push(value);
    Ok(format!(
        "{}({column} IS ?)",
        if eq == EqualityRelation::IsNot {
            "NOT "
        } else {
            ""
        }
    ))
}

/// Resolve one or more single-entity hops into a correlated scalar expression.
fn dotted_scalar<'a>(
    schema: &'a Schema,
    entity: &'a Entity,
    path: &'a str,
    alias: &str,
) -> schema::Result<(&'a Entity, &'a str, String)> {
    /// Resolve the remaining hops while using a distinct SQL alias for each target.
    fn resolve<'a>(
        schema: &'a Schema,
        entity: &'a Entity,
        parts: &[&'a str],
        alias: &str,
        depth: usize,
    ) -> schema::Result<(&'a Entity, &'a str, String)> {
        if parts.len() == 1 {
            let column = scalar_column(entity, parts[0])?;
            return Ok((
                entity,
                parts[0],
                format!("{alias}.{}", schema::quote(column)),
            ));
        }
        if parts.len() < 3 || parts.len().is_multiple_of(2) {
            return Err(fault("Invalid dotted field path"));
        }
        let link = field(entity, parts[0])?;
        let FieldType::Entity(metadata) = &link.data_type else {
            return Err(fault(
                "Dotted traversal currently requires single-entity links",
            ));
        };
        let (kind_column, id_column) = entity_columns(link)?;
        let target_name = parts[1];
        if metadata
            .allowed_types()?
            .is_some_and(|types| !types.contains(&target_name))
        {
            return Err(fault(format!(
                "Entity type {target_name:?} is not allowed in dotted path"
            )));
        }
        let target = schema
            .entities
            .get(target_name)
            .ok_or_else(|| fault(format!("Unknown dotted entity type {target_name:?}")))?;
        let child_alias = format!("d{depth}");
        let (leaf_entity, leaf_name, inner) =
            resolve(schema, target, &parts[2..], &child_alias, depth + 1)?;
        let kind_literal = target_name.replace('\'', "''");
        Ok((
            leaf_entity,
            leaf_name,
            format!(
                "(SELECT {inner} FROM {} {child_alias} WHERE {alias}.{} IS '{kind_literal}' AND {child_alias}.id = {alias}.{})",
                schema::quote(target_name),
                schema::quote(kind_column),
                schema::quote(id_column)
            ),
        ))
    }
    let parts: Vec<_> = path.split('.').collect();
    resolve(schema, entity, &parts, alias, 0)
}

/// Match a dotted path through a routed multi-entity field using any-match semantics.
#[allow(
    clippy::too_many_arguments,
    reason = "The filter needs schema, route, path, operation and SQL parameters"
)]
fn multi_dotted_filter(
    schema: &Schema,
    owner: &str,
    field_name: &str,
    link: &Field,
    path: &str,
    relation: ParsedRelation<'_>,
    values: &[Value],
    parameters: &mut Vec<SqlValue>,
) -> schema::Result<String> {
    let parts: Vec<_> = path.split('.').collect();
    if parts.len() < 3 || parts.len().is_multiple_of(2) {
        return Err(fault("Invalid dotted field path"));
    }
    let target_name = parts[1];
    let FieldType::MultiEntity(metadata) = &link.data_type else {
        return Err(fault("Not a multi-entity field"));
    };
    if metadata
        .allowed_types()?
        .is_some_and(|types| !types.contains(&target_name))
    {
        return Err(fault(format!(
            "Entity type {target_name:?} is not allowed in dotted path"
        )));
    }
    let target = schema
        .entities
        .get(target_name)
        .ok_or_else(|| fault(format!("Unknown dotted entity type {target_name:?}")))?;
    let rest = parts[2..].join(".");
    let (leaf_entity, leaf_name, column) = dotted_scalar(schema, target, &rest, "m")?;
    let (join, source_type, source_id, target_type, target_id) =
        multi_route(schema, owner, field_name, link)?;
    let (positive, negate) = match relation {
        ParsedRelation::Known(Relation::IsNot) if values == [Value::Null] => {
            (ParsedRelation::Known(Relation::IsNot), false)
        }
        ParsedRelation::Known(Relation::Is) if values == [Value::Null] => {
            (ParsedRelation::Known(Relation::IsNot), true)
        }
        ParsedRelation::Known(Relation::IsNot) => (ParsedRelation::Known(Relation::Is), true),
        ParsedRelation::Known(Relation::NotContains) => {
            (ParsedRelation::Known(Relation::Contains), true)
        }
        ParsedRelation::Known(Relation::NotIn) => (ParsedRelation::Known(Relation::In), true),
        ParsedRelation::Known(Relation::NotInLast) => {
            (ParsedRelation::Known(Relation::InLast), true)
        }
        ParsedRelation::Known(Relation::NotInNext) => {
            (ParsedRelation::Known(Relation::InNext), true)
        }
        ParsedRelation::Known(
            positive @ (Relation::Is
            | Relation::Contains
            | Relation::StartsWith
            | Relation::EndsWith
            | Relation::GreaterThan
            | Relation::LessThan
            | Relation::Between
            | Relation::In
            | Relation::InLast
            | Relation::InNext
            | Relation::InCalendarDay
            | Relation::InCalendarWeek
            | Relation::InCalendarMonth
            | Relation::InCalendarYear),
        ) => (ParsedRelation::Known(positive), false),
        ParsedRelation::Known(
            Relation::NotBetween
            | Relation::TypeIs
            | Relation::TypeIsNot
            | Relation::NameIs
            | Relation::NameContains
            | Relation::NameNotContains,
        )
        | ParsedRelation::Unknown(_) => {
            return Err(fault(format!(
                "Dotted multi-entity filter {:?} is not implemented",
                relation.as_str()
            )));
        }
    };
    parameters.extend([
        SqlValue::Text(target_name.to_owned()),
        SqlValue::Text(owner.to_owned()),
    ]);
    let predicate = scalar_filter(
        owner,
        leaf_entity,
        leaf_name,
        positive,
        values,
        parameters,
        Some(&column),
    )?;
    Ok(format!(
        "{}EXISTS (SELECT 1 FROM {} c JOIN {} m ON c.{} IS ? AND m.id = c.{} WHERE c.{} IS ? AND c.{} = t.id AND ({predicate}))",
        if negate { "NOT " } else { "" },
        schema::quote(join),
        schema::quote(target_name),
        schema::quote(target_type),
        schema::quote(target_id),
        schema::quote(source_type),
        schema::quote(source_id)
    ))
}

/// Apply supported scalar filters to a resolved dotted field expression.
fn scalar_filter(
    entity_name: &str,
    entity: &Entity,
    name: &str,
    relation: ParsedRelation<'_>,
    values: &[Value],
    parameters: &mut Vec<SqlValue>,
    column: Option<&str>,
) -> schema::Result<String> {
    if name == "id" {
        return number_filter(
            entity_name,
            entity,
            name,
            "number",
            NumericKind::Integer,
            relation,
            values,
            parameters,
            column,
        );
    }
    let target_field = field(entity, name)?;
    match &target_field.data_type {
        FieldType::Number(_) | FieldType::Duration(_) | FieldType::Percent(_) => number_filter(
            entity_name,
            entity,
            name,
            target_field.data_type.as_str(),
            NumericKind::Integer,
            relation,
            values,
            parameters,
            column,
        ),
        FieldType::Float(_) | FieldType::Currency(_) => number_filter(
            entity_name,
            entity,
            name,
            target_field.data_type.as_str(),
            NumericKind::Real,
            relation,
            values,
            parameters,
            column,
        ),
        FieldType::Timecode(_) => number_filter(
            entity_name,
            entity,
            name,
            target_field.data_type.as_str(),
            NumericKind::Timecode,
            relation,
            values,
            parameters,
            column,
        ),
        FieldType::Text(_) => text_filter(
            entity_name,
            entity,
            name,
            target_field.data_type.as_str(),
            false,
            relation,
            values,
            parameters,
            column,
        ),
        FieldType::List(_) | FieldType::StatusList(_) => text_filter(
            entity_name,
            entity,
            name,
            target_field.data_type.as_str(),
            true,
            relation,
            values,
            parameters,
            column,
        ),
        FieldType::Date(_) => {
            date_filter(entity, name, false, relation, values, parameters, column)
        }
        FieldType::DateTime(_) => {
            date_filter(entity, name, true, relation, values, parameters, column)
        }
        FieldType::Checkbox(_) => {
            let column = column.ok_or_else(|| fault("Missing dotted column"))?;
            checkbox_filter(entity, name, relation, values, parameters, Some(column))
        }
        FieldType::Image(_)
        | FieldType::Url(_)
        | FieldType::Serializable(_)
        | FieldType::EntityType(_)
        | FieldType::Color(_)
        | FieldType::Uuid(_)
        | FieldType::Password(_)
        | FieldType::Jsonb(_)
        | FieldType::Entity(_)
        | FieldType::MultiEntity(_)
        | FieldType::Addressing(_)
        | FieldType::TagList(_)
        | FieldType::Footage(_)
        | FieldType::SystemTaskType(_)
        | FieldType::Calculated(_)
        | FieldType::Summary(_)
        | FieldType::PivotColumn(_)
        | FieldType::Unknown(_) => Err(fault("Dotted field type is not implemented")),
    }
}

/// Resolve the inferred connection and the two physical endpoint pairs.
fn multi_route<'a>(
    schema: &'a Schema,
    owner: &str,
    name: &str,
    link: &'a Field,
) -> schema::Result<(&'a str, &'a str, &'a str, &'a str, &'a str)> {
    let FieldType::MultiEntity(metadata) = &link.data_type else {
        return Err(fault("Not a multi-entity field"));
    };
    if metadata
        .javascript_inverse_associations()?
        .is_some_and(|peers| peers.contains(&format!("{owner}.{name}").as_str()))
    {
        return Err(fault(
            "Symmetric multi-entity relationships are not implemented",
        ));
    }
    let join = metadata
        .inferred_connection()?
        .ok_or_else(|| fault(format!("No connection routing for {owner}.{name}")))?;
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
    Ok((join, source_type, source_id, target_type, target_id))
}

/// Filter a connection-backed multi-entity field with any-match semantics.
fn multi_filter(
    schema: &Schema,
    owner: &str,
    name: &str,
    link: &Field,
    relation: ParsedRelation<'_>,
    values: &[Value],
    parameters: &mut Vec<SqlValue>,
) -> schema::Result<String> {
    let (join, source_type, source_id, target_type, target_id) =
        multi_route(schema, owner, name, link)?;
    let Some(entity_relation) = EntityRelation::from_parsed(relation) else {
        return Err(unsupported_relation(
            owner,
            name,
            "multi_entity",
            EntityRelation::MULTI_VALID,
            relation,
            values,
        ));
    };
    if matches!(entity_relation, EntityRelation::Is | EntityRelation::IsNot) && values.len() != 1 {
        return Err(unsupported_relation(
            owner,
            name,
            "multi_entity",
            EntityRelation::MULTI_VALID,
            relation,
            values,
        ));
    }
    let kind = format!("c.{}", schema::quote(target_type));
    let id = format!("c.{}", schema::quote(target_id));
    let base = format!(
        "SELECT 1 FROM {} c WHERE c.{} IS ? AND c.{} = t.id",
        schema::quote(join),
        schema::quote(source_type),
        schema::quote(source_id)
    );
    parameters.push(SqlValue::Text(owner.to_owned()));
    if matches!(entity_relation, EntityRelation::Is | EntityRelation::IsNot)
        && values == [Value::Null]
    {
        return Ok(format!(
            "{}EXISTS ({base})",
            if entity_relation == EntityRelation::Is {
                "NOT "
            } else {
                ""
            }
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
            let [Value::String(value)] = values else {
                return Err(fault("Multi-entity type filter requires one type"));
            };
            parameters.push(SqlValue::Text(value.clone()));
            format!("{kind} IS ?")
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
            for target in types {
                let display = schema::quote(display_column(schema, target)?);
                let comparison = if entity_relation == EntityRelation::NameIs {
                    format!("COALESCE(j.{display}, '') = ? COLLATE NOCASE")
                } else {
                    format!("instr(lower(COALESCE(j.{display}, '')), lower(?)) > 0")
                };
                choices.push(format!(
                    "({kind} IS ? AND EXISTS (SELECT 1 FROM {} j WHERE j.id = {id} AND {comparison}))",
                    schema::quote(target)
                ));
                parameters.extend([
                    SqlValue::Text(target.to_owned()),
                    SqlValue::Text(value.clone()),
                ]);
            }
            if choices.is_empty() {
                "0".into()
            } else {
                format!("({})", choices.join(" OR "))
            }
        }
        EntityRelation::Is | EntityRelation::IsNot | EntityRelation::In | EntityRelation::NotIn => {
            if values.is_empty() {
                parameters.pop();
                return Ok(if entity_relation == EntityRelation::In {
                    "0"
                } else {
                    "1"
                }
                .into());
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
                choices.push(format!("({kind} IS ? AND {id} IS ?)"));
                parameters.extend([
                    SqlValue::Text(target.to_owned()),
                    SqlValue::Integer(target_id),
                ]);
            }
            format!("({})", choices.join(" OR "))
        }
    };
    let matched = format!("EXISTS ({base} AND {predicate})");
    if name == "tags"
        && join == "Tagging"
        && matches!(entity_relation, EntityRelation::In | EntityRelation::NotIn)
    {
        if !schema.entities.contains_key("Tag") {
            return Err(fault("Tag entity is missing"));
        }
        let mut ids = Vec::new();
        for value in values {
            if value.get("type").and_then(Value::as_str) != Some("Tag") {
                return Err(fault("Tag membership requires Tag references"));
            }
            ids.push(
                value
                    .get("id")
                    .and_then(Value::as_i64)
                    .ok_or_else(|| fault("Tag reference requires an ID"))?,
            );
        }
        let placeholders = vec!["?"; ids.len()].join(", ");
        parameters.extend(ids.into_iter().map(SqlValue::Integer));
        parameters.push(SqlValue::Text(owner.to_owned()));
        return Ok(format!(
            "{}({matched} OR (NOT EXISTS (SELECT 1 FROM {} tags WHERE tags.id IN ({placeholders})) AND NOT EXISTS ({base})))",
            if negate { "NOT " } else { "" },
            schema::quote("Tag")
        ));
    }
    Ok(format!("{}({matched})", if negate { "NOT " } else { "" }))
}

/// Format JSON values like the source's Ruby-style relation fault messages.
fn ruby_value(value: &Value) -> String {
    match value {
        Value::Null => "nil".into(),
        Value::Array(values) => format!(
            "[{}]",
            values.iter().map(ruby_value).collect::<Vec<_>>().join(", ")
        ),
        Value::Object(object) => {
            let mut keys = Vec::new();
            for name in ["type", "id"] {
                if object.contains_key(name) {
                    keys.push(name);
                }
            }
            keys.extend(
                object
                    .keys()
                    .map(String::as_str)
                    .filter(|key| !matches!(*key, "type" | "id")),
            );
            format!(
                "{{{}}}",
                keys.into_iter()
                    .map(|key| format!("{key:?} => {}", ruby_value(&object[key])))
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        }
        _ => value.to_string(),
    }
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
) -> Box<dyn std::error::Error + Send + Sync> {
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
    fault(format!(
        "API read() {entity}.{name}'s '{data_type}' data type doesn't support '{relation_str}' 'relation':\n{}\nValid relations:\n{relations}",
        ruby_condition(name, relation_str, values)
    ))
}

/// Describe an invalid filter value using the source's Ruby type names.
fn invalid_value(
    entity: &str,
    name: &str,
    expected: &str,
    value: &Value,
) -> Box<dyn std::error::Error + Send + Sync> {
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
        "API read() {entity}.{name} expected [{expected}, NilClass] data type(s) but got {kind}:\n{}",
        ruby_value(value)
    ))
}

/// Return the physical type and ID columns of a single-entity reference.
fn entity_columns(field: &Field) -> schema::Result<(&str, &str)> {
    field
        .storage
        .entity_columns()
        .ok_or_else(|| fault("Entity field has incomplete storage columns"))
}

/// Return a target entity's cached display-name column or report missing metadata.
fn display_column<'a>(schema: &'a Schema, kind: &str) -> schema::Result<&'a str> {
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
    link: &Field,
    relation: ParsedRelation<'_>,
    values: &[Value],
    parameters: &mut Vec<SqlValue>,
) -> schema::Result<String> {
    let (kind, id) = entity_columns(link)?;
    let kind = format!("t.{}", schema::quote(kind));
    let id = format!("t.{}", schema::quote(id));
    let Some(entity_relation) = EntityRelation::from_parsed(relation) else {
        return Err(fault(format!(
            "Entity filter {:?} is not implemented",
            relation.as_str()
        )));
    };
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
            for target in types {
                let display = schema::quote(display_column(schema, target)?);
                let comparison = if entity_relation == EntityRelation::NameIs {
                    format!("COALESCE(j.{display}, '') = ? COLLATE NOCASE")
                } else {
                    format!("instr(lower(COALESCE(j.{display}, '')), lower(?)) > 0")
                };
                choices.push(format!(
                    "({kind} IS ? AND EXISTS (SELECT 1 FROM {} j WHERE j.id = {id} AND {comparison}))",
                    schema::quote(target)
                ));
                parameters.extend([
                    SqlValue::Text(target.to_owned()),
                    SqlValue::Text(value.clone()),
                ]);
            }
            let matched = if choices.is_empty() {
                "0".into()
            } else {
                choices.join(" OR ")
            };
            Ok(format!(
                "{}({matched})",
                if entity_relation == EntityRelation::NameNotContains {
                    "NOT "
                } else {
                    ""
                }
            ))
        }
        EntityRelation::TypeIs | EntityRelation::TypeIsNot => {
            let [Value::String(value)] = values else {
                return Err(fault("Entity type filter requires one type"));
            };
            parameters.push(SqlValue::Text(value.clone()));
            Ok(format!(
                "{}({kind} IS ?)",
                if entity_relation == EntityRelation::TypeIsNot {
                    "NOT "
                } else {
                    ""
                }
            ))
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
                return Ok(if entity_relation == EntityRelation::In {
                    "0"
                } else {
                    "1"
                }
                .into());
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
                parameters.extend([target, target_id]);
                choices.push(format!("({kind} IS ? AND {id} IS ?)"));
            }
            Ok(format!(
                "{}({})",
                if matches!(
                    entity_relation,
                    EntityRelation::IsNot | EntityRelation::NotIn
                ) {
                    "NOT "
                } else {
                    ""
                },
                choices.join(" OR ")
            ))
        }
    }
}

/// Validate a calendar date before comparing its sortable ISO representation.
fn valid_date(value: &str) -> bool {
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
fn valid_datetime(value: &str) -> bool {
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
fn date_filter(
    entity: &Entity,
    name: &str,
    is_datetime: bool,
    relation: ParsedRelation<'_>,
    values: &[Value],
    parameters: &mut Vec<SqlValue>,
    column: Option<&str>,
) -> schema::Result<String> {
    let column = match column {
        Some(column) => column.to_owned(),
        None => schema::quote(scalar_column(entity, name)?),
    };
    let Some(date_relation) = DateRelation::from_parsed(relation) else {
        return Err(fault(format!(
            "Date filter {:?} is not implemented",
            relation.as_str()
        )));
    };
    if let DateRelation::Relative(relative) = date_relation {
        return relative_date_filter(&column, relative, values, parameters, "'now'", is_datetime);
    }
    let expression = match date_relation {
        DateRelation::Is | DateRelation::IsNot => {
            if values.len() != 1 {
                return Err(fault(format!(
                    "Date filter {:?} is not implemented",
                    relation.as_str()
                )));
            }
            format!(
                "{}({column} IS ?)",
                if date_relation == DateRelation::IsNot {
                    "NOT "
                } else {
                    ""
                }
            )
        }
        DateRelation::GreaterThan | DateRelation::LessThan => {
            if values.len() != 1 {
                return Err(fault(format!(
                    "Date filter {:?} is not implemented",
                    relation.as_str()
                )));
            }
            format!(
                "{column} {} ?",
                if date_relation == DateRelation::GreaterThan {
                    ">"
                } else {
                    "<"
                }
            )
        }
        DateRelation::Between => {
            if values.len() != 2 {
                return Err(fault(format!(
                    "Date filter {:?} is not implemented",
                    relation.as_str()
                )));
            }
            format!("{column} BETWEEN ? AND ?")
        }
        DateRelation::In | DateRelation::NotIn => {
            if values.is_empty() {
                return Ok(if date_relation == DateRelation::In {
                    "0"
                } else {
                    "1"
                }
                .into());
            }
            let parts = vec![format!("{column} IS ?"); values.len()].join(" OR ");
            format!(
                "{}({parts})",
                if date_relation == DateRelation::NotIn {
                    "NOT "
                } else {
                    ""
                }
            )
        }
        DateRelation::Relative(_) => unreachable!("handled above"),
    };
    for value in values {
        parameters.push(match value {
            Value::Null => SqlValue::Null,
            Value::String(value)
                if (!is_datetime && valid_date(value))
                    || (is_datetime && valid_datetime(value)) =>
            {
                SqlValue::Text(value.clone())
            }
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
    Ok(expression)
}

/// Match UTC date or datetime ranges, including nulls in negative filters.
fn relative_date_filter(
    column: &str,
    relation: RelativeDateRelation,
    values: &[Value],
    parameters: &mut Vec<SqlValue>,
    clock: &str,
    is_datetime: bool,
) -> schema::Result<String> {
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
            parameters.push(SqlValue::Text(modifier));
            let function = if is_datetime { "julianday" } else { "date" };
            let column = if is_datetime {
                format!("julianday({column})")
            } else {
                column.to_owned()
            };
            let boundary = format!("{function}({clock}, ?, 'floor')");
            let today = format!("{function}({clock})");
            let range = if past {
                format!("({column} >= {boundary} AND {column} <= {today})")
            } else {
                format!("({column} <= {boundary} AND {column} >= {today})")
            };
            Ok(if negative {
                format!("NOT COALESCE({range}, 0)")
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
            let column = if is_datetime {
                format!("date({column})")
            } else {
                column.to_owned()
            };
            match period {
                CalendarPeriod::Day => {
                    parameters.push(SqlValue::Text(format!("{:+} days", offset.signum())));
                    Ok(format!("{column} = date({clock}, ?)"))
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
                    parameters.extend([SqlValue::Text(first), SqlValue::Text(next)]);
                    Ok(format!(
                        "({column} >= date({clock}, {start}, ?) AND {column} < date({clock}, {start}, ?))"
                    ))
                }
            }
        }
    }
}

/// Match text case-insensitively while treating null and empty text alike.
#[allow(
    clippy::too_many_arguments,
    reason = "The filter needs entity/type metadata for source-compatible faults and SQL parameters"
)]
fn text_filter(
    entity_name: &str,
    entity: &Entity,
    name: &str,
    data_type: &str,
    list_only: bool,
    relation: ParsedRelation<'_>,
    values: &[Value],
    parameters: &mut Vec<SqlValue>,
    column: Option<&str>,
) -> schema::Result<String> {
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
    let column = match column {
        Some(column) => column.to_owned(),
        None => schema::quote(scalar_column(entity, name)?),
    };
    let column = format!("COALESCE({}, '')", column);
    let mut operands = Vec::new();
    for value in values {
        operands.push(match value {
            Value::Null => String::new(),
            Value::String(value) => value.clone(),
            _ => return Err(invalid_value(entity_name, name, "String", value)),
        });
    }
    let expression = match text_relation {
        TextRelation::Is | TextRelation::IsNot => {
            if values.len() != 1 {
                return Err(fault(format!(
                    "Text filter {:?} is not implemented",
                    relation.as_str()
                )));
            }
            parameters.push(SqlValue::Text(operands[0].clone()));
            format!(
                "{}({column} = ? COLLATE NOCASE)",
                if text_relation == TextRelation::IsNot {
                    "NOT "
                } else {
                    ""
                }
            )
        }
        TextRelation::In | TextRelation::NotIn => {
            if values.is_empty() {
                return Ok(if text_relation == TextRelation::In {
                    "0"
                } else {
                    "1"
                }
                .into());
            }
            parameters.extend(operands.into_iter().map(SqlValue::Text));
            let parts = vec![format!("{column} = ? COLLATE NOCASE"); values.len()].join(" OR ");
            format!(
                "{}({parts})",
                if text_relation == TextRelation::NotIn {
                    "NOT "
                } else {
                    ""
                }
            )
        }
        TextRelation::Contains | TextRelation::NotContains | TextRelation::StartsWith => {
            if values.len() != 1 {
                return Err(fault(format!(
                    "Text filter {:?} is not implemented",
                    relation.as_str()
                )));
            }
            parameters.push(SqlValue::Text(operands[0].clone()));
            let comparison = if text_relation == TextRelation::StartsWith {
                "= 1"
            } else {
                "> 0"
            };
            format!(
                "{}(instr(lower({column}), lower(?)) {comparison})",
                if text_relation == TextRelation::NotContains {
                    "NOT "
                } else {
                    ""
                }
            )
        }
        TextRelation::EndsWith => {
            if values.len() != 1 {
                return Err(fault(format!(
                    "Text filter {:?} is not implemented",
                    relation.as_str()
                )));
            }
            if operands[0].is_empty() {
                return Ok("1".into());
            }
            parameters.extend([
                SqlValue::Text(operands[0].clone()),
                SqlValue::Text(operands[0].clone()),
            ]);
            format!("substr(lower({column}), -length(?)) = lower(?)")
        }
    };
    Ok(expression)
}

/// Match numeric filters with inclusive ranges and null-aware negative membership.
#[allow(
    clippy::too_many_arguments,
    reason = "The filter needs numeric kind, metadata for faults, and SQL parameters"
)]
fn number_filter(
    entity_name: &str,
    entity: &Entity,
    name: &str,
    data_type: &str,
    kind: NumericKind,
    relation: ParsedRelation<'_>,
    values: &[Value],
    parameters: &mut Vec<SqlValue>,
    column: Option<&str>,
) -> schema::Result<String> {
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
        Some(column) => column.to_owned(),
        None => schema::quote(scalar_column(entity, name)?),
    };
    let column = match kind {
        NumericKind::Timecode => format!("CAST({raw_column} AS INTEGER)"),
        NumericKind::Integer | NumericKind::Real => raw_column,
    };
    let expression = match numeric_relation {
        NumericRelation::Is | NumericRelation::IsNot => {
            if values.len() != 1 {
                return Err(fault(format!(
                    "Number filter {:?} is not implemented",
                    relation.as_str()
                )));
            }
            format!(
                "{}({column} IS ?)",
                if numeric_relation == NumericRelation::IsNot {
                    "NOT "
                } else {
                    ""
                }
            )
        }
        NumericRelation::GreaterThan | NumericRelation::LessThan => {
            if values.len() != 1 {
                return Err(fault(format!(
                    "Number filter {:?} is not implemented",
                    relation.as_str()
                )));
            }
            format!(
                "{column} {} ?",
                if numeric_relation == NumericRelation::GreaterThan {
                    ">"
                } else {
                    "<"
                }
            )
        }
        NumericRelation::Between => {
            if values.len() != 2 {
                return Err(fault(format!(
                    "Number filter {:?} is not implemented",
                    relation.as_str()
                )));
            }
            format!("{column} BETWEEN ? AND ?")
        }
        NumericRelation::In | NumericRelation::NotIn => {
            if values.is_empty() {
                return Ok(if numeric_relation == NumericRelation::In {
                    "0"
                } else {
                    "1"
                }
                .into());
            }
            let parts = vec![format!("{column} IS ?"); values.len()].join(" OR ");
            format!(
                "{}({parts})",
                if numeric_relation == NumericRelation::NotIn {
                    "NOT "
                } else {
                    ""
                }
            )
        }
    };
    for value in values {
        parameters.push(match (kind, value) {
            (_, Value::Null) => SqlValue::Null,
            (NumericKind::Real, Value::Number(value)) if value.is_f64() => SqlValue::Real(
                value
                    .as_f64()
                    .filter(|value| value.is_finite())
                    .ok_or_else(|| fault("Float filter requires finite numbers"))?,
            ),
            (NumericKind::Integer | NumericKind::Timecode, Value::Number(value)) => {
                SqlValue::Integer(value.as_i64().ok_or_else(|| {
                    invalid_value(entity_name, name, "Integer", &Value::Number(value.clone()))
                })?)
            }
            (NumericKind::Real, _) => {
                return Err(invalid_value(entity_name, name, "Float", value));
            }
            (NumericKind::Integer | NumericKind::Timecode, _) => {
                return Err(invalid_value(entity_name, name, "Integer", value));
            }
        });
    }
    Ok(expression)
}

/// Reject non-integer stored timecodes instead of silently casting them to zero.
fn validate_timecodes(
    database: &Connection,
    entity: &Entity,
    table: &str,
    request: &ReadRequest<'_>,
) -> schema::Result<()> {
    let mut names = BTreeSet::new();
    names.extend(request.return_fields.iter().copied());
    names.extend(request.sorts.iter().map(|sort| sort.field_name));
    request.filters.collect_paths(&mut names);
    for name in names {
        if name == "id" || name.contains('.') {
            continue;
        }
        let field = field(entity, name)?;
        if !matches!(field.data_type, FieldType::Timecode(_)) {
            continue;
        }
        let column = schema::quote(scalar_column(entity, name)?);
        let invalid: bool = database.query_row(
            &format!("SELECT EXISTS(SELECT 1 FROM {table} WHERE {column} IS NOT NULL AND CAST(CAST({column} AS INTEGER) AS TEXT) != {column})"),
            [],
            |row| row.get(0),
        )?;
        if invalid {
            return Err(fault(format!(
                "Non-integer timecode values in {name:?} are not implemented"
            )));
        }
    }
    Ok(())
}

/// A requested scalar column or the two columns of an entity link.
enum Projection<'a> {
    Scalar(&'a str, &'a str),
    Dotted(&'a str, String, &'a Entity, &'a str),
    Entity(&'a str, &'a str, &'a str),
    Multi(&'a str, &'a Field),
}

/// Read connection endpoints and their display names for one multi-entity value.
fn multi_values(
    schema: &Schema,
    database: &Connection,
    owner: &str,
    owner_id: i64,
    name: &str,
    link: &Field,
) -> schema::Result<Value> {
    let (join, source_type, source_id, target_type, target_id) =
        multi_route(schema, owner, name, link)?;
    let mut statement = database.prepare(&format!(
        "SELECT {}, {} FROM {} WHERE {} = ?1 AND {} = ?2 ORDER BY {}, {}",
        schema::quote(target_type),
        schema::quote(target_id),
        schema::quote(join),
        schema::quote(source_type),
        schema::quote(source_id),
        schema::quote(target_type),
        schema::quote(target_id)
    ))?;
    let links = statement
        .query_map((owner, owner_id), |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    let mut values = Vec::new();
    for (kind, id) in links {
        let column = schema::quote(display_column(schema, &kind)?);
        let display: Option<String> = database.query_row(
            &format!(
                "SELECT {column} FROM {} WHERE id = ?1",
                schema::quote(&kind)
            ),
            [id],
            |row| row.get(0),
        )?;
        values.push(json!({"type": kind, "id": id, "name": display}));
    }
    Ok(Value::Array(values))
}

/// Decode a SQLite scalar value according to its schema `FieldType`.
fn decode_scalar_value(
    field_name: &str,
    data_type: Option<&FieldType>,
    value: SqlValue,
) -> schema::Result<Value> {
    if matches!(value, SqlValue::Null) {
        return Ok(Value::Null);
    }
    match (data_type, value) {
        (None, SqlValue::Integer(value)) => Ok(json!(value)),
        (Some(FieldType::Number(_) | FieldType::Duration(_)), SqlValue::Integer(value)) => {
            Ok(json!(value))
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
        (Some(FieldType::Timecode(_)), SqlValue::Text(value)) => Ok(json!(value.parse::<i64>()?)),
        (
            Some(
                FieldType::Text(_)
                | FieldType::List(_)
                | FieldType::StatusList(_)
                | FieldType::Date(_)
                | FieldType::DateTime(_),
            ),
            SqlValue::Text(value),
        ) => Ok(json!(value)),
        _ => Err(fault(format!("Invalid stored value for {field_name:?}"))),
    }
}

/// Read a page of records, returning paging information expected by shotgun_api3.
pub(super) fn read(schema: &Schema, path: &Path, params: Option<&Value>) -> schema::Result<Value> {
    let request = ReadRequest::parse(params)?;
    let name = request.entity_type;
    let entity = schema
        .entities
        .get(name)
        .filter(|entity| entity.official_schema.is_some())
        .ok_or_else(|| fault(format!("Unknown entity type {name:?}")))?;
    let fields = request
        .return_fields
        .iter()
        .map(|&field_name| {
            if field_name.contains('.') {
                let (target, leaf, expression) = dotted_scalar(schema, entity, field_name, "t")?;
                if leaf != "id" && matches!(field(target, leaf)?.data_type, FieldType::Timecode(_))
                {
                    return Err(fault("Dotted timecode values are not implemented"));
                }
                Ok(Projection::Dotted(field_name, expression, target, leaf))
            } else if field_name == "id" {
                Ok(Projection::Scalar(field_name, "id"))
            } else {
                let target_field = field(entity, field_name)?;
                match &target_field.data_type {
                    FieldType::Entity(_) => {
                        let (kind, id) = entity_columns(target_field)?;
                        Ok(Projection::Entity(field_name, kind, id))
                    }
                    FieldType::MultiEntity(_) => {
                        multi_route(schema, name, field_name, target_field)?;
                        Ok(Projection::Multi(field_name, target_field))
                    }
                    _ => Ok(Projection::Scalar(
                        field_name,
                        scalar_column(entity, field_name)?,
                    )),
                }
            }
        })
        .collect::<schema::Result<Vec<_>>>()?;
    let mut parameters = Vec::new();
    let expression = filter(schema, name, entity, &request.filters, &mut parameters)?;
    let database = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let table = schema::quote(name);
    validate_timecodes(&database, entity, &table, &request)?;
    let has_retired_table: bool = database.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='_fake_sg_retired_entities')",
        [],
        |row| row.get(0),
    )?;
    let retired = request.return_only == ReturnOnly::Retired;
    let retirement = if has_retired_table {
        parameters.push(SqlValue::Text(name.to_owned()));
        format!(
            "{}EXISTS (SELECT 1 FROM _fake_sg_retired_entities r WHERE r.entity_type = ? AND r.entity_id = t.id)",
            if retired { "" } else { "NOT " }
        )
    } else if retired {
        "0".into()
    } else {
        "1".into()
    };
    let archived = if !request.include_archived_projects {
        let project = schema
            .entities
            .get("Project")
            .ok_or_else(|| fault("Project schema is missing"))?;
        let archived_column = schema::quote(scalar_column(project, "archived")?);
        if name == "Project" {
            format!("t.{archived_column} IS NOT 1")
        } else if let Some(link) = entity.fields.get("project") {
            if !matches!(link.data_type, FieldType::Entity(_)) {
                return Err(fault("Project field is not an entity reference"));
            }
            let (kind, id) = entity_columns(link)?;
            format!(
                "(t.{} IS NULL OR (t.{} IS 'Project' AND EXISTS (SELECT 1 FROM {} p WHERE p.id = t.{} AND p.{archived_column} IS NOT 1)))",
                schema::quote(kind),
                schema::quote(kind),
                schema::quote("Project"),
                schema::quote(id)
            )
        } else {
            "1".into()
        }
    } else {
        "1".into()
    };
    let predicate = format!("({expression}) AND ({retirement}) AND ({archived})");
    let count: i64 = database.query_row(
        &format!("SELECT count(*) FROM {table} t WHERE {predicate}"),
        params_from_iter(&parameters),
        |row| row.get(0),
    )?;
    let mut order = Vec::new();
    for sort in &request.sorts {
        let column = schema::quote(scalar_column(entity, sort.field_name)?);
        let column = if sort.field_name != "id"
            && matches!(
                field(entity, sort.field_name)?.data_type,
                FieldType::Timecode(_)
            ) {
            format!("CAST({column} AS INTEGER)")
        } else {
            column
        };
        order.push(format!("{column} {}", sort.direction.as_sql()));
    }
    if order.is_empty() {
        order.push("id ASC".into());
    }
    let size = request.paging.entities_per_page;
    let page = request.paging.current_page;
    let offset = request.paging.offset;
    let columns = fields
        .iter()
        .flat_map(|projection| match projection {
            Projection::Scalar(_, column) => vec![format!("t.{}", schema::quote(column))],
            Projection::Dotted(_, expression, _, _) => vec![expression.clone()],
            Projection::Entity(_, kind, id) => vec![
                format!("t.{}", schema::quote(kind)),
                format!("t.{}", schema::quote(id)),
            ],
            Projection::Multi(_, _) => Vec::new(),
        })
        .collect::<Vec<_>>();
    let select = if columns.is_empty() {
        "t.id".into()
    } else {
        format!("t.id, {}", columns.join(", "))
    };
    let sql = format!(
        "SELECT {select} FROM {table} t WHERE {predicate} ORDER BY {} LIMIT ? OFFSET ?",
        order.join(", ")
    );
    parameters.extend([SqlValue::Integer(size), SqlValue::Integer(offset)]);
    let mut statement = database.prepare(&sql)?;
    let mut rows = statement.query(params_from_iter(&parameters))?;
    let mut entities = Vec::new();
    while let Some(row) = rows.next()? {
        let record_id: i64 = row.get(0)?;
        let mut record = Map::from_iter([
            ("type".into(), Value::String(name.to_owned())),
            ("id".into(), json!(record_id)),
        ]);
        let mut index = 1;
        for projection in &fields {
            let (field_name, value_entity, value_name) = match projection {
                Projection::Scalar(name, _) => (*name, entity, *name),
                Projection::Dotted(name, _, target, leaf) => (*name, *target, *leaf),
                Projection::Entity(name, _, _) => {
                    let kind: Option<String> = row.get(index)?;
                    let id: Option<i64> = row.get(index + 1)?;
                    index += 2;
                    let value = match (kind, id) {
                        (None, None) => Value::Null,
                        (Some(kind), Some(id)) => {
                            let column = schema::quote(display_column(schema, &kind)?);
                            let display: Option<String> = database.query_row(
                                &format!(
                                    "SELECT {column} FROM {} WHERE id = ?1",
                                    schema::quote(&kind)
                                ),
                                [id],
                                |row| row.get(0),
                            )?;
                            json!({"type": kind, "id": id, "name": display})
                        }
                        _ => return Err(fault(format!("Invalid stored reference for {name:?}"))),
                    };
                    record.insert((*name).into(), value);
                    continue;
                }
                Projection::Multi(field_name, link) => {
                    record.insert(
                        (*field_name).into(),
                        multi_values(schema, &database, name, record_id, field_name, link)?,
                    );
                    continue;
                }
            };
            let value: SqlValue = row.get(index)?;
            index += 1;
            let data_type = if value_name == "id" {
                None
            } else {
                Some(&field(value_entity, value_name)?.data_type)
            };
            let value = decode_scalar_value(field_name, data_type, value)?;
            record.insert(field_name.into(), value);
        }
        entities.push(Value::Object(record));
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
        let mut parameters = Vec::new();
        let expression =
            relative_date_filter("value", relation, values, &mut parameters, clock, false).unwrap();
        let mut statement = database
            .prepare(&format!(
                "SELECT value FROM dates WHERE {expression} ORDER BY value"
            ))
            .unwrap();
        statement
            .query_map(params_from_iter(&parameters), |row| row.get(0))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap()
    }

    /// Relative windows include their endpoints and negative filters include nulls.
    #[test]
    fn relative_date_windows() {
        let clock = "'2024-03-31 12:00:00'";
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
        let clock = "'2024-03-31 12:00:00'";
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
        for clock in ["'2024-12-29 00:00:00'", "'2025-01-04 23:59:59'"] {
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
                    let mut parameters = Vec::new();
                    let expression = relative_date_filter(
                        column,
                        RelativeDateRelation::Calendar(CalendarPeriod::Week),
                        &[json!(offset)],
                        &mut parameters,
                        clock,
                        is_datetime,
                    )
                    .unwrap();
                    let mut statement = database
                        .prepare(&format!(
                            "SELECT date_value FROM weeks WHERE {expression} ORDER BY date_value"
                        ))
                        .unwrap();
                    let actual = statement
                        .query_map(params_from_iter(&parameters), |row| row.get::<_, String>(0))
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
        let mut parameters = Vec::new();
        let expression = relative_date_filter(
            "value",
            RelativeDateRelation::InLast,
            &[json!(1), json!("DAY")],
            &mut parameters,
            "'2024-03-31 12:00:00'",
            true,
        )
        .unwrap();
        let mut statement = database
            .prepare(&format!(
                "SELECT value FROM moments WHERE {expression} ORDER BY value"
            ))
            .unwrap();
        let results = statement
            .query_map(params_from_iter(&parameters), |row| row.get::<_, String>(0))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(results, ["2024-03-30T12:00:00Z", "2024-03-31T11:59:59Z"]);

        let mut parameters = Vec::new();
        let expression = relative_date_filter(
            "value",
            RelativeDateRelation::Calendar(CalendarPeriod::Day),
            &[json!(0)],
            &mut parameters,
            "'2024-03-31 12:00:00'",
            true,
        )
        .unwrap();
        let count: i64 = database
            .query_row(
                &format!("SELECT count(*) FROM moments WHERE {expression}"),
                params_from_iter(&parameters),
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
        assert!(read(&schema, &path, Some(&params)).is_err());
    }

    /// Reject non-boolean values for include_archived_projects instead of ignoring them.
    #[test]
    fn rejects_non_boolean_include_archived_projects() {
        let (_dir, path, schema) = sample_read_db();
        let params = json!({
            "type": "Child",
            "return_fields": ["id"],
            "filters": {"logical_operator": "and", "conditions": []},
            "return_only": "active",
            "include_archived_projects": "false",
            "paging": {"entities_per_page": 10, "current_page": 1}
        });
        assert!(read(&schema, &path, Some(&params)).is_err());
    }

    /// Compute paging_info without overflowing when entities_per_page is i64::MAX.
    #[test]
    fn paging_info_handles_max_page_size_without_overflow() {
        let (_dir, path, schema) = sample_read_db();
        let params = json!({
            "type": "Child",
            "return_fields": ["id"],
            "filters": {"logical_operator": "and", "conditions": []},
            "return_only": "active",
            "paging": {"entities_per_page": i64::MAX, "current_page": 1}
        });
        let result = read(&schema, &path, Some(&params)).unwrap();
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
        let tc_result = read(&schema, &path, Some(&tc_params)).unwrap();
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
        let err = read(&schema, &path, Some(&bad_cb_params))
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
        let result = read(&schema, &path, Some(&params)).unwrap();
        assert_eq!(result["entities"].as_array().unwrap().len(), 1);
    }
}
