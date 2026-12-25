//! Compile Shotgun filter conditions into parameterized SQLite predicates, with the source's
//! validation faults.

use std::{
    collections::{BTreeMap, BTreeSet},
    str::FromStr,
};

use bigdecimal::BigDecimal;
use rusqlite::types::Value as SqlValue;
use serde_json::{Value, json};

use super::{
    CalendarPeriod, DateRelation, EntityRelation, EqualityRelation, FilterNode, LatestPreset,
    LogicalOperator, NumericKind, NumericRelation, ParsedRelation, ReadError, ReadResult, Relation,
    RelativeDateRelation, RelativeDateUnit, SqlExpr, TextRelation, connection_visibility,
    display_column, dotted, dotted::leaf_sql, entity_columns, fault, field, multi_base_query,
    multi_route, route_source, scalar_column, stored_route, validate,
};
use crate::{
    preferences::SitePreferences,
    schema::{self, Entity, Field, FieldType, Schema},
    shotgun_api::derived,
};

/// Parse and compile a raw JSON filter object into a parameterized SQL predicate.
pub(in crate::shotgun_api) fn compile_filter_value(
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
pub(in crate::shotgun_api) fn compile_visible_filter_value(
    schema: &Schema,
    entity_name: &str,
    entity: &Entity,
    raw_filter: &Value,
    clock: &str,
    has_retired_table: bool,
    permissions: Option<&crate::shotgun_api::permissions::ReadPermissions>,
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
pub(in crate::shotgun_api) fn archived_project_predicate(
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
pub(super) fn filter(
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
                return Err(validate::missing_field_fault(
                    entity_name,
                    &validate::Condition {
                        path: name,
                        relation: relation.as_str(),
                        values,
                    },
                ));
            }
            if let Some(error) = unfilterable(schema, entity_name, name, relation, values) {
                return Err(error);
            }
            // The source ignores conditions on `image_source_entity`: every
            // record matches, whatever the relation or value.
            if name == "image_source_entity" && super::super::image_source::computed(entity, name)?
            {
                return Ok(SqlExpr::raw("1"));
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
            let computed = derived::expression(schema, entity_name, name, "t")?.map(SqlExpr::raw);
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
                        computed,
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
                    computed,
                ),
                FieldType::Timecode(_) => number_filter(
                    entity_name,
                    entity,
                    name,
                    target_field.data_type.as_str(),
                    NumericKind::Integer,
                    relation,
                    values,
                    computed,
                ),
                FieldType::Footage(_) => number_filter(
                    entity_name,
                    entity,
                    name,
                    target_field.data_type.as_str(),
                    NumericKind::Footage,
                    relation,
                    values,
                    computed,
                ),
                FieldType::Text(_) => {
                    let expression = text_filter(
                        entity_name,
                        entity,
                        name,
                        target_field.data_type.as_str(),
                        false,
                        relation,
                        values,
                        computed,
                    )?;
                    // The source ignores conditions on JSON text fields: every
                    // record matches, whatever the relation or value.
                    if crate::shotgun_api::json_text::is_json_text_field(entity_name, name) {
                        Ok(SqlExpr::raw("1"))
                    } else {
                        Ok(expression)
                    }
                }
                FieldType::List(_) | FieldType::StatusList(_) => text_filter(
                    entity_name,
                    entity,
                    name,
                    target_field.data_type.as_str(),
                    true,
                    relation,
                    values,
                    computed,
                ),
                FieldType::EntityType(_) => {
                    entity_type_filter(entity, name, relation, values, computed)
                }
                FieldType::Jsonb(_) => jsonb_filter(entity, name, relation, values, computed),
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
                    computed,
                ),
                FieldType::DateTime(_) => date_filter(
                    entity_name,
                    entity,
                    name,
                    true,
                    relation,
                    values,
                    clock,
                    computed,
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
                FieldType::Checkbox(_) => checkbox_filter(entity, name, relation, values, computed),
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
                | FieldType::UrlTemplate(_)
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
        return Err(validate::missing_field_fault(
            entity_name,
            &validate::Condition {
                path: name,
                relation: relation.as_str(),
                values,
            },
        ));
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
    multi_filter(
        schema,
        LinkContext {
            root: entity_name,
            owner: entity_name,
            alias: "t",
            path: "tags",
        },
        tags_field,
        relation,
        &validate::tag_list_values(relation.as_str(), values)?,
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
                (
                    target,
                    parts[2],
                    SqlExpr::raw(leaf_sql(schema, target_name, target, &rest, "m")?),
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
                let expr = dotted::leaf_through(
                    schema,
                    &sub.hops,
                    "m",
                    (sub.owner, sub.entity, sub.leaf),
                    has_retired_table,
                )?;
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
pub(super) fn scalar_filter(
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
        | FieldType::UrlTemplate(_)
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
        return Err(super::validate::image_value_fault(
            relation.as_str(),
            values,
        ));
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
            return Err(super::validate::arity(rel, "a 1-element", values));
        }
        Relation::In | Relation::NotIn if values.is_empty() => {
            return Err(super::validate::arity(rel, "at least a 1-element", values));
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
                crate::shotgun_api::fault::crud_failure(
                    "read",
                    10,
                    format!(
                        "Please check your filters for possible invalid value, invalid input syntax for type uuid: \"{text}\". -- Read failed for entity type [{root_entity}]"
                    ),
                )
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
                    crate::shotgun_api::fault::crud_failure(
                        "read",
                        10,
                        format!(
                            "Please check your filters for possible invalid value, invalid input syntax for type uuid: \"{text}\". -- Read failed for entity type [{root_entity}]"
                        ),
                    )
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
            return Err(crate::shotgun_api::fault::invalid_color(
                "read", value, is_format,
            ));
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

/// Where a link filter applies, for SQL correlation and Shotgun's fault text.
#[derive(Clone, Copy)]
pub(super) struct LinkContext<'a> {
    /// The entity type being queried, named in `CRUD ERROR` faults.
    pub(super) root: &'a str,
    /// The entity type that owns the link field.
    pub(super) owner: &'a str,
    /// SQL alias of the owning row.
    pub(super) alias: &'a str,
    /// Full filter path, which ends at the link field.
    pub(super) path: &'a str,
}

impl LinkContext<'_> {
    /// Shotgun's generic fault for filter values its query builder cannot handle.
    fn read_failed(&self) -> ReadError {
        super::validate::crud_error(self.root)
    }
}

/// Treat `type_is None` like `is None`, which is how Shotgun compares an empty link's type.
pub(super) fn null_type_relation(relation: EntityRelation, values: &[Value]) -> EntityRelation {
    match relation {
        EntityRelation::TypeIs if values == [Value::Null] => EntityRelation::Is,
        EntityRelation::TypeIsNot if values == [Value::Null] => EntityRelation::IsNot,
        relation => relation,
    }
}

/// Filter a connection-backed multi-entity field with any-match semantics.
pub(super) fn multi_filter(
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
    let mut route = multi_route(schema, owner, name, link)?;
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
    // The source's SQL for sibling Tasks can only compare one Task.
    if (owner, name) == ("Task", "sibling_tasks")
        && (!matches!(entity_relation, EntityRelation::Is | EntityRelation::IsNot)
            || values == [Value::Null])
    {
        return Err(validate::crud_error(context.root));
    }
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
    // Only null and dotted filters keep to open Notes; the source compares the
    // rest with every linked Note.
    if name == "open_notes" {
        route = stored_route(schema, owner, name, link)?;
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
pub(super) fn active_entity(kind: &str, id: i64, has_retired_table: bool) -> SqlExpr {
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
pub(in crate::shotgun_api) fn ruby_value(value: &Value) -> String {
    crate::shotgun_api::ruby::pretty(value)
}

/// Render a source filter condition using its compact or multiline Ruby layout.
pub(super) fn ruby_condition(name: &str, relation: &str, values: &[Value]) -> String {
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
    let valid = valid.iter().map(|value| value.as_str()).collect::<Vec<_>>();
    validate::invalid_relation_fault(
        (entity, leaf_name(name), data_type),
        &validate::Condition {
            path: name,
            relation: relation.as_str(),
            values,
        },
        &valid,
    )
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
            | FieldType::UrlTemplate(_)
    ) {
        return None;
    }
    Some(validate::unfilterable_fault(
        owner,
        name,
        data_type.as_str(),
        &validate::Condition {
            path,
            relation: relation.as_str(),
            values,
        },
    ))
}

/// Describe an invalid filter value using the source's Ruby type names.
fn invalid_value(entity: &str, name: &str, expected: &str, value: &Value) -> ReadError {
    let classes = format!("[{expected}]");
    crate::shotgun_api::fault::invalid_field_type(
        "read",
        entity,
        leaf_name(name),
        &classes,
        &classes,
        value,
    )
}

/// Return the final field of a possibly dotted filter path.
pub(super) fn leaf_name(path: &str) -> &str {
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
                    let classes = "[Hash,\n ActiveSupport::HashWithIndifferentAccess,\n ActionDispatch::Http::Parameters,\n ActionDispatch::Http::ParamsHashWithIndifferentAccess,\n NilClass]";
                    return Err(crate::shotgun_api::fault::invalid_field_type(
                        "read", owner, field, classes, classes, value,
                    ));
                }
                crate::shotgun_api::write::entity_hash(schema, "read", value)?;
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
                    return Err(crate::shotgun_api::fault::invalid_field_type(
                        "read", owner, field, "[String]", "[String]", value,
                    ));
                }
            }
        }
    }
    Ok(())
}

/// Match entity IDs, types, and cached display names, including null-aware negatives.
pub(super) fn entity_filter(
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
pub(in crate::shotgun_api) fn valid_date(value: &str) -> bool {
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
pub(in crate::shotgun_api) fn valid_datetime(value: &str) -> bool {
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
                return Err(super::super::fault::invalid_date(value));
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

/// Split a reference clock into its wall time and the modifier turning UTC into that time.
///
/// A clock normally is SQLite's `YYYY-MM-DD HH:MM:SS` UTC time. A REST read
/// with `local_timezone_offset` uses the local time followed by its offset
/// (`2024-03-31 04:00:00-08:00`), which SQLite reads as the same instant.
fn local_clock(clock: &str) -> (&str, Option<String>) {
    match clock.split_at_checked(19) {
        Some((wall, offset)) if !offset.is_empty() => {
            let hours = offset.split(':').next().unwrap_or("+0");
            (wall, Some(format!("{hours} hours")))
        }
        _ => (clock, None),
    }
}

/// Match UTC date or datetime ranges, including nulls in negative filters.
///
/// Calendar periods follow the clock's local time when it carries an offset.
pub(super) fn relative_date_filter(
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
            if count == 0 {
                // The source's zero-width window holds nothing, not even this instant.
                return Ok(SqlExpr::raw(
                    if matches!(
                        relation,
                        RelativeDateRelation::NotInLast | RelativeDateRelation::NotInNext
                    ) {
                        "1"
                    } else {
                        "0"
                    },
                ));
            }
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
            // Calendar days are the caller's local days when it named an offset.
            let (clock, shift) = local_clock(clock);
            let col = match shift {
                Some(shift) if is_datetime => {
                    let mut local = SqlExpr::wrap("date(", column.clone(), ", ");
                    local.push_param(SqlValue::Text(shift));
                    local.push_sql(")");
                    local
                }
                None if is_datetime => SqlExpr::wrap("date(", column.clone(), ")"),
                _ => column.clone(),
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
pub(super) fn jsonb_equal(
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
pub(super) fn jsonb_contains(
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
            (NumericKind::Footage, _) => match crate::shotgun_api::footage::filter_frames(value) {
                Some(crate::shotgun_api::footage::Frames::Count(frames)) => {
                    SqlValue::Integer(frames)
                }
                Some(crate::shotgun_api::footage::Frames::Overflow)
                | Some(crate::shotgun_api::footage::Frames::Blank) => {
                    return Err(super::validate::crud_error(entity_name));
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
                SqlValue::Real(crate::shotgun_api::decimal::round(value, data_type)?)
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

/// Match Versions linked to active CutItems belonging to the requested Cut.
pub(super) fn cut_shot_versions_filter(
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
pub(super) fn latest_preset_filter(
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

#[cfg(test)]
mod tests {
    //! Check faults produced by filter builders.

    use super::*;

    /// Keep builder-side image and UUID operand failures structured like validation.
    #[test]
    fn image_and_uuid_operand_faults_are_structured() {
        let Err(ReadError::Structured(image)) = image_filter(
            "Asset",
            "image",
            ParsedRelation::Known(Relation::Is),
            &[json!("not null")],
            SqlExpr::raw("image"),
        ) else {
            panic!("expected structured image fault");
        };
        assert_eq!(
            image.summary.as_deref(),
            Some(
                "API read() 'is' 'relation' expects a nil value for 'image' data type: [\"not null\"]"
            )
        );
        for (relation, values, title) in [
            (
                Relation::Is,
                vec![],
                "API read() 'is' 'relation' expects a 1-element array: []",
            ),
            (
                Relation::In,
                vec![],
                "API read() 'in' 'relation' expects at least a 1-element array: []",
            ),
        ] {
            let Err(ReadError::Structured(error)) = uuid_filter(
                "EventLogEntry",
                "EventLogEntry",
                "session_uuid",
                ParsedRelation::Known(relation),
                &values,
                SqlExpr::raw("session_uuid"),
            ) else {
                panic!("expected structured UUID arity fault");
            };
            assert_eq!(error.summary.as_deref(), Some(title));
        }
    }

    /// Keep compiled UUID and link SQL failures in the CRUD REST envelope.
    #[test]
    fn compiled_query_failures_are_structured() {
        for relation in [Relation::Is, Relation::In] {
            let Err(ReadError::Structured(error)) = uuid_filter(
                "EventLogEntry",
                "EventLogEntry",
                "session_uuid",
                ParsedRelation::Known(relation),
                &[Value::String("not-a-uuid".into())],
                SqlExpr::raw("session_uuid"),
            ) else {
                panic!("expected structured UUID fault");
            };
            assert_eq!(
                error.summary.as_deref(),
                Some(
                    "Please check your filters for possible invalid value, invalid input syntax for type uuid: \"not-a-uuid\". -- Read failed for entity type [EventLogEntry]"
                )
            );
            assert!(matches!(
                error.kind,
                crate::shotgun_api::fault::FaultKind::Crud
            ));
        }
        let link = LinkContext {
            root: "Asset",
            owner: "Asset",
            alias: "a",
            path: "project",
        };
        let ReadError::Structured(error) = link.read_failed() else {
            panic!("expected structured link fault");
        };
        assert_eq!(
            error.summary.as_deref(),
            Some("Read failed for entity type [Asset]")
        );
        assert!(matches!(
            error.kind,
            crate::shotgun_api::fault::FaultKind::Crud
        ));
    }

    /// Keep compiled scalar type faults usable by both transports.
    #[test]
    fn invalid_scalar_value_has_structured_title() {
        let error = invalid_value(
            "Asset",
            "project.Project.name",
            "String, NilClass",
            &json!(123),
        );
        let ReadError::Structured(fault) = error else {
            panic!("expected a structured fault");
        };
        assert_eq!(
            fault.message,
            "API read() Asset.name expected [String, NilClass] data type(s) but got Integer:\n123"
        );
        assert_eq!(
            fault.summary.as_deref(),
            Some(
                "API read() Asset.name expected [String, NilClass] data type(s) but got Integer: 123"
            )
        );
    }

    /// Keep reference details when a single-link filter receives a string.
    #[test]
    fn invalid_link_value_has_reference_title() {
        let error = validate_entity_values(
            &Schema::default(),
            "Task",
            "entity",
            EntityRelation::Is,
            &[json!("x")],
            false,
        )
        .unwrap_err();
        let ReadError::Structured(fault) = error else {
            panic!("expected a structured fault");
        };
        assert_eq!(
            fault.summary.as_deref(),
            Some(
                "API read() Task.entity expected [Hash,\n ActiveSupport::HashWithIndifferentAccess,\n ActionDispatch::Http::Parameters,\n ActionDispatch::Http::ParamsHashWithIndifferentAccess,\n NilClass] data type(s) but got String: \"x\""
            )
        );
        assert_eq!(
            fault.message,
            "API read() Task.entity expected [Hash,\n ActiveSupport::HashWithIndifferentAccess,\n ActionDispatch::Http::Parameters,\n ActionDispatch::Http::ParamsHashWithIndifferentAccess,\n NilClass] data type(s) but got String:\n\"x\""
        );
    }

    /// Keep a link-name type fault structured even when compiling directly.
    #[test]
    fn invalid_link_name_has_structured_title() {
        let error = validate_entity_values(
            &Schema::default(),
            "Task",
            "entity",
            EntityRelation::NameContains,
            &[json!(42)],
            false,
        )
        .unwrap_err();
        let ReadError::Structured(fault) = error else {
            panic!("expected a structured fault");
        };
        assert_eq!(
            fault.message,
            "API read() Task.entity expected [String] data type(s) but got Integer:\n42"
        );
        assert_eq!(
            fault.summary.as_deref(),
            Some("API read() Task.entity expected [String] data type(s) but got Integer: 42")
        );
    }

    /// Keep reference REST details for unsupported addressing relations.
    #[test]
    fn addressing_relation_fault_has_reference_source() {
        let valid = [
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
        let values = [serde_json::json!({"type": "Group", "id": -1})];
        let ReadError::Structured(fault) = unsupported_relation(
            "Note",
            "addressings_to",
            "multi_entity",
            &valid,
            ParsedRelation::Known(Relation::Contains),
            &values,
        ) else {
            panic!("expected a structured fault");
        };
        assert_eq!(
            fault.summary.as_deref(),
            Some(
                "API read() Note.addressings_to's 'multi_entity' data type doesn't support 'contains' 'relation'"
            )
        );
        assert_eq!(fault.field.as_deref(), Some("Note.addressings_to"));
        assert_eq!(
            fault.detail.as_deref(),
            Some(
                " data type doesn't support 'contains' 'relation'. Value: {\"path\" => \"addressings_to\", \"relation\" => \"contains\", \"values\" => [{\"type\" => \"Group\", \"id\" => -1}]} Valid relations: [\"is\", \"is_not\", \"name_contains\", \"name_not_contains\", \"name_is\", \"type_is\", \"type_is_not\", \"in\", \"not_in\"]"
            )
        );
    }
}
