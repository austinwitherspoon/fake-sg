//! Decode stored SQLite values into the field values Shotgun returns, including display names and
//! multi-entity links.

use rusqlite::{Connection, OptionalExtension, types::Value as SqlValue};
use serde_json::{Value, json};

use super::{
    ReadResult, connection_visibility, display_column, fault, multi_route, route_source,
    scalar_column,
};
use crate::{
    preferences::SitePreferences,
    schema::{self, Entity, Field, FieldType, Schema},
};

/// A requested output field bound to its exact column index(es) in the `SELECT` row.
pub(super) enum Projection<'a> {
    Scalar {
        name: &'a str,
        column_index: usize,
    },
    Dotted {
        name: &'a str,
        owner: &'a str,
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
    /// A URL template filled from the record's own fields on every read.
    UrlTemplate {
        name: &'a str,
        metadata: &'a crate::schema::UrlTemplateMetadata,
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
    /// An `image` shown from another record, or `image_source_entity`.
    Image {
        name: &'a str,
    },
}

/// Look up an entity's cached display name for links.
///
/// Returns `None` if the referenced row is missing and an empty string when
/// the row exists but its cached display name is null (an empty Reply, a
/// custom non-project entity), as the source names such links.
pub(in crate::shotgun_api) fn lookup_display_name(
    schema: &Schema,
    database: &Connection,
    kind: &str,
    id: i64,
) -> ReadResult<Option<String>> {
    Ok(stored_display_name(schema, database, kind, id)?.map(Option::unwrap_or_default))
}

/// Read an entity's stored cached display name without the link fallback.
///
/// The outer `None` means the referenced row is missing; the inner `None`
/// means the row exists with a null display name. Summaries use this to
/// group such records under a null value, as the source does.
pub(in crate::shotgun_api) fn stored_display_name(
    schema: &Schema,
    database: &Connection,
    kind: &str,
    id: i64,
) -> ReadResult<Option<Option<String>>> {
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
                    .optional()?
                    .map(Some));
            }
        }
        return Ok(None);
    }
    let column = schema::quote(display_column(schema, kind)?);
    Ok(database
        .query_row(
            &format!("SELECT {column} FROM {} WHERE id = ?1", schema::quote(kind)),
            [id],
            |row| row.get(0),
        )
        .optional()?)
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
pub(in crate::shotgun_api) fn multi_values(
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
        // Open Notes also carry when and with what subject they were written.
        if name == "open_notes" {
            for (key, value) in note_details(schema, database, id)? {
                link.insert(key.to_owned(), value);
            }
        }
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

/// Read the `created_at` and `subject` that `open_notes` links include.
fn note_details(
    schema: &Schema,
    database: &Connection,
    id: i64,
) -> ReadResult<[(&'static str, Value); 2]> {
    let note = schema
        .entities
        .get("Note")
        .ok_or_else(|| fault("Note schema is unavailable"))?;
    let (created_at, subject): (Option<String>, Option<String>) = database.query_row(
        &format!(
            "SELECT strftime('%Y-%m-%d %H:%M:%S UTC', {}), {} FROM \"Note\" WHERE id = ?1",
            schema::quote(scalar_column(note, "created_at")?),
            schema::quote(scalar_column(note, "subject")?),
        ),
        [id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    Ok([
        ("created_at", json!(created_at)),
        ("subject", json!(subject)),
    ])
}

/// Return a script key as the source reads it: empty when unset, otherwise a mask.
pub(super) fn script_key_mask(value: &SqlValue) -> Value {
    match value {
        SqlValue::Null => Value::String(String::new()),
        SqlValue::Text(text) if text.is_empty() => Value::String(String::new()),
        _ => Value::String("*******".to_owned()),
    }
}

/// Decode a SQLite scalar value according to its schema `FieldType`.
pub(in crate::shotgun_api) fn decode_scalar_value(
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
            Ok(crate::shotgun_api::footage::format_with(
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
            crate::shotgun_api::url::materialize(schema, database, parsed)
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
        (Some(FieldType::Text(_)), SqlValue::Text(value))
            if crate::shotgun_api::json_text::is_json_text_leaf(field_name) =>
        {
            crate::shotgun_api::json_text::decode(&value)
                .ok_or_else(|| fault(format!("Invalid stored JSON for {field_name:?}")))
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
