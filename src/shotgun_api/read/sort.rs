//! Order read results like Shotgun: text collation keys, sort expressions, and null-last
//! comparisons.

use rusqlite::types::Value as SqlValue;
use serde_json::Value;

use super::{
    ReadResult, SortDirection, SqlExpr, connection_visibility, display_column, entity_columns,
    multi_route, route_source, validate,
};
use crate::schema::{self, Entity, FieldType, Schema};
use crate::shotgun_api::derived::scalar_sql;

/// Lowercase text the way Shotgun's PostgreSQL `LOWER()` does.
pub(super) fn shotgun_lower(value: &str) -> String {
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
pub(in crate::shotgun_api) fn text_sort_key(value: &str) -> Vec<u8> {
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

/// Build the value one sort entry orders by, or `None` when Shotgun ignores it.
///
/// Shotgun ignores unknown fields and paths that don't resolve through
/// single-entity links to allowed types, fails a query whose sort path hops
/// through a multi-entity field, orders entity fields by the linked entity's
/// display name, and orders multi-entity fields by the minimum (ascending) or
/// maximum (descending) active linked display name. Text compares
/// case-insensitively, like the source's database collation.
#[allow(clippy::too_many_arguments)]
pub(super) fn sort_expression(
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
            // Shotgun ignores sorts on URL template fields.
            FieldType::UrlTemplate(_) => Ok(None),
            FieldType::Timecode(_) => Ok(Some(SqlExpr::raw(format!(
                "CAST({} AS INTEGER)",
                scalar_sql(schema, entity_name, entity, name, alias)?
            )))),
            FieldType::Text(_)
            | FieldType::List(_)
            | FieldType::StatusList(_)
            | FieldType::EntityType(_) => Ok(Some(SqlExpr::raw(format!(
                "fake_sg_sort_key({})",
                scalar_sql(schema, entity_name, entity, name, alias)?
            )))),
            _ => Ok(Some(SqlExpr::raw(scalar_sql(
                schema,
                entity_name,
                entity,
                name,
                alias,
            )?))),
        };
    };
    let Some((target_name, rest)) = rest.split_once('.') else {
        return Ok(None);
    };
    let allowed = match &link.data_type {
        FieldType::Entity(metadata) => metadata.allowed_types()?,
        FieldType::MultiEntity(_) => return Err(validate::crud_error(entity_name)),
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
pub(super) fn json_to_sort_sql_value(value: &Value) -> SqlValue {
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
pub(super) fn compare_sort_values(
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
