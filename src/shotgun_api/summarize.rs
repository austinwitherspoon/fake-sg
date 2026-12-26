//! Shotgun `summarize` RPC implementation with grouping and aggregation parity.
//!
//! Evaluates summary functions (`record_count`, `count`, `sum`, `minimum`,
//! `maximum`, `average`, `earliest`, `latest`, `checked`, `unchecked`,
//! `status_list`, `status_percentage`, `status_percentage_as_float`,
//! `percentage`) and arbitrary-depth grouping (`exact`, `firstletter`, numeric
//! buckets, duration buckets, calendar date buckets, `clustered_date`, and
//! `entitytype`) over records matching Shotgun filters.

use std::collections::{BTreeMap, BTreeSet};

use chrono::{Datelike, Duration, NaiveDate, NaiveDateTime};
use rusqlite::{Connection, params_from_iter, types::Value as SqlValue};
use serde_json::{Map, Value, json};

use crate::{
    database::Database,
    preferences::SitePreferences,
    schema::{self, Entity, Field, FieldType, Schema},
};

use super::{
    computed, derived,
    fault::{Fault, FaultKind},
    identity::Claim,
    read::{
        ReadError, ReadResult, ReadStyle, SqlExpr, archived_project_predicate,
        compile_visible_filter_value,
        dotted::{DottedPath, PathError, leaf_through, scalar_through},
        entity_columns, fault, field, for_method, has_retired_table, multi_route, multi_values,
        register_read_functions, ruby_value, stored_display_name, translate_filters,
        valid_entity_types, validate_filters,
    },
};

/// Default workday length in hours when site preferences omit `hours_per_day`.
const DEFAULT_HOURS_PER_DAY: f64 = 8.0;

/// Supported summary calculation types.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SummaryType {
    RecordCount,
    Count,
    Sum,
    Minimum,
    Maximum,
    Average,
    Earliest,
    Latest,
    Checked,
    Unchecked,
    StatusList,
    StatusPercentage,
    StatusPercentageAsFloat,
    Percentage,
}

impl SummaryType {
    /// Parse a wire summary type name.
    fn parse(raw: &str) -> Option<Self> {
        match raw {
            "record_count" => Some(Self::RecordCount),
            "count" => Some(Self::Count),
            "sum" => Some(Self::Sum),
            "minimum" => Some(Self::Minimum),
            "maximum" => Some(Self::Maximum),
            "average" => Some(Self::Average),
            "earliest" => Some(Self::Earliest),
            "latest" => Some(Self::Latest),
            "checked" => Some(Self::Checked),
            "unchecked" => Some(Self::Unchecked),
            "status_list" => Some(Self::StatusList),
            "status_percentage" => Some(Self::StatusPercentage),
            "status_percentage_as_float" => Some(Self::StatusPercentageAsFloat),
            "percentage" => Some(Self::Percentage),
            _ => None,
        }
    }

    /// Return the wire name for this summary type.
    fn as_str(self) -> &'static str {
        match self {
            Self::RecordCount => "record_count",
            Self::Count => "count",
            Self::Sum => "sum",
            Self::Minimum => "minimum",
            Self::Maximum => "maximum",
            Self::Average => "average",
            Self::Earliest => "earliest",
            Self::Latest => "latest",
            Self::Checked => "checked",
            Self::Unchecked => "unchecked",
            Self::StatusList => "status_list",
            Self::StatusPercentage => "status_percentage",
            Self::StatusPercentageAsFloat => "status_percentage_as_float",
            Self::Percentage => "percentage",
        }
    }

    /// Whether this summary type requires a non-null `value` key in the request.
    fn requires_value(self) -> bool {
        matches!(
            self,
            Self::StatusPercentage | Self::StatusPercentageAsFloat | Self::Percentage
        )
    }
}

/// Supported grouping strategies.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum GroupingType {
    Exact,
    FirstLetter,
    Tens,
    Hundreds,
    Thousands,
    TensOfThousands,
    HundredsOfThousands,
    Millions,
    OneDay,
    FiveDays,
    Day,
    Week,
    Month,
    Quarter,
    Year,
    ClusteredDate,
    EntityType,
}

impl GroupingType {
    /// Parse a wire grouping type name.
    fn parse(raw: &str) -> Option<Self> {
        match raw {
            "exact" => Some(Self::Exact),
            "firstletter" => Some(Self::FirstLetter),
            "tens" => Some(Self::Tens),
            "hundreds" => Some(Self::Hundreds),
            "thousands" => Some(Self::Thousands),
            "tensofthousands" => Some(Self::TensOfThousands),
            "hundredsofthousands" => Some(Self::HundredsOfThousands),
            "millions" => Some(Self::Millions),
            "oneday" => Some(Self::OneDay),
            "fivedays" => Some(Self::FiveDays),
            "day" => Some(Self::Day),
            "week" => Some(Self::Week),
            "month" => Some(Self::Month),
            "quarter" => Some(Self::Quarter),
            "year" => Some(Self::Year),
            "clustered_date" => Some(Self::ClusteredDate),
            "entitytype" => Some(Self::EntityType),
            _ => None,
        }
    }

    /// Return the numeric bucket size for power-of-ten numeric groupings.
    fn numeric_bucket_step(self) -> Option<i64> {
        match self {
            Self::Tens => Some(10),
            Self::Hundreds => Some(100),
            Self::Thousands => Some(1_000),
            Self::TensOfThousands => Some(10_000),
            Self::HundredsOfThousands => Some(100_000),
            Self::Millions => Some(1_000_000),
            _ => None,
        }
    }
}

/// Sort direction for one grouping level.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Direction {
    Asc,
    Desc,
}

/// Logical data-type family of a resolved summary or grouping field.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FieldKind {
    Number,
    Float,
    Duration,
    Date,
    DateTime,
    Checkbox,
    StatusList,
    List,
    Text,
    Entity,
    MultiEntity,
    EntityType,
    Calculated,
    Unsupported,
}

impl FieldKind {
    /// Classify a schema `FieldType` (or `None` for `id`) into its summary/grouping family.
    fn from_field_type(ft: Option<&FieldType>) -> Self {
        match ft {
            None | Some(FieldType::Number(_) | FieldType::Timecode(_) | FieldType::Footage(_)) => {
                Self::Number
            }
            Some(FieldType::Float(_) | FieldType::Currency(_) | FieldType::Percent(_)) => {
                Self::Float
            }
            Some(FieldType::Duration(_)) => Self::Duration,
            Some(FieldType::Date(_)) => Self::Date,
            Some(FieldType::DateTime(_)) => Self::DateTime,
            Some(FieldType::Checkbox(_)) => Self::Checkbox,
            Some(FieldType::StatusList(_)) => Self::StatusList,
            Some(FieldType::List(_)) => Self::List,
            Some(FieldType::Text(_)) => Self::Text,
            Some(FieldType::Entity(_)) => Self::Entity,
            Some(FieldType::MultiEntity(_) | FieldType::Addressing(_) | FieldType::TagList(_)) => {
                Self::MultiEntity
            }
            Some(FieldType::EntityType(_)) => Self::EntityType,
            Some(FieldType::Calculated(_)) => Self::Calculated,
            Some(_) => Self::Unsupported,
        }
    }

    /// Return the Shotgun wire data-type name for fault messages.
    fn data_type_name(ft: Option<&FieldType>) -> &str {
        match ft {
            None => "number",
            Some(ft) => ft.as_str(),
        }
    }

    /// Return the valid summary type symbols (in Shotgun's exact order) for this field family.
    fn valid_summary_types(self) -> &'static [&'static str] {
        match self {
            Self::Number | Self::Float | Self::Duration => &[
                "record_count",
                "count",
                "sum",
                "maximum",
                "minimum",
                "average",
            ],
            Self::Calculated => &[
                "record_count",
                "count",
                "sum",
                "minimum",
                "maximum",
                "average",
            ],
            Self::Date | Self::DateTime => &["record_count", "count", "earliest", "latest"],
            Self::Checkbox => &["record_count", "checked", "unchecked"],
            Self::StatusList => &[
                "record_count",
                "status_list",
                "status_percentage",
                "status_percentage_as_float",
            ],
            Self::List => &["record_count", "count", "percentage"],
            Self::Text | Self::Entity | Self::MultiEntity => &["record_count", "count"],
            Self::EntityType => &["record_count"],
            Self::Unsupported => &[],
        }
    }

    /// Return the valid grouping type symbols (in Shotgun's exact order) for this field family.
    fn valid_grouping_types(self) -> &'static [&'static str] {
        match self {
            Self::Number | Self::Float => &[
                "exact",
                "tens",
                "hundreds",
                "thousands",
                "tensofthousands",
                "hundredsofthousands",
                "millions",
            ],
            Self::Duration => &["exact", "oneday", "fivedays"],
            Self::Date | Self::DateTime => &[
                "exact",
                "day",
                "week",
                "month",
                "quarter",
                "year",
                "clustered_date",
            ],
            Self::Checkbox | Self::StatusList => &["exact"],
            Self::Text | Self::List => &["exact", "firstletter"],
            Self::Entity | Self::MultiEntity => &["exact", "entitytype", "firstletter"],
            Self::EntityType | Self::Calculated | Self::Unsupported => &[],
        }
    }
}

/// Format a list of Ruby symbol names the way Ruby's `pp` prints them in Shotgun faults.
fn format_ruby_symbols(symbols: &[&str]) -> String {
    if symbols.is_empty() {
        return "[]".to_owned();
    }
    let single_line = format!(
        "[{}]",
        symbols
            .iter()
            .map(|s| format!(":{s}"))
            .collect::<Vec<_>>()
            .join(", ")
    );
    if single_line.len() <= 79 {
        return single_line;
    }
    let mut out = String::from("[");
    for (index, symbol) in symbols.iter().enumerate() {
        if index > 0 {
            out.push_str(",\n ");
        }
        out.push(':');
        out.push_str(symbol);
    }
    out.push(']');
    out
}

/// Resolved source for reading one field (plain or dotted) from each matched row.
enum FieldSource<'a> {
    Scalar {
        col_idx: usize,
    },
    Entity {
        type_idx: usize,
        id_idx: usize,
    },
    MultiEntity {
        owner: &'a str,
        leaf: &'a str,
        field: &'a Field,
        owner_id_idx: Option<usize>,
    },
    Calculated {
        target_name: &'a str,
        target: &'a Entity,
        leaf: &'a str,
        metadata: &'a crate::schema::CalculatedMetadata,
        target_id_idx: Option<usize>,
    },
}

/// Validated summary specification for one requested field.
struct SummarySpec<'a> {
    field_name: &'a str,
    summary_type: SummaryType,
    target_value: Option<String>,
    kind: FieldKind,
    source_idx: usize,
}

/// Validated grouping specification for one grouping level.
struct GroupingSpec<'a> {
    grouping_type: GroupingType,
    direction: Direction,
    kind: FieldKind,
    source_idx: usize,
    status_order: Option<Vec<String>>,
    _field_name: &'a str,
}

/// Single linked entity value with display name for grouping.
#[derive(Clone, Debug, PartialEq, Eq)]
struct EntityRef {
    entity_type: String,
    id: i64,
    name: String,
}

/// Extracted per-row value for one summary or grouping field.
#[derive(Clone, Debug)]
enum CellValue {
    Scalar(SqlValue),
    Entity(Option<EntityRef>),
    MultiEntity(Vec<EntityRef>),
}

/// Sortable key for grouping buckets, keeping NULLs last in both directions.
#[derive(Clone, Debug, PartialEq)]
enum SortKey {
    Text(String),
    Int(i64),
    Float(f64),
    StatusPos(usize, String),
    Entity(String, i64),
}

impl SortKey {
    /// Compare two non-null sort keys in ascending order.
    fn cmp_asc(&self, other: &Self) -> std::cmp::Ordering {
        match (self, other) {
            (Self::Text(a), Self::Text(b)) => a.cmp(b),
            (Self::Int(a), Self::Int(b)) => a.cmp(b),
            (Self::Float(a), Self::Float(b)) => {
                a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal)
            }
            (Self::StatusPos(ai, a), Self::StatusPos(bi, b)) => ai.cmp(bi).then_with(|| a.cmp(b)),
            (Self::Entity(an, aid), Self::Entity(bn, bid)) => an.cmp(bn).then_with(|| aid.cmp(bid)),
            _ => std::cmp::Ordering::Equal,
        }
    }
}

/// Execute a Shotgun `summarize` request against the SQLite database.
///
/// Only JSON-RPC requests may filter on the legacy `tag_list` field.
pub(super) fn summarize(
    schema: &Schema,
    database: &Database,
    params: Option<&Value>,
    claim: Option<&Claim>,
    style: ReadStyle,
) -> ReadResult<Value> {
    let mut database = database.open_read_only()?;
    let transaction = database.transaction()?;
    super::write::initialize_actor(schema, &transaction, claim)?;
    super::user_state::initialize(&transaction)?;
    let result = summarize_in_transaction(schema, &transaction, params, style)?;
    transaction.commit()?;
    Ok(result)
}

/// Execute a `summarize` request inside an existing read transaction.
fn summarize_in_transaction(
    schema: &Schema,
    transaction: &Connection,
    params: Option<&Value>,
    style: ReadStyle,
) -> ReadResult<Value> {
    register_read_functions(transaction)?;
    let prefs = SitePreferences::load(transaction)?;
    let translated = match style {
        ReadStyle::JsonRpc => translate_filters(schema, transaction, &prefs, params)?,
        ReadStyle::Rest => None,
    };
    let params = translated.as_ref().or(params);
    let params_val = params.unwrap_or(&Value::Null);
    let Some(params_obj) = params_val.as_object() else {
        return Err(fault("Invalid summarize parameters"));
    };

    let entity_type_opt = params_obj.get("type").and_then(Value::as_str);
    let Some((entity_name, entity)) = entity_type_opt.and_then(|name| {
        if !prefs.is_entity_enabled(name) {
            return None;
        }
        schema
            .entities
            .get(name)
            .filter(|e| e.official_schema.is_some())
            .map(|e| (name, e))
    }) else {
        let valid = valid_entity_types(schema, &prefs);
        return Err(fault(format!(
            "API summarize() invalid/missing string entity 'type':\n{}\nValid entity types:\n{}",
            ruby_value(params_val),
            ruby_value(&Value::Array(valid))
        )));
    };

    let has_retired = has_retired_table(transaction)?;
    let clock: String = transaction.query_row("SELECT datetime('now')", [], |row| row.get(0))?;
    let permissions = super::permissions::ReadPermissions::load(schema, transaction)?;
    if let Some(permissions) = &permissions
        && let Some(rule) = permissions.entity_rule(entity_name)?
    {
        return Err(permissions.summary_entity_fault(entity_name, rule)?);
    }
    let include_archived = params_obj
        .get("include_archived_projects")
        .and_then(Value::as_bool)
        .unwrap_or(true);

    let raw_filters = params_obj.get("filters").ok_or_else(|| {
        fault(format!(
            "API summarize() invalid/missing hash 'filters' (general condition):\n{}",
            ruby_value(params_val)
        ))
    })?;
    validate_filters(schema, entity_name, entity, raw_filters, style, "summarize")?;
    let filter_expr = compile_visible_filter_value(
        schema,
        entity_name,
        entity,
        raw_filters,
        &clock,
        has_retired,
        permissions.as_ref(),
    )
    .map_err(|error| for_method(error, "summarize"))?;

    // Parse and validate summaries and grouping, collecting SQL projections.
    let raw_summaries = match params_obj.get("summaries") {
        Some(Value::Array(summaries)) => summaries,
        None => {
            return Err(fault(format!(
                "API summarize() missing 'summaries' hash:\n{}",
                ruby_value(params_val)
            )));
        }
        Some(_) => return Err(fault("API summarize() invalid/missing 'summaries' array")),
    };
    let raw_grouping = match params_obj.get("grouping") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(items)) => items.clone(),
        Some(_) => return Err(fault("API summarize() 'grouping' must be an array")),
    };

    let mut select_columns: Vec<SqlExpr> = vec![SqlExpr::raw("t.id")];
    let mut sources: Vec<FieldSource<'_>> = Vec::new();
    let mut source_map: BTreeMap<String, usize> = BTreeMap::new();

    // Validate summaries.
    let mut seen_summary_fields = BTreeSet::new();
    let mut summary_specs: Vec<SummarySpec<'_>> = Vec::with_capacity(raw_summaries.len());
    for item in raw_summaries {
        let Some(field_name) = item.get("field").and_then(Value::as_str) else {
            return Err(fault(format!(
                "API summarize() invalid/missing string 'field':\n{}",
                ruby_value(item)
            )));
        };
        if let Some(permissions) = &permissions
            && !permissions.path_visible(entity_name, field_name)?
        {
            continue;
        }
        if !seen_summary_fields.insert(field_name) {
            return Err(fault(format!(
                "API summarize() duplicate summary request for field '{field_name}':\n{}",
                ruby_value(item)
            )));
        }
        let resolved = resolve_field_ref(schema, entity_name, entity, field_name, item, "Summary")?;
        let kind = FieldKind::from_field_type(resolved.leaf_type);
        let dt_name = FieldKind::data_type_name(resolved.leaf_type);

        let raw_type = item.get("type").and_then(Value::as_str).unwrap_or("");
        // The source offers no summaries of most fields it works out on read.
        let valid_types =
            if derived::unsummarizable(resolved.owner, resolved.leaf, resolved.leaf_type) {
                &[]
            } else {
                kind.valid_summary_types()
            };
        let Some(summary_type) =
            SummaryType::parse(raw_type).filter(|st| valid_types.contains(&st.as_str()))
        else {
            return Err(fault(format!(
                "API summarize() summary type '{raw_type}' not valid for field {}.{} with data type '{dt_name}'\nValid summary types:\n{}",
                resolved.owner,
                resolved.leaf,
                format_ruby_symbols(valid_types)
            )));
        };

        let target_value = if summary_type.requires_value() {
            match item.get("value") {
                Some(Value::String(s)) => Some(s.clone()),
                Some(Value::Null) | None => {
                    return Err(fault(format!(
                        "API summarize() invalid/missing key 'value'. Percentage-based summaries require a valid 'value' key in the 'summaries' hash:\n{}",
                        ruby_value(item)
                    )));
                }
                Some(other) => Some(other.to_string()),
            }
        } else {
            None
        };

        if matches!(kind, FieldKind::Entity | FieldKind::MultiEntity)
            && summary_type == SummaryType::Count
        {
            return Err(fault(format!(
                "Uncaught exception! Summary type not supported: {} count",
                resolved.leaf
            )));
        }

        let source_idx = if summary_type == SummaryType::RecordCount {
            // record_count only needs row count, reuse slot 0 if available or push dummy.
            ensure_source(
                schema,
                &resolved,
                field_name,
                has_retired,
                &mut select_columns,
                &mut sources,
                &mut source_map,
                true,
            )?
        } else {
            ensure_source(
                schema,
                &resolved,
                field_name,
                has_retired,
                &mut select_columns,
                &mut sources,
                &mut source_map,
                false,
            )?
        };

        summary_specs.push(SummarySpec {
            field_name,
            summary_type,
            target_value,
            kind,
            source_idx,
        });
    }

    // Validate grouping.
    let mut grouping_specs: Vec<GroupingSpec<'_>> = Vec::with_capacity(raw_grouping.len());
    for item in &raw_grouping {
        let Some(field_name) = item.get("field").and_then(Value::as_str) else {
            return Err(fault(format!(
                "API summarize() invalid/missing string 'field':\n{}",
                ruby_value(item)
            )));
        };
        if let Some(permissions) = &permissions
            && !permissions.path_visible(entity_name, field_name)?
        {
            continue;
        }
        let resolved =
            resolve_field_ref(schema, entity_name, entity, field_name, item, "Grouping")?;
        // The JavaScript schema's `no_grouping` flag (URL template, image,
        // summary, password, and serializable fields) refuses grouping before
        // the grouping type is checked.
        if resolved
            .leaf_type
            .and_then(|leaf| {
                leaf.metadata()
                    .javascript_property("no_grouping")
                    .ok()
                    .flatten()
            })
            .and_then(Value::as_bool)
            == Some(true)
        {
            return Err(ReadError::Structured(Box::new(Fault {
                code: 104,
                omit_rpc_code: false,
                message: format!(
                    "API summarize() grouping is not allowed for {}.{}:
{}",
                    resolved.owner,
                    resolved.leaf,
                    ruby_value(item)
                ),
                summary: Some(format!(
                    "Grouping is not allowed for field {}.{}.",
                    resolved.owner, resolved.leaf
                )),
                field: None,
                detail: None,
                kind: FaultKind::Validation,
            })));
        }
        let kind = FieldKind::from_field_type(resolved.leaf_type);
        let dt_name = FieldKind::data_type_name(resolved.leaf_type);

        let raw_type = item.get("type").and_then(Value::as_str).unwrap_or("");
        let valid_types = kind.valid_grouping_types();
        let Some(grouping_type) =
            GroupingType::parse(raw_type).filter(|_| valid_types.contains(&raw_type))
        else {
            return Err(fault(format!(
                "API summarize() grouping option '{raw_type}' not valid for field {}.{} with data type '{dt_name}'\nValid grouping types:\n{}",
                resolved.owner,
                resolved.leaf,
                format_ruby_symbols(valid_types)
            )));
        };

        let direction = match item.get("direction").and_then(Value::as_str) {
            Some("asc") => Direction::Asc,
            Some("desc") => Direction::Desc,
            _ => {
                return Err(fault(format!(
                    "API summarize() invalid/missing string 'direction':\n{}\nValid direction values:[\"asc\", \"desc\"]",
                    ruby_value(item)
                )));
            }
        };

        let status_order = match resolved.leaf_type {
            Some(FieldType::StatusList(meta)) => meta
                .valid_values()?
                .map(|vals| vals.into_iter().map(str::to_owned).collect()),
            _ => None,
        };

        let source_idx = ensure_source(
            schema,
            &resolved,
            field_name,
            has_retired,
            &mut select_columns,
            &mut sources,
            &mut source_map,
            false,
        )?;

        grouping_specs.push(GroupingSpec {
            grouping_type,
            direction,
            kind,
            source_idx,
            status_order,
            _field_name: field_name,
        });
    }

    // Build WHERE clause (filters + non-retired + archived projects + non-draft notes).
    let retirement = if has_retired {
        let mut expr = SqlExpr::raw(
            "NOT EXISTS (SELECT 1 FROM _fake_sg_retired_entities r WHERE r.entity_type = ",
        );
        expr.push_param(SqlValue::Text(entity_name.to_owned()));
        expr.push_sql(" AND r.entity_id = t.id)");
        expr
    } else {
        SqlExpr::raw("1")
    };
    let archived = archived_project_predicate(schema, entity_name, entity, include_archived)?;

    let mut query = SqlExpr::raw("SELECT ");
    for (idx, col) in select_columns.into_iter().enumerate() {
        if idx > 0 {
            query.push_sql(", ");
        }
        query.push_expr(col);
    }
    query.push_sql(&format!(" FROM {} t WHERE (", schema::quote(entity_name)));
    query.push_expr(filter_expr);
    query.push_sql(") AND (");
    query.push_expr(retirement);
    query.push_sql(") AND (");
    query.push_expr(archived);
    query.push_sql(")");
    if let Some(permissions) = &permissions
        && let Some(condition) = permissions.condition(schema, entity_name, &clock, has_retired)?
    {
        query.push_sql(" AND (");
        query.push_expr(condition);
        query.push_sql(")");
    }
    if entity_name == "Note"
        && let Some(column) = entity
            .fields
            .get("publish_status")
            .and_then(|f| f.storage.scalar_column())
    {
        query.push_sql(&format!(" AND t.{} IS NOT 'draft'", schema::quote(column)));
    }
    query.push_sql(" ORDER BY t.id ASC");

    let mut stmt = transaction.prepare(&query.sql)?;
    let raw_rows: Vec<Vec<SqlValue>> = stmt
        .query_map(params_from_iter(&query.params), |row| {
            let mut vals = Vec::with_capacity(row.as_ref().column_count());
            for i in 0..row.as_ref().column_count() {
                vals.push(row.get(i)?);
            }
            Ok(vals)
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;

    // Materialize cell values for each source across all matching rows.
    let mut display_cache: BTreeMap<(String, i64), Option<String>> = BTreeMap::new();
    let mut rows: Vec<Vec<CellValue>> = Vec::with_capacity(raw_rows.len());
    for raw in &raw_rows {
        let record_id = match raw.first() {
            Some(SqlValue::Integer(id)) => *id,
            _ => continue,
        };
        let mut cells = Vec::with_capacity(sources.len());
        for source in &sources {
            let cell = match source {
                FieldSource::Scalar { col_idx } => CellValue::Scalar(raw[*col_idx].clone()),
                FieldSource::Entity { type_idx, id_idx } => {
                    let eref = match (&raw[*type_idx], &raw[*id_idx]) {
                        (SqlValue::Text(kind), SqlValue::Integer(id)) => {
                            let retired = has_retired && is_entity_retired(transaction, kind, *id)?;
                            if retired {
                                None
                            } else {
                                let name = cached_display_name(
                                    schema,
                                    transaction,
                                    &mut display_cache,
                                    kind,
                                    *id,
                                )?;
                                if let Some(mut name) = name {
                                    if let Some(permissions) = &permissions
                                        && !permissions.record_visible(
                                            schema,
                                            transaction,
                                            kind,
                                            *id,
                                            &clock,
                                            has_retired,
                                        )?
                                    {
                                        name.clear();
                                    }
                                    Some(EntityRef {
                                        entity_type: kind.clone(),
                                        id: *id,
                                        name,
                                    })
                                } else {
                                    None
                                }
                            }
                        }
                        _ => None,
                    };
                    CellValue::Entity(eref)
                }
                FieldSource::MultiEntity {
                    owner,
                    leaf,
                    field: link_field,
                    owner_id_idx,
                } => {
                    let owner_id = match owner_id_idx {
                        None => Some(record_id),
                        Some(idx) => match raw[*idx] {
                            SqlValue::Integer(id) => Some(id),
                            _ => None,
                        },
                    };
                    let refs = match owner_id {
                        Some(oid) => {
                            let val = multi_values(
                                schema,
                                transaction,
                                owner,
                                oid,
                                leaf,
                                link_field,
                                has_retired,
                            )?;
                            let mut refs = parse_multi_refs(&val);
                            if let Some(permissions) = &permissions {
                                for reference in &mut refs {
                                    if !permissions.record_visible(
                                        schema,
                                        transaction,
                                        &reference.entity_type,
                                        reference.id,
                                        &clock,
                                        has_retired,
                                    )? {
                                        reference.name.clear();
                                    }
                                }
                            }
                            refs
                        }
                        None => Vec::new(),
                    };
                    CellValue::MultiEntity(refs)
                }
                FieldSource::Calculated {
                    target_name,
                    target,
                    leaf,
                    metadata,
                    target_id_idx,
                } => {
                    let target_id = match target_id_idx {
                        None => Some(record_id),
                        Some(idx) => match raw[*idx] {
                            SqlValue::Integer(id) => Some(id),
                            _ => None,
                        },
                    };
                    let sql_val = match target_id {
                        Some(tid) => {
                            let val = computed::evaluate_calculated(
                                schema,
                                transaction,
                                target_name,
                                target,
                                tid,
                                leaf,
                                metadata,
                                &clock,
                                has_retired,
                                include_archived,
                            )?;
                            json_to_sql_value(&val)
                        }
                        None => SqlValue::Null,
                    };
                    CellValue::Scalar(sql_val)
                }
            };
            cells.push(cell);
        }
        rows.push(cells);
    }

    let hours_per_day = site_hours_per_day(transaction)?;
    let today = NaiveDate::parse_from_str(&clock[..10], "%Y-%m-%d")
        .unwrap_or_else(|_| NaiveDate::from_ymd_opt(2026, 1, 1).unwrap());
    let all_indices: Vec<usize> = (0..rows.len()).collect();
    let top_summaries = compute_summaries(&summary_specs, &rows, &all_indices);
    let groups = if grouping_specs.is_empty() || rows.is_empty() {
        Vec::new()
    } else {
        build_groups(
            &grouping_specs,
            0,
            &summary_specs,
            &rows,
            &all_indices,
            hours_per_day,
            today,
        )
    };

    Ok(json!({
        "summaries": top_summaries,
        "groups": groups,
    }))
}

/// Resolved field target (plain or dotted) before building SQL projections.
struct ResolvedField<'a> {
    owner: &'a str,
    entity: &'a Entity,
    leaf: &'a str,
    leaf_type: Option<&'a FieldType>,
    dotted: Option<DottedPath<'a>>,
}

/// Resolve a plain or dotted field name for `summarize`, returning Shotgun's fault on error.
///
/// `role` is `Summary` or `Grouping`; REST names it in the unknown-field title.
fn resolve_field_ref<'a>(
    schema: &'a Schema,
    entity_name: &'a str,
    entity: &'a Entity,
    field_name: &'a str,
    item: &Value,
    role: &str,
) -> ReadResult<ResolvedField<'a>> {
    let missing = || unknown_field(entity_name, field_name, item, role);
    if field_name.contains('.') {
        match DottedPath::resolve(schema, entity_name, entity, field_name)? {
            Ok(dotted) if !dotted.has_multi_hop() && dotted.all_allowed() => {
                let leaf_type = dotted.leaf_type()?;
                Ok(ResolvedField {
                    owner: dotted.owner,
                    entity: dotted.entity,
                    leaf: dotted.leaf,
                    leaf_type,
                    dotted: Some(dotted),
                })
            }
            Ok(_) | Err(PathError::Missing | PathError::Unreadable) => Err(missing()),
        }
    } else if field_name == "id" {
        Ok(ResolvedField {
            owner: entity_name,
            entity,
            leaf: "id",
            leaf_type: None,
            dotted: None,
        })
    } else if let Some(f) = entity.fields.get(field_name) {
        // Shotgun hides `uuid` from summarize on entities where it isn't in official_schema.
        if f.official_schema().is_none() && field_name == "uuid" {
            return Err(missing());
        }
        Ok(ResolvedField {
            owner: entity_name,
            entity,
            leaf: field_name,
            leaf_type: Some(&f.data_type),
            dotted: None,
        })
    } else {
        Err(missing())
    }
}

/// Describe an unknown summary or grouping field in both transport formats.
fn unknown_field(entity_name: &str, field_name: &str, item: &Value, role: &str) -> ReadError {
    ReadError::Structured(Box::new(Fault {
        code: 104,
        omit_rpc_code: false,
        message: format!(
            "API summarize() {entity_name}.{field_name} doesn't exist:\n{}",
            ruby_value(item)
        ),
        summary: Some(format!(
            "{role} field {entity_name}.{field_name} does not exist."
        )),
        field: None,
        detail: None,
        kind: FaultKind::Validation,
    }))
}

/// Register a field's SQL projection (reusing existing ones) and return its index in `sources`.
#[allow(
    clippy::too_many_arguments,
    reason = "Projection builder needs schema, resolved field, retirement flag, and mutable projection buffers"
)]
fn ensure_source<'a>(
    schema: &'a Schema,
    resolved: &ResolvedField<'a>,
    field_name: &str,
    has_retired: bool,
    select_columns: &mut Vec<SqlExpr>,
    sources: &mut Vec<FieldSource<'a>>,
    source_map: &mut BTreeMap<String, usize>,
    record_count_only: bool,
) -> ReadResult<usize> {
    if record_count_only {
        // Record count never inspects cell values; point to column 0 (t.id).
        if let Some(&idx) = source_map.get("__record_count__") {
            return Ok(idx);
        }
        let idx = sources.len();
        sources.push(FieldSource::Scalar { col_idx: 0 });
        source_map.insert("__record_count__".to_owned(), idx);
        return Ok(idx);
    }
    if let Some(&idx) = source_map.get(field_name) {
        return Ok(idx);
    }
    let idx = sources.len();
    match resolved.leaf_type {
        Some(FieldType::Entity(_)) => {
            let (kind_col, id_col) = entity_columns(field(resolved.entity, resolved.leaf)?)?;
            let type_idx = select_columns.len();
            let id_idx = type_idx + 1;
            if let Some(dotted) = &resolved.dotted {
                select_columns.push(scalar_through(&dotted.hops, "t", kind_col, has_retired)?);
                select_columns.push(scalar_through(&dotted.hops, "t", id_col, has_retired)?);
            } else {
                select_columns.push(SqlExpr::raw(format!("t.{}", schema::quote(kind_col))));
                select_columns.push(SqlExpr::raw(format!("t.{}", schema::quote(id_col))));
            }
            sources.push(FieldSource::Entity { type_idx, id_idx });
        }
        Some(FieldType::MultiEntity(_) | FieldType::Addressing(_) | FieldType::TagList(_)) => {
            let link = field(resolved.entity, resolved.leaf)?;
            multi_route(schema, resolved.owner, resolved.leaf, link)?;
            let owner_id_idx = if let Some(dotted) = &resolved.dotted {
                let col = select_columns.len();
                select_columns.push(scalar_through(&dotted.hops, "t", "id", has_retired)?);
                Some(col)
            } else {
                None
            };
            sources.push(FieldSource::MultiEntity {
                owner: resolved.owner,
                leaf: resolved.leaf,
                field: link,
                owner_id_idx,
            });
        }
        Some(FieldType::Calculated(metadata)) => {
            let target_id_idx = if let Some(dotted) = &resolved.dotted {
                let col = select_columns.len();
                select_columns.push(scalar_through(&dotted.hops, "t", "id", has_retired)?);
                Some(col)
            } else {
                None
            };
            sources.push(FieldSource::Calculated {
                target_name: resolved.owner,
                target: resolved.entity,
                leaf: resolved.leaf,
                metadata,
                target_id_idx,
            });
        }
        _ => {
            let col_idx = select_columns.len();
            let leaf = (resolved.owner, resolved.entity, resolved.leaf);
            let hops = resolved
                .dotted
                .as_ref()
                .map_or(&[][..], |dotted| &dotted.hops);
            select_columns.push(leaf_through(schema, hops, "t", leaf, has_retired)?);
            sources.push(FieldSource::Scalar { col_idx });
        }
    }
    source_map.insert(field_name.to_owned(), idx);
    Ok(idx)
}

/// Check whether a single linked entity is retired.
fn is_entity_retired(transaction: &Connection, kind: &str, id: i64) -> ReadResult<bool> {
    let retired: bool = transaction.query_row(
        "SELECT EXISTS(SELECT 1 FROM _fake_sg_retired_entities WHERE entity_type = ?1 AND entity_id = ?2)",
        (kind, id),
        |row| row.get(0),
    )?;
    Ok(retired)
}

/// Look up and cache an entity's display name for repeated references in one summarize call.
fn cached_display_name(
    schema: &Schema,
    transaction: &Connection,
    cache: &mut BTreeMap<(String, i64), Option<String>>,
    kind: &str,
    id: i64,
) -> ReadResult<Option<String>> {
    let key = (kind.to_owned(), id);
    if let Some(cached) = cache.get(&key) {
        return Ok(cached.clone());
    }
    // Records with a null display name group under a null value (observed for
    // custom non-project types); empty Replies keep an empty name.
    let name = match stored_display_name(schema, transaction, kind, id)? {
        Some(None) if kind == "Reply" => Some(String::new()),
        stored => stored.flatten(),
    };
    cache.insert(key, name.clone());
    Ok(name)
}

/// Parse the JSON array returned by `read::multi_values` into typed `EntityRef` items.
fn parse_multi_refs(value: &Value) -> Vec<EntityRef> {
    let Some(items) = value.as_array() else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|item| {
            let entity_type = item.get("type")?.as_str()?.to_owned();
            let id = item.get("id")?.as_i64()?;
            let name = item
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            Some(EntityRef {
                entity_type,
                id,
                name,
            })
        })
        .collect()
}

/// Convert a JSON value returned by `evaluate_calculated` into a `SqlValue`.
fn json_to_sql_value(value: &Value) -> SqlValue {
    match value {
        Value::Null => SqlValue::Null,
        Value::Bool(b) => SqlValue::Integer(i64::from(*b)),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                SqlValue::Integer(i)
            } else if let Some(f) = n.as_f64() {
                SqlValue::Real(f)
            } else {
                SqlValue::Null
            }
        }
        Value::String(s) => SqlValue::Text(s.clone()),
        _ => SqlValue::Null,
    }
}

/// Read the site's `hours_per_day` preference, falling back to `8.0`.
fn site_hours_per_day(transaction: &Connection) -> ReadResult<f64> {
    let has_table: bool = transaction.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='_fake_sg_site_preferences')",
        [],
        |row| row.get(0),
    )?;
    if !has_table {
        return Ok(DEFAULT_HOURS_PER_DAY);
    }
    let hours: Option<f64> = transaction
        .query_row(
            "SELECT value FROM _fake_sg_site_preferences WHERE name = 'hours_per_day'",
            [],
            |row| row.get(0),
        )
        .ok();
    Ok(hours
        .filter(|v| v.is_finite() && *v > 0.0)
        .unwrap_or(DEFAULT_HOURS_PER_DAY))
}

/// Round a floating-point value to `places` decimal places, avoiding `-0.0`.
fn round_decimals(value: f64, places: u32) -> f64 {
    let factor = 10_f64.powi(places as i32);
    let rounded = (value * factor).round() / factor;
    if rounded == 0.0 { 0.0 } else { rounded }
}

/// Extract a numeric value as `f64` from a scalar SQL value.
fn sql_as_f64(val: &SqlValue) -> Option<f64> {
    match val {
        SqlValue::Integer(i) => Some(*i as f64),
        SqlValue::Real(f) if f.is_finite() => Some(*f),
        _ => None,
    }
}

/// Format a SQLite datetime string into Shotgun's `summarize` UTC string (`YYYY-MM-DD HH:MM:SS UTC`).
fn format_summary_datetime(raw: &str) -> String {
    let cleaned = raw.trim().replace('T', " ");
    let without_tz = cleaned
        .trim_end_matches('Z')
        .trim_end_matches(" UTC")
        .trim();
    let without_frac = without_tz.split('.').next().unwrap_or(without_tz);
    format!("{without_frac} UTC")
}

/// Compute all requested summary values for the given subset of row indices.
fn compute_summaries(
    specs: &[SummarySpec<'_>],
    rows: &[Vec<CellValue>],
    indices: &[usize],
) -> Map<String, Value> {
    let mut out = Map::with_capacity(specs.len());
    for spec in specs {
        let value = compute_one_summary(spec, rows, indices);
        out.insert(spec.field_name.to_owned(), value);
    }
    out
}

/// Compute one summary metric over the specified row indices.
fn compute_one_summary(
    spec: &SummarySpec<'_>,
    rows: &[Vec<CellValue>],
    indices: &[usize],
) -> Value {
    let is_int_kind = matches!(spec.kind, FieldKind::Number | FieldKind::Duration);
    match spec.summary_type {
        SummaryType::RecordCount => json!(indices.len() as i64),
        SummaryType::Count => {
            let count = indices
                .iter()
                .filter(|&&i| match &rows[i][spec.source_idx] {
                    CellValue::Scalar(SqlValue::Null) => false,
                    CellValue::Scalar(_) => true,
                    CellValue::Entity(e) => e.is_some(),
                    CellValue::MultiEntity(v) => !v.is_empty(),
                })
                .count() as i64;
            json!(count)
        }
        SummaryType::Sum => {
            if is_int_kind {
                let mut total: i64 = 0;
                for &i in indices {
                    if let CellValue::Scalar(SqlValue::Integer(v)) = &rows[i][spec.source_idx] {
                        total = total.saturating_add(*v);
                    }
                }
                json!(total)
            } else {
                let mut total: f64 = 0.0;
                for &i in indices {
                    if let CellValue::Scalar(sv) = &rows[i][spec.source_idx]
                        && let Some(v) = sql_as_f64(sv)
                    {
                        total += v;
                    }
                }
                json!(round_decimals(total, 6))
            }
        }
        SummaryType::Minimum => {
            if is_int_kind {
                let min = indices
                    .iter()
                    .filter_map(|&i| match &rows[i][spec.source_idx] {
                        CellValue::Scalar(SqlValue::Integer(v)) => Some(*v),
                        _ => None,
                    })
                    .min()
                    .unwrap_or(0);
                json!(min)
            } else {
                let min = indices
                    .iter()
                    .filter_map(|&i| match &rows[i][spec.source_idx] {
                        CellValue::Scalar(sv) => sql_as_f64(sv),
                        _ => None,
                    })
                    .reduce(f64::min)
                    .unwrap_or(0.0);
                json!(round_decimals(min, 6))
            }
        }
        SummaryType::Maximum => {
            if is_int_kind {
                let max = indices
                    .iter()
                    .filter_map(|&i| match &rows[i][spec.source_idx] {
                        CellValue::Scalar(SqlValue::Integer(v)) => Some(*v),
                        _ => None,
                    })
                    .max()
                    .unwrap_or(0);
                json!(max)
            } else {
                let max = indices
                    .iter()
                    .filter_map(|&i| match &rows[i][spec.source_idx] {
                        CellValue::Scalar(sv) => sql_as_f64(sv),
                        _ => None,
                    })
                    .reduce(f64::max)
                    .unwrap_or(0.0);
                json!(round_decimals(max, 6))
            }
        }
        SummaryType::Average => {
            let mut sum = 0.0;
            let mut count = 0usize;
            for &i in indices {
                if let CellValue::Scalar(sv) = &rows[i][spec.source_idx]
                    && let Some(v) = sql_as_f64(sv)
                {
                    sum += v;
                    count += 1;
                }
            }
            if count == 0 {
                json!(0.0)
            } else {
                json!(round_decimals(sum / count as f64, 4))
            }
        }
        SummaryType::Earliest | SummaryType::Latest => {
            let mut best: Option<&str> = None;
            for &i in indices {
                if let CellValue::Scalar(SqlValue::Text(s)) = &rows[i][spec.source_idx] {
                    best = match best {
                        None => Some(s.as_str()),
                        Some(cur) => {
                            let replace = if spec.summary_type == SummaryType::Earliest {
                                s.as_str() < cur
                            } else {
                                s.as_str() > cur
                            };
                            if replace { Some(s.as_str()) } else { Some(cur) }
                        }
                    };
                }
            }
            match best {
                None => Value::Null,
                Some(s) if spec.kind == FieldKind::DateTime => {
                    Value::String(format_summary_datetime(s))
                }
                Some(s) => Value::String(s.to_owned()),
            }
        }
        SummaryType::Checked => {
            let count = indices
                .iter()
                .filter(|&&i| {
                    matches!(
                        &rows[i][spec.source_idx],
                        CellValue::Scalar(SqlValue::Integer(v)) if *v != 0
                    )
                })
                .count() as i64;
            json!(count)
        }
        SummaryType::Unchecked => {
            let count = indices
                .iter()
                .filter(|&&i| {
                    !matches!(
                        &rows[i][spec.source_idx],
                        CellValue::Scalar(SqlValue::Integer(v)) if *v != 0
                    )
                })
                .count() as i64;
            json!(count)
        }
        SummaryType::StatusList => {
            let mut distinct = BTreeSet::new();
            for &i in indices {
                if let CellValue::Scalar(SqlValue::Text(s)) = &rows[i][spec.source_idx]
                    && !s.is_empty()
                {
                    distinct.insert(s.as_str());
                }
            }
            match distinct.len() {
                0 => json!("na"),
                1 => json!(distinct.into_iter().next().unwrap()),
                _ => json!("ip"),
            }
        }
        SummaryType::StatusPercentage | SummaryType::StatusPercentageAsFloat => {
            let target = spec.target_value.as_deref().unwrap_or("");
            let mut non_null = 0usize;
            let mut matched = 0usize;
            for &i in indices {
                if let CellValue::Scalar(SqlValue::Text(s)) = &rows[i][spec.source_idx]
                    && !s.is_empty()
                {
                    non_null += 1;
                    if s == target {
                        matched += 1;
                    }
                }
            }
            if non_null == 0 {
                if spec.summary_type == SummaryType::StatusPercentageAsFloat {
                    json!(-1)
                } else {
                    json!(0)
                }
            } else {
                let pct = (matched as f64 / non_null as f64) * 100.0;
                if spec.summary_type == SummaryType::StatusPercentageAsFloat {
                    json!(pct.floor() as i64)
                } else {
                    json!(pct.round() as i64)
                }
            }
        }
        SummaryType::Percentage => {
            let target = spec.target_value.as_deref().unwrap_or("");
            let total = indices.len();
            if total == 0 {
                return json!(0);
            }
            let matched = indices
                .iter()
                .filter(|&&i| {
                    matches!(
                        &rows[i][spec.source_idx],
                        CellValue::Scalar(SqlValue::Text(s)) if s == target
                    )
                })
                .count();
            let pct = ((matched as f64 / total as f64) * 100.0).round() as i64;
            json!(pct)
        }
    }
}

/// One bucket produced by grouping a row at a single grouping level.
struct GroupBucket {
    dedup_key: String,
    sort_key: Option<SortKey>,
    group_name: Value,
    group_value: Value,
}

/// Recursively partition `indices` according to `grouping_specs[level..]`.
fn build_groups(
    grouping_specs: &[GroupingSpec<'_>],
    level: usize,
    summary_specs: &[SummarySpec<'_>],
    rows: &[Vec<CellValue>],
    indices: &[usize],
    hours_per_day: f64,
    today: NaiveDate,
) -> Vec<Value> {
    let spec = &grouping_specs[level];
    let mut buckets: Vec<(GroupBucket, Vec<usize>)> = Vec::new();
    let mut key_to_pos: BTreeMap<String, usize> = BTreeMap::new();

    for &row_idx in indices {
        let row_buckets =
            group_buckets_for_cell(spec, &rows[row_idx][spec.source_idx], hours_per_day, today);
        for bucket in row_buckets {
            if let Some(&pos) = key_to_pos.get(&bucket.dedup_key) {
                buckets[pos].1.push(row_idx);
            } else {
                let pos = buckets.len();
                key_to_pos.insert(bucket.dedup_key.clone(), pos);
                buckets.push((bucket, vec![row_idx]));
            }
        }
    }

    // Sort groups: non-nulls ordered by `direction`, NULLs always last.
    buckets.sort_by(|(a, _), (b, _)| match (&a.sort_key, &b.sort_key) {
        (None, None) => std::cmp::Ordering::Equal,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (Some(_), None) => std::cmp::Ordering::Less,
        (Some(ak), Some(bk)) => match spec.direction {
            Direction::Asc => ak.cmp_asc(bk),
            Direction::Desc => bk.cmp_asc(ak),
        },
    });

    let has_subgroups = level + 1 < grouping_specs.len();
    let mut out = Vec::with_capacity(buckets.len());
    for (bucket, group_indices) in buckets {
        let summaries = compute_summaries(summary_specs, rows, &group_indices);
        let mut obj = Map::new();
        obj.insert("group_name".to_owned(), bucket.group_name);
        obj.insert("group_value".to_owned(), bucket.group_value);
        obj.insert("summaries".to_owned(), Value::Object(summaries));
        if has_subgroups {
            let sub = build_groups(
                grouping_specs,
                level + 1,
                summary_specs,
                rows,
                &group_indices,
                hours_per_day,
                today,
            );
            obj.insert("groups".to_owned(), Value::Array(sub));
        }
        out.push(Value::Object(obj));
    }
    out
}

/// Produce one (or more, for multi-entity fields) grouping bucket for a single cell value.
fn group_buckets_for_cell(
    spec: &GroupingSpec<'_>,
    cell: &CellValue,
    hours_per_day: f64,
    today: NaiveDate,
) -> Vec<GroupBucket> {
    let null_bucket = || {
        vec![GroupBucket {
            dedup_key: "__NULL__".to_owned(),
            sort_key: None,
            group_name: json!(""),
            group_value: Value::Null,
        }]
    };

    match spec.kind {
        FieldKind::Text | FieldKind::List => {
            let CellValue::Scalar(SqlValue::Text(s)) = cell else {
                return null_bucket();
            };
            if s.is_empty() {
                return null_bucket();
            }
            match spec.grouping_type {
                GroupingType::FirstLetter => {
                    let ch: String = s.chars().next().unwrap().to_uppercase().collect();
                    vec![GroupBucket {
                        dedup_key: format!("fl:{ch}"),
                        sort_key: Some(SortKey::Text(ch.to_lowercase())),
                        group_name: json!(ch),
                        group_value: json!(ch),
                    }]
                }
                _ => vec![GroupBucket {
                    dedup_key: format!("t:{s}"),
                    sort_key: Some(SortKey::Text(s.to_lowercase())),
                    group_name: json!(s),
                    group_value: json!(s),
                }],
            }
        }
        FieldKind::StatusList => {
            let CellValue::Scalar(SqlValue::Text(s)) = cell else {
                return null_bucket();
            };
            if s.is_empty() {
                return null_bucket();
            }
            let pos = spec
                .status_order
                .as_ref()
                .and_then(|order| order.iter().position(|code| code == s))
                .unwrap_or(usize::MAX);
            vec![GroupBucket {
                dedup_key: format!("st:{s}"),
                sort_key: Some(SortKey::StatusPos(pos, s.to_lowercase())),
                group_name: json!(s),
                group_value: json!(s),
            }]
        }
        FieldKind::Checkbox => {
            let checked = matches!(
                cell,
                CellValue::Scalar(SqlValue::Integer(v)) if *v != 0
            );
            if checked {
                vec![GroupBucket {
                    dedup_key: "chk:t".to_owned(),
                    sort_key: Some(SortKey::Int(1)),
                    group_name: json!("[x]"),
                    group_value: json!("t"),
                }]
            } else if matches!(cell, CellValue::Scalar(SqlValue::Null)) {
                // A checkbox without a value looks unchecked but has its own group.
                vec![GroupBucket {
                    group_name: json!("[ ]"),
                    ..null_bucket().remove(0)
                }]
            } else {
                vec![GroupBucket {
                    dedup_key: "chk:f".to_owned(),
                    sort_key: Some(SortKey::Int(0)),
                    group_name: json!("[ ]"),
                    group_value: json!("f"),
                }]
            }
        }
        FieldKind::Number | FieldKind::Float => {
            let CellValue::Scalar(sv) = cell else {
                return null_bucket();
            };
            let Some(num) = sql_as_f64(sv) else {
                return null_bucket();
            };
            if let Some(step) = spec.grouping_type.numeric_bucket_step() {
                let bucket = (num / step as f64).floor() as i64 * step;
                vec![GroupBucket {
                    dedup_key: format!("nb:{bucket}"),
                    sort_key: Some(SortKey::Int(bucket)),
                    group_name: json!(bucket),
                    group_value: json!(bucket),
                }]
            } else {
                let text = match sv {
                    SqlValue::Integer(i) => i.to_string(),
                    SqlValue::Real(f) => format_float_exact(*f),
                    _ => return null_bucket(),
                };
                vec![GroupBucket {
                    dedup_key: format!("ne:{text}"),
                    sort_key: Some(SortKey::Float(num)),
                    group_name: json!(text),
                    group_value: json!(text),
                }]
            }
        }
        FieldKind::Duration => {
            let CellValue::Scalar(sv) = cell else {
                return null_bucket();
            };
            let Some(mins) = sql_as_f64(sv) else {
                return null_bucket();
            };
            let day_mins = hours_per_day * 60.0;
            match spec.grouping_type {
                GroupingType::OneDay => {
                    let days = (mins / day_mins).floor() as i64;
                    let bucket_mins = days as f64 * day_mins;
                    let name = format_duration_days(days as f64);
                    let val = format!("{bucket_mins:.1}");
                    vec![GroupBucket {
                        dedup_key: format!("d1:{days}"),
                        sort_key: Some(SortKey::Int(days)),
                        group_name: json!(name),
                        group_value: json!(val),
                    }]
                }
                GroupingType::FiveDays => {
                    let five_days = (mins / (day_mins * 5.0)).floor() as i64 * 5;
                    let bucket_mins = five_days as f64 * day_mins;
                    let name = format_duration_days(five_days as f64);
                    let val = format!("{bucket_mins:.1}");
                    vec![GroupBucket {
                        dedup_key: format!("d5:{five_days}"),
                        sort_key: Some(SortKey::Int(five_days)),
                        group_name: json!(name),
                        group_value: json!(val),
                    }]
                }
                _ => {
                    let days = mins / day_mins;
                    let name = format_duration_days(days);
                    let val = match sv {
                        SqlValue::Integer(i) => i.to_string(),
                        SqlValue::Real(f) => format_float_exact(*f),
                        _ => return null_bucket(),
                    };
                    vec![GroupBucket {
                        dedup_key: format!("de:{val}"),
                        sort_key: Some(SortKey::Float(mins)),
                        group_name: json!(name),
                        group_value: json!(val),
                    }]
                }
            }
        }
        FieldKind::Date | FieldKind::DateTime => {
            let CellValue::Scalar(SqlValue::Text(raw)) = cell else {
                return null_bucket();
            };
            let Some(date) = parse_naive_date(raw) else {
                return null_bucket();
            };
            match spec.grouping_type {
                GroupingType::Exact => {
                    if spec.kind == FieldKind::Date {
                        let name = date.format("%b %d %y").to_string();
                        let val = date.format("%Y-%m-%d").to_string();
                        vec![GroupBucket {
                            dedup_key: format!("dt:{val}"),
                            sort_key: Some(SortKey::Text(val.clone())),
                            group_name: json!(name),
                            group_value: json!(val),
                        }]
                    } else {
                        let cleaned = raw
                            .trim()
                            .replace('T', " ")
                            .trim_end_matches('Z')
                            .trim_end_matches(" UTC")
                            .to_owned();
                        let name = cleaned.split('.').next().unwrap_or(&cleaned).to_owned();
                        vec![GroupBucket {
                            dedup_key: format!("dtm:{cleaned}"),
                            sort_key: Some(SortKey::Text(cleaned.clone())),
                            group_name: json!(name),
                            group_value: json!(cleaned),
                        }]
                    }
                }
                GroupingType::Day => {
                    let name = date.format("%B %d, %Y").to_string();
                    let val = date.format("%Y-%m-%d").to_string();
                    vec![GroupBucket {
                        dedup_key: format!("day:{val}"),
                        sort_key: Some(SortKey::Text(val.clone())),
                        group_name: json!(name),
                        group_value: json!(val),
                    }]
                }
                GroupingType::Week => {
                    let days_from_sun = date.weekday().num_days_from_sunday() as i64;
                    let start = date - Duration::days(days_from_sun);
                    let end = start + Duration::days(6);
                    let name = format!(
                        "{} to {}",
                        start.format("%B %d, %Y"),
                        end.format("%B %d, %Y")
                    );
                    let val = start.format("%Y-%m-%d").to_string();
                    vec![GroupBucket {
                        dedup_key: format!("wk:{val}"),
                        sort_key: Some(SortKey::Text(val.clone())),
                        group_name: json!(name),
                        group_value: json!(val),
                    }]
                }
                GroupingType::Month => {
                    let start = NaiveDate::from_ymd_opt(date.year(), date.month(), 1).unwrap();
                    let name = start.format("%B %Y").to_string();
                    let val = start.format("%Y-%m-%d").to_string();
                    vec![GroupBucket {
                        dedup_key: format!("mo:{val}"),
                        sort_key: Some(SortKey::Text(val.clone())),
                        group_name: json!(name),
                        group_value: json!(val),
                    }]
                }
                GroupingType::Quarter => {
                    let q = (date.month() - 1) / 3 + 1;
                    let q_month = (q - 1) * 3 + 1;
                    let start = NaiveDate::from_ymd_opt(date.year(), q_month, 1).unwrap();
                    let name = format!("Q{q} {}", date.year());
                    let val = start.format("%Y-%m-%d").to_string();
                    vec![GroupBucket {
                        dedup_key: format!("q:{val}"),
                        sort_key: Some(SortKey::Text(val.clone())),
                        group_name: json!(name),
                        group_value: json!(val),
                    }]
                }
                GroupingType::Year => {
                    let start = NaiveDate::from_ymd_opt(date.year(), 1, 1).unwrap();
                    let name = format!("{}", date.year());
                    let val = start.format("%Y-%m-%d").to_string();
                    vec![GroupBucket {
                        dedup_key: format!("yr:{val}"),
                        sort_key: Some(SortKey::Text(val.clone())),
                        group_name: json!(name),
                        group_value: json!(val),
                    }]
                }
                GroupingType::ClusteredDate => {
                    let (order, label) = clustered_date_bucket(date, today);
                    vec![GroupBucket {
                        dedup_key: format!("cd:{label}"),
                        sort_key: Some(SortKey::Int(order)),
                        group_name: json!(label),
                        group_value: json!(label),
                    }]
                }
                _ => null_bucket(),
            }
        }
        FieldKind::Entity => {
            let CellValue::Entity(Some(eref)) = cell else {
                return null_bucket();
            };
            match spec.grouping_type {
                GroupingType::EntityType => vec![GroupBucket {
                    dedup_key: format!("et:{}", eref.entity_type),
                    sort_key: Some(SortKey::Text(eref.entity_type.to_lowercase())),
                    group_name: json!(eref.entity_type),
                    group_value: json!(eref.entity_type),
                }],
                GroupingType::FirstLetter => {
                    let Some(first) = eref.name.chars().next() else {
                        return null_bucket();
                    };
                    let ch: String = first.to_uppercase().collect();
                    vec![GroupBucket {
                        dedup_key: format!("efl:{ch}"),
                        sort_key: Some(SortKey::Text(ch.to_lowercase())),
                        group_name: json!(ch),
                        group_value: json!(ch),
                    }]
                }
                _ => vec![GroupBucket {
                    dedup_key: format!("e:{}:{}", eref.entity_type, eref.id),
                    sort_key: Some(SortKey::Entity(eref.name.to_lowercase(), eref.id)),
                    group_name: json!(eref.name),
                    group_value: json!({
                        "type": eref.entity_type,
                        "id": eref.id,
                        "name": eref.name,
                        "valid": "valid",
                    }),
                }],
            }
        }
        FieldKind::MultiEntity => {
            let CellValue::MultiEntity(refs) = cell else {
                return vec![GroupBucket {
                    dedup_key: "__EMPTY_MULTI__".to_owned(),
                    sort_key: None,
                    group_name: json!(""),
                    group_value: json!([]),
                }];
            };
            if refs.is_empty() {
                return vec![GroupBucket {
                    dedup_key: "__EMPTY_MULTI__".to_owned(),
                    sort_key: None,
                    group_name: json!(""),
                    group_value: json!([]),
                }];
            }
            refs.iter()
                .map(|eref| match spec.grouping_type {
                    GroupingType::EntityType => GroupBucket {
                        dedup_key: format!("met:{}", eref.entity_type),
                        sort_key: Some(SortKey::Text(eref.entity_type.to_lowercase())),
                        group_name: json!(eref.entity_type),
                        group_value: json!(eref.entity_type),
                    },
                    GroupingType::FirstLetter => {
                        let ch: String = eref
                            .name
                            .chars()
                            .next()
                            .map(|c| c.to_uppercase().collect())
                            .unwrap_or_default();
                        GroupBucket {
                            dedup_key: format!("mfl:{ch}"),
                            sort_key: if ch.is_empty() {
                                None
                            } else {
                                Some(SortKey::Text(ch.to_lowercase()))
                            },
                            group_name: json!(ch),
                            group_value: json!(ch),
                        }
                    }
                    _ => GroupBucket {
                        dedup_key: format!("me:{}:{}", eref.entity_type, eref.id),
                        sort_key: Some(SortKey::Entity(eref.name.to_lowercase(), eref.id)),
                        group_name: json!(eref.name),
                        group_value: json!([{
                            "type": eref.entity_type,
                            "id": eref.id,
                            "name": eref.name,
                            "valid": "valid",
                        }]),
                    },
                })
                .collect()
        }
        _ => null_bucket(),
    }
}

/// Format a float without trailing zeroes for exact numeric grouping labels.
fn format_float_exact(value: f64) -> String {
    let rounded = round_decimals(value, 6);
    if rounded.fract() == 0.0 {
        format!("{rounded:.1}")
    } else {
        format!("{rounded}")
    }
}

/// Format a duration expressed in workdays (`0 day`, `1 day`, `5 days`, `10.42 days`).
fn format_duration_days(days: f64) -> String {
    let rounded = round_decimals(days, 2);
    let num = if rounded.fract() == 0.0 {
        format!("{}", rounded as i64)
    } else {
        let s = format!("{rounded:.2}");
        s.trim_end_matches('0').trim_end_matches('.').to_owned()
    };
    let unit = if rounded.abs() <= 1.0 { "day" } else { "days" };
    format!("{num} {unit}")
}

/// Parse a `YYYY-MM-DD` date prefix from a date or datetime string.
fn parse_naive_date(raw: &str) -> Option<NaiveDate> {
    if raw.len() >= 10
        && let Ok(date) = NaiveDate::parse_from_str(&raw[..10], "%Y-%m-%d")
    {
        return Some(date);
    }
    NaiveDateTime::parse_from_str(raw.trim(), "%Y-%m-%d %H:%M:%S")
        .ok()
        .map(|dt| dt.date())
}

/// Map a date to Shotgun's relative `clustered_date` bucket and chronological sort rank.
fn clustered_date_bucket(date: NaiveDate, today: NaiveDate) -> (i64, &'static str) {
    let week_start = today - Duration::days(today.weekday().num_days_from_sunday() as i64);
    let last_week_start = week_start - Duration::days(7);
    let next_week_start = week_start + Duration::days(7);
    let next_week_end = next_week_start + Duration::days(6);

    let this_month_start = NaiveDate::from_ymd_opt(today.year(), today.month(), 1).unwrap();
    let last_month_start = if today.month() == 1 {
        NaiveDate::from_ymd_opt(today.year() - 1, 12, 1).unwrap()
    } else {
        NaiveDate::from_ymd_opt(today.year(), today.month() - 1, 1).unwrap()
    };
    let next_month_start = if today.month() == 12 {
        NaiveDate::from_ymd_opt(today.year() + 1, 1, 1).unwrap()
    } else {
        NaiveDate::from_ymd_opt(today.year(), today.month() + 1, 1).unwrap()
    };
    let after_next_month = if next_month_start.month() == 12 {
        NaiveDate::from_ymd_opt(next_month_start.year() + 1, 1, 1).unwrap()
    } else {
        NaiveDate::from_ymd_opt(next_month_start.year(), next_month_start.month() + 1, 1).unwrap()
    };

    if date == today {
        (4, "today")
    } else if date == today - Duration::days(1) {
        (3, "yesterday")
    } else if date == today + Duration::days(1) {
        (5, "tomorrow")
    } else if date >= week_start && date < today {
        (2, "earlier_this_week")
    } else if date > today && date < next_week_start {
        (6, "later_this_week")
    } else if date >= last_week_start && date < week_start {
        (1, "last_week")
    } else if date >= next_week_start && date <= next_week_end {
        (7, "next_week")
    } else if date >= this_month_start && date < today {
        (0, "earlier_this_month")
    } else if date > today && date < next_month_start {
        (8, "later_this_month")
    } else if date >= last_month_start && date < this_month_start {
        (-1, "last_month")
    } else if date >= next_month_start && date < after_next_month {
        (9, "next_month")
    } else if date < last_month_start {
        (-2, "long_ago")
    } else {
        (10, "distant_future")
    }
}

#[cfg(test)]
mod tests {
    //! Check summarize fault details that only the REST transport renders.

    use super::*;

    /// Unknown summary and grouping fields keep the RPC text and a role-specific REST title.
    #[test]
    fn unknown_fields_name_their_role() {
        let schema = Schema::default();
        let entity = Entity::default();
        for role in ["Summary", "Grouping"] {
            let item = json!({"field": "nope", "type": "record_count"});
            let Err(ReadError::Structured(fault)) =
                resolve_field_ref(&schema, "Shot", &entity, "nope", &item, role)
            else {
                panic!("expected a structured fault");
            };
            assert_eq!(
                fault.message,
                format!(
                    "API summarize() Shot.nope doesn't exist:\n{}",
                    ruby_value(&item)
                )
            );
            assert_eq!(
                fault.summary.as_deref(),
                Some(format!("{role} field Shot.nope does not exist.").as_str())
            );
            assert!(matches!(fault.kind, FaultKind::Validation));
        }
    }
}
