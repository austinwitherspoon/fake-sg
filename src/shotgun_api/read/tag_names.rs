//! Turn JSON-RPC filters on the legacy `tag_list` field into filters on `tags`.
//!
//! With the `enable_tag_list_translation` preference on, the source rewrites the
//! filters of `read` and `summarize` requests before it checks anything else, so
//! later faults echo the rewritten request. Every `tag_list` in a path becomes
//! `tags`, and tag names become the active Tags they name. REST requests and
//! text searches are never rewritten; to them `tag_list` is an unknown field.

use rusqlite::{Connection, params_from_iter};
use serde_json::{Map, Value, json};

use super::{ReadResult, fault, has_retired_table};
use crate::{
    preferences::SitePreferences,
    schema::{self, Schema},
    shotgun_api::ruby,
};

/// Relations that compare names, whose values the source leaves as text.
const NAME_RELATIONS: [&str; 3] = ["name_is", "name_contains", "name_not_contains"];

/// Rewrite the `tag_list` conditions of a JSON-RPC request's filters.
///
/// Returns `None` when there is nothing to rewrite, including when the
/// preference is off. Faults when a condition's values aren't tag names.
pub(in crate::shotgun_api) fn translate_filters(
    schema: &Schema,
    connection: &Connection,
    prefs: &SitePreferences,
    params: Option<&Value>,
) -> ReadResult<Option<Value>> {
    let Some(params) = params else {
        return Ok(None);
    };
    if !prefs.enable_tag_list_translation() || !params.get("filters").is_some_and(names_tag_list) {
        return Ok(None);
    }
    let mut params = params.clone();
    if let Some(filters) = params.get_mut("filters") {
        translate_node(schema, connection, filters)?;
    }
    Ok(Some(params))
}

/// Tell whether a filter path goes through a field called `tag_list`.
fn is_tag_list_path(path: &str) -> bool {
    path.split('.').any(|part| part == "tag_list")
}

/// Tell whether any condition below a filter node uses `tag_list`.
fn names_tag_list(node: &Value) -> bool {
    match node {
        Value::Array(nodes) => nodes.iter().any(names_tag_list),
        Value::Object(object) => match object.get("path") {
            Some(path) => path.as_str().is_some_and(is_tag_list_path),
            None => object.get("conditions").is_some_and(names_tag_list),
        },
        _ => false,
    }
}

/// Rewrite every `tag_list` condition below a filter node, in order.
fn translate_node(schema: &Schema, connection: &Connection, node: &mut Value) -> ReadResult<()> {
    match node {
        Value::Array(nodes) => {
            for node in nodes {
                translate_node(schema, connection, node)?;
            }
        }
        Value::Object(object) if object.contains_key("path") => {
            translate_condition(schema, connection, object)?;
        }
        Value::Object(object) => {
            if let Some(conditions) = object.get_mut("conditions") {
                translate_node(schema, connection, conditions)?;
            }
        }
        _ => {}
    }
    Ok(())
}

/// Rewrite one condition's path and, unless it compares names, its values.
fn translate_condition(
    schema: &Schema,
    connection: &Connection,
    condition: &mut Map<String, Value>,
) -> ReadResult<()> {
    let Some(path) = condition
        .get("path")
        .and_then(Value::as_str)
        .filter(|path| is_tag_list_path(path))
    else {
        return Ok(());
    };
    let path = path
        .split('.')
        .map(|part| if part == "tag_list" { "tags" } else { part })
        .collect::<Vec<_>>()
        .join(".");
    let compares_names = condition
        .get("relation")
        .and_then(Value::as_str)
        .is_some_and(|relation| NAME_RELATIONS.contains(&relation));
    if !compares_names {
        let tags = tag_links(schema, connection, condition.get("values"))?;
        if let Some(tags) = tags {
            condition.insert("values".into(), Value::Array(tags));
        }
    }
    condition.insert("path".into(), json!(path));
    Ok(())
}

/// Turn a condition's tag names into links to the active Tags with those names.
///
/// Names are trimmed and match in any case; unknown ones are dropped. Returns
/// `None` for a single null, which keeps asking for records without tags.
fn tag_links(
    schema: &Schema,
    connection: &Connection,
    values: Option<&Value>,
) -> ReadResult<Option<Vec<Value>>> {
    let not_names = || fault("Uncaught exception! Name List must be a string or array of strings");
    let missing_method = |method: &str, value: &Value| {
        fault(format!(
            "Uncaught exception! undefined method '{method}' for {}",
            ruby::receiver(value)
        ))
    };
    let values = match values {
        None | Some(Value::Null) => return Err(missing_method("count", &Value::Null)),
        Some(value @ Value::Bool(false)) => return Err(missing_method("count", value)),
        Some(Value::Array(values)) => values.as_slice(),
        // The source sees an empty string or hash as an empty list.
        Some(Value::String(text)) if text.is_empty() => &[],
        Some(Value::Object(object)) if object.is_empty() => &[],
        Some(Value::Object(_)) => return Err(not_names()),
        Some(value) => return Err(missing_method("each", value)),
    };
    if matches!(values, [Value::Null]) {
        return Ok(None);
    }
    let names = values
        .iter()
        .map(|value| value.as_str().map(|name| name.trim().to_owned()))
        .collect::<Option<Vec<String>>>()
        .ok_or_else(not_names)?;
    let Some(column) = schema
        .entities
        .get("Tag")
        .and_then(|tag| tag.fields.get("name"))
        .and_then(|field| field.storage.scalar_column())
        .map(schema::quote)
        .filter(|_| !names.is_empty())
    else {
        return Ok(Some(Vec::new()));
    };
    let active = if has_retired_table(connection)? {
        " AND NOT EXISTS (SELECT 1 FROM _fake_sg_retired_entities r \
         WHERE r.entity_type = 'Tag' AND r.entity_id = t.id)"
    } else {
        ""
    };
    let matches = vec![format!("fake_sg_lower(t.{column}) = fake_sg_lower(?)"); names.len()];
    let tags = connection
        .prepare(&format!(
            "SELECT t.id, t.{column} FROM \"Tag\" t WHERE ({}){active} ORDER BY t.id",
            matches.join(" OR ")
        ))?
        .query_map(params_from_iter(&names), |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
        })?
        .map(|row| row.map(|(id, name)| json!({"type": "Tag", "id": id, "name": name})))
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(Some(tags))
}
