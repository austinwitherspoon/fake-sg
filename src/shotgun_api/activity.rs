//! Store and read Shotgun activity-stream updates.
//!
//! Eligible event-log entries create durable updates and links to the entity
//! streams that showed them when the update was created. Stream reads apply
//! retirement and paging rules, then add current entity details to each row.

use std::{collections::BTreeMap, path::Path};

use rusqlite::{Connection, OpenFlags, OptionalExtension, Transaction, params};
use serde_json::{Map, Value, json};

use crate::schema::{self, Schema};

use super::{
    event_log,
    identity::Claim,
    read::{self, ReadError, ReadResult, VisibilityMode},
};

/// Create the internal update and stream-link tables when they are first used.
fn ensure_tables(connection: &Connection) -> ReadResult<()> {
    connection.execute_batch(
        "CREATE TABLE IF NOT EXISTS _fake_sg_activity_updates (
            id INTEGER PRIMARY KEY,
            update_type TEXT NOT NULL,
            meta TEXT NOT NULL,
            created_at TEXT NOT NULL,
            primary_type TEXT NOT NULL,
            primary_id INTEGER NOT NULL,
            created_by_type TEXT,
            created_by_id INTEGER
        );
        CREATE TABLE IF NOT EXISTS _fake_sg_activity_links (
            update_id INTEGER NOT NULL,
            entity_type TEXT NOT NULL,
            entity_id INTEGER NOT NULL,
            PRIMARY KEY (update_id, entity_type, entity_id)
        );",
    )?;
    Ok(())
}

/// Record an activity update for an eligible event-log entry.
///
/// The event log is the only source of activity updates. Therefore sites or
/// callers that disable event logging do not create stream updates.
#[allow(clippy::too_many_arguments)]
pub(super) fn record_event(
    schema: &Schema,
    transaction: &Transaction<'_>,
    _event_id: i64,
    meta: &Value,
    created_at: &str,
    project_id: Option<i64>,
    actor: Option<(&str, i64)>,
) -> ReadResult<()> {
    let event_kind = meta.get("type").and_then(Value::as_str);
    let entity_type = meta.get("entity_type").and_then(Value::as_str);
    let entity_id = meta.get("entity_id").and_then(Value::as_i64);
    let Some((entity_type, entity_id)) = entity_type.zip(entity_id) else {
        return Ok(());
    };

    let (update_type, primary_type, primary_id, update_meta) = match event_kind {
        Some("new_entity") => {
            let Some(entity) = schema.entities.get(entity_type) else {
                return Ok(());
            };
            let js = entity.javascript_schema.as_ref();
            if entity_type != "Reply"
                && (js
                    .and_then(|value| value.get("quick_searchable"))
                    .and_then(Value::as_bool)
                    != Some(true)
                    || js
                        .and_then(|value| value.get("category"))
                        .and_then(Value::as_str)
                        == Some("restricted"))
            {
                return Ok(());
            }
            if entity_type == "Note"
                && scalar_text(
                    schema,
                    transaction,
                    entity_type,
                    entity_id,
                    "publish_status",
                )?
                .as_deref()
                    == Some("draft")
            {
                return Ok(());
            }
            if entity_type == "Reply" {
                let Some((note_type, note_id)) =
                    entity_reference(schema, transaction, entity_type, entity_id, "entity")?
                else {
                    return Ok(());
                };
                if note_type != "Note" {
                    return Ok(());
                }
                let mut reply_meta = meta.clone();
                if let Value::Object(object) = &mut reply_meta {
                    object.insert(
                        "content".to_owned(),
                        scalar_json(schema, transaction, entity_type, entity_id, "content")?,
                    );
                }
                ("create_reply", note_type, note_id, reply_meta)
            } else {
                ("create", entity_type.to_owned(), entity_id, meta.clone())
            }
        }
        Some("attribute_change") => {
            let attribute = meta.get("attribute_name").and_then(Value::as_str);
            let in_create = meta.get("in_create").and_then(Value::as_bool) == Some(true);
            if (matches!(entity_type, "Shot" | "Asset" | "Sequence")
                && attribute == Some("sg_status_list")
                && !in_create
                && meta.get("old_value") != meta.get("new_value"))
                || (entity_type == "Playlist" && attribute == Some("versions"))
            {
                ("update", entity_type.to_owned(), entity_id, meta.clone())
            } else {
                return Ok(());
            }
        }
        _ => return Ok(()),
    };

    let project_id = project_id.or(event_log::entity_project_id(
        schema,
        transaction,
        &primary_type,
        primary_id,
    )?);
    ensure_tables(transaction)?;
    let update_id = event_log::next_sequence_id(transaction, "ActivityStreamUpdate")?;
    let meta_json = serde_json::to_string(&update_meta)
        .map_err(|error| ReadError::Internal(Box::new(error)))?;
    let (actor_type, actor_id) = actor
        .map(|(kind, id)| (Some(kind), Some(id)))
        .unwrap_or((None, None));
    transaction.execute(
        "INSERT INTO _fake_sg_activity_updates \
         (id, update_type, meta, created_at, primary_type, primary_id, created_by_type, created_by_id) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        params![
            update_id,
            update_type,
            meta_json,
            created_at,
            primary_type,
            primary_id,
            actor_type,
            actor_id
        ],
    )?;

    let mut links = vec![(primary_type.clone(), primary_id)];
    if let Some(project_id) = project_id {
        links.push(("Project".to_owned(), project_id));
    }

    let fields: &[&str] = match primary_type.as_str() {
        "Note" => &["note_links", "tasks"],
        "Version" | "Task" | "PublishedFile" => &["entity"],
        _ => &[],
    };
    if !fields.is_empty()
        && let Some(record) = read_record(schema, transaction, &primary_type, primary_id, fields)?
    {
        for field in fields {
            if let Some(value) = record.get(*field) {
                collect_entity_refs(value, &mut links);
            }
        }
    }
    if update_type == "create"
        && matches!(entity_type, "Version" | "Task" | "PublishedFile")
        && actor_type == Some("HumanUser")
        && let Some(actor_id) = actor_id
    {
        links.push(("HumanUser".to_owned(), actor_id));
    }

    links.sort();
    links.dedup();
    for (linked_type, linked_id) in links {
        transaction.execute(
            "INSERT OR IGNORE INTO _fake_sg_activity_links (update_id, entity_type, entity_id) \
             VALUES (?1, ?2, ?3)",
            params![update_id, linked_type, linked_id],
        )?;
    }
    Ok(())
}

/// Add entity-stream links that could not be read until a new record was written.
pub(super) fn record_entity_links_after_create(
    schema: &Schema,
    transaction: &Transaction<'_>,
    entity_type: &str,
    entity_id: i64,
) -> ReadResult<()> {
    if !matches!(entity_type, "Version" | "Task" | "PublishedFile") {
        return Ok(());
    }
    let has_updates: bool = transaction.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='_fake_sg_activity_updates')",
        [],
        |row| row.get(0),
    )?;
    if !has_updates {
        return Ok(());
    }
    let Some(update_id) = transaction
        .query_row(
            "SELECT id FROM _fake_sg_activity_updates \
             WHERE update_type = 'create' AND primary_type = ?1 AND primary_id = ?2 \
             ORDER BY id DESC LIMIT 1",
            (entity_type, entity_id),
            |row| row.get::<_, i64>(0),
        )
        .optional()?
    else {
        return Ok(());
    };
    let Some(record) = read_record(schema, transaction, entity_type, entity_id, &["entity"])?
    else {
        return Ok(());
    };
    let mut links = Vec::new();
    if let Some(value) = record.get("entity") {
        collect_entity_refs(value, &mut links);
    }
    for (linked_type, linked_id) in links {
        transaction.execute(
            "INSERT OR IGNORE INTO _fake_sg_activity_links (update_id, entity_type, entity_id) \
             VALUES (?1, ?2, ?3)",
            params![update_id, linked_type, linked_id],
        )?;
    }
    Ok(())
}

/// Read a stored scalar as JSON, returning null when the field or value is absent.
fn scalar_json(
    schema: &Schema,
    connection: &Connection,
    entity_type: &str,
    id: i64,
    field_name: &str,
) -> ReadResult<Value> {
    let Some(column) = schema
        .entities
        .get(entity_type)
        .and_then(|entity| entity.fields.get(field_name))
        .and_then(|field| field.storage.scalar_column())
    else {
        return Ok(Value::Null);
    };
    let sql = format!(
        "SELECT {} FROM {} WHERE id = ?1",
        schema::quote(column),
        schema::quote(entity_type)
    );
    let value: Option<String> = connection
        .query_row(&sql, [id], |row| row.get(0))
        .optional()?
        .flatten();
    Ok(value
        .and_then(|text| {
            serde_json::from_str(&text)
                .ok()
                .or(Some(Value::String(text)))
        })
        .unwrap_or(Value::Null))
}

/// Read a stored scalar as text when its schema field has a scalar column.
fn scalar_text(
    schema: &Schema,
    connection: &Connection,
    entity_type: &str,
    id: i64,
    field_name: &str,
) -> ReadResult<Option<String>> {
    let Some(column) = schema
        .entities
        .get(entity_type)
        .and_then(|entity| entity.fields.get(field_name))
        .and_then(|field| field.storage.scalar_column())
    else {
        return Ok(None);
    };
    let sql = format!(
        "SELECT {} FROM {} WHERE id = ?1",
        schema::quote(column),
        schema::quote(entity_type)
    );
    Ok(connection
        .query_row(&sql, [id], |row| row.get::<_, Option<String>>(0))
        .optional()?
        .flatten())
}

/// Read a single or multiple entity reference stored by a single-entity field.
fn entity_reference(
    schema: &Schema,
    connection: &Connection,
    entity_type: &str,
    id: i64,
    field_name: &str,
) -> ReadResult<Option<(String, i64)>> {
    let Some((type_column, id_column)) = schema
        .entities
        .get(entity_type)
        .and_then(|entity| entity.fields.get(field_name))
        .and_then(|field| field.storage.entity_columns())
    else {
        return Ok(None);
    };
    let sql = format!(
        "SELECT {}, {} FROM {} WHERE id = ?1",
        schema::quote(type_column),
        schema::quote(id_column),
        schema::quote(entity_type)
    );
    let value = connection
        .query_row(&sql, [id], |row| {
            Ok((
                row.get::<_, Option<String>>(0)?,
                row.get::<_, Option<i64>>(1)?,
            ))
        })
        .optional()?;
    Ok(value.and_then(|(kind, target_id)| kind.zip(target_id)))
}

/// Read an entity with the requested fields using internal visibility.
fn read_record(
    schema: &Schema,
    connection: &Connection,
    entity_type: &str,
    id: i64,
    fields: &[&str],
) -> ReadResult<Option<Map<String, Value>>> {
    let rows = read::read_all(
        schema,
        connection,
        json!({
            "type": entity_type,
            "return_fields": fields,
            "filters": [{"path": "id", "relation": "is", "values": [id]}],
            "include_archived_projects": true,
            "_fake_sg_include_drafts": true
        }),
        VisibilityMode::Internal,
    )?;
    Ok(rows.into_iter().next())
}

/// Add entity references in a read result to an activity update's stream links.
fn collect_entity_refs(value: &Value, links: &mut Vec<(String, i64)>) {
    match value {
        Value::Array(values) => {
            for value in values {
                collect_entity_refs(value, links);
            }
        }
        Value::Object(object) => {
            if let (Some(kind), Some(id)) = (
                object.get("type").and_then(Value::as_str),
                object.get("id").and_then(Value::as_i64),
            ) {
                links.push((kind.to_owned(), id));
            }
        }
        _ => {}
    }
}

/// Build a JSON-RPC fault response and include the source's code when present.
fn fault_body(message: impl Into<String>, code: Option<u8>) -> Value {
    let mut body = json!({"exception": true, "message": message.into()});
    if let Some(code) = code {
        body["error_code"] = json!(code);
    }
    body
}

/// Handle `activity_stream` and return its complete JSON response body.
pub(super) fn activity_stream(
    schema: &Schema,
    path: &Path,
    params: Option<&Value>,
    claim: Option<&Claim>,
) -> ReadResult<Value> {
    let empty = Value::Object(Map::new());
    let params = params.unwrap_or(&empty);
    let Some(object) = params.as_object() else {
        return Ok(fault_body(
            "Uncaught exception! no implicit conversion of String into Integer",
            None,
        ));
    };
    if object.contains_key("min_id")
        && !object.get("min_id").is_some_and(Value::is_null)
        && object.contains_key("max_id")
        && !object.get("max_id").is_some_and(Value::is_null)
    {
        return Ok(fault_body(
            "min_id and max_id can not be both defined",
            Some(103),
        ));
    }
    let Some(entity_type) = object.get("type").and_then(Value::as_str) else {
        return Ok(fault_body("Invalid parameter: type", Some(103)));
    };
    if !schema.entities.contains_key(entity_type) {
        return Ok(fault_body("Invalid parameter: type", Some(103)));
    }
    let Some(entity_id) = parse_id(object.get("id")) else {
        return Ok(fault_body("Invalid parameter: id", Some(103)));
    };
    let limit = match parse_limit(object.get("limit")) {
        Ok(limit) => limit,
        Err(()) => {
            return Ok(fault_body(
                "Uncaught exception! Invalid parameter: page_size",
                None,
            ));
        }
    };
    let min_id = match parse_bound(object.get("min_id")) {
        Ok(value) => value,
        Err(()) => return Ok(fault_body("Invalid parameter: min_id", Some(103))),
    };
    let max_id = match parse_bound(object.get("max_id")) {
        Ok(value) => value,
        Err(()) => return Ok(fault_body("Invalid parameter: max_id", Some(103))),
    };
    if min_id.is_some_and(|id| id < 0) {
        return Ok(fault_body("Invalid parameter: min_id", Some(103)));
    }
    let requested = match requested_entity_fields(object.get("entity_fields")) {
        Ok(fields) => fields,
        Err(message) => return Ok(fault_body(message, None)),
    };

    let mut database = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let transaction = database.transaction()?;
    super::write::initialize_actor(schema, &transaction, claim)?;
    let exists = transaction.query_row(
        &format!(
            "SELECT EXISTS(SELECT 1 FROM {} WHERE id = ?1)",
            schema::quote(entity_type)
        ),
        [entity_id],
        |row| row.get::<_, bool>(0),
    )?;
    if !exists {
        return Ok(fault_body(
            "Uncaught exception! Entity does not exist or user does not have permission",
            None,
        ));
    }

    let has_activity_tables = transaction.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='_fake_sg_activity_updates')",
        [],
        |row| row.get::<_, bool>(0),
    )?;
    let global_max: i64 = if has_activity_tables {
        transaction.query_row(
            "SELECT COALESCE(MAX(id), 0) FROM _fake_sg_activity_updates",
            [],
            |row| row.get(0),
        )?
    } else {
        0
    };
    let mut updates = if has_activity_tables {
        stream_updates(schema, &transaction, entity_type, entity_id, min_id, max_id)?
    } else {
        Vec::new()
    };
    deduplicate_note_updates(&mut updates);
    let (latest_update_id, earliest_update_id) = if let Some(min_id) = min_id {
        updates.sort_by_key(|update| update.id);
        updates.truncate(limit);
        updates.reverse();
        let latest = if updates.len() == limit {
            updates.first().map_or(global_max, |update| update.id)
        } else {
            global_max
        };
        (latest, min_id.saturating_add(1).min(global_max))
    } else {
        updates.sort_by_key(|update| std::cmp::Reverse(update.id));
        if let Some(max_id) = max_id {
            updates.retain(|update| update.id < max_id);
        }
        updates.truncate(limit);
        let latest = max_id
            .map(|max_id| max_id.saturating_sub(1).min(global_max))
            .unwrap_or(global_max);
        let earliest = if updates.len() == limit {
            updates.last().map_or(0, |update| update.id)
        } else {
            0
        };
        (latest, earliest)
    };
    let results = updates
        .iter()
        .map(|update| format_update(schema, &transaction, update, &requested))
        .collect::<ReadResult<Vec<_>>>()?;
    let response = json!({
        "entity_type": entity_type,
        "entity_id": entity_id,
        "latest_update_id": latest_update_id,
        "earliest_update_id": earliest_update_id,
        "updates": results
    });
    transaction.commit()?;
    Ok(response)
}

/// Parse an integer ID or a decimal string, rejecting booleans and floats.
fn parse_id(value: Option<&Value>) -> Option<i64> {
    match value? {
        Value::Number(number) => number.as_i64(),
        Value::String(text) => text.parse().ok(),
        _ => None,
    }
}

/// Parse a stream limit, truncating floats as the source does.
fn parse_limit(value: Option<&Value>) -> Result<usize, ()> {
    let Some(value) = value else {
        return Ok(25);
    };
    let parsed = match value {
        Value::Null => return Ok(25),
        Value::Number(number) => number
            .as_i64()
            .or_else(|| number.as_f64().map(|n| n as i64)),
        Value::String(text) => text.parse().ok(),
        _ => None,
    }
    .ok_or(())?;
    if parsed < 0 {
        return Err(());
    }
    Ok(if parsed == 0 { 25 } else { parsed as usize })
}

/// Parse an optional paging bound from an integer or decimal string.
fn parse_bound(value: Option<&Value>) -> Result<Option<i64>, ()> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(value) => parse_id(Some(value)).map(Some).ok_or(()),
    }
}

/// Parse requested fields for each entity type from the activity request.
fn requested_entity_fields(
    value: Option<&Value>,
) -> Result<BTreeMap<String, Vec<String>>, &'static str> {
    let mut fields = BTreeMap::new();
    let Some(value) = value.filter(|value| !value.is_null()) else {
        return Ok(fields);
    };
    let Some(object) = value.as_object() else {
        if value.is_array() {
            return Ok(fields);
        }
        return Err("Uncaught exception! no implicit conversion of String into Integer");
    };
    for (entity_type, values) in object {
        let Some(values) = values.as_array() else {
            return Err("Uncaught exception! undefined method '[]' for nil");
        };
        let mut names = Vec::new();
        for value in values {
            let Some(name) = value.as_str() else {
                return Err("Uncaught exception! undefined method '[]' for nil");
            };
            names.push(name.to_owned());
        }
        fields.insert(entity_type.clone(), names);
    }
    Ok(fields)
}

/// Fetch one stream's updates inside the requested ID window.
fn stream_updates(
    schema: &Schema,
    connection: &Connection,
    entity_type: &str,
    entity_id: i64,
    min_id: Option<i64>,
    max_id: Option<i64>,
) -> ReadResult<Vec<StoredUpdate>> {
    let mut statement = connection.prepare(
        "SELECT u.id, u.update_type, u.meta, u.created_at, u.primary_type, u.primary_id, \
                u.created_by_type, u.created_by_id \
         FROM _fake_sg_activity_updates u \
         JOIN _fake_sg_activity_links l ON l.update_id = u.id \
         WHERE l.entity_type = ?1 AND l.entity_id = ?2",
    )?;
    let rows = statement.query_map(params![entity_type, entity_id], |row| {
        Ok(StoredUpdate {
            id: row.get(0)?,
            update_type: row.get(1)?,
            meta: row.get(2)?,
            created_at: row.get(3)?,
            primary_type: row.get(4)?,
            primary_id: row.get(5)?,
            created_by_type: row.get(6)?,
            created_by_id: row.get(7)?,
        })
    })?;
    let retired_table: bool = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='_fake_sg_retired_entities')",
        [],
        |row| row.get(0),
    )?;
    let mut updates = Vec::new();
    for row in rows {
        let update = row?;
        if min_id.is_some_and(|bound| update.id <= bound)
            || max_id.is_some_and(|bound| update.id >= bound)
        {
            continue;
        }
        if retired_table {
            let retired: bool = connection.query_row(
                "SELECT EXISTS(SELECT 1 FROM _fake_sg_retired_entities WHERE entity_type = ?1 AND entity_id = ?2)",
                params![update.primary_type, update.primary_id],
                |row| row.get(0),
            )?;
            if retired {
                continue;
            }
        }
        if !schema.entities.contains_key(&update.primary_type) {
            continue;
        }
        updates.push(update);
    }
    Ok(updates)
}

/// De-duplicate Note create updates, keeping only the newest in the current window.
fn deduplicate_note_updates(updates: &mut Vec<StoredUpdate>) {
    updates.sort_by_key(|update| std::cmp::Reverse(update.id));
    let mut seen_notes = std::collections::BTreeSet::new();
    updates.retain(|update| {
        if matches!(update.update_type.as_str(), "create" | "create_reply")
            && update.primary_type == "Note"
        {
            seen_notes.insert(update.primary_id)
        } else {
            true
        }
    });
}

/// The fields stored for an activity update before entity details are added.
struct StoredUpdate {
    id: i64,
    update_type: String,
    meta: String,
    created_at: String,
    primary_type: String,
    primary_id: i64,
    created_by_type: Option<String>,
    created_by_id: Option<i64>,
}

/// Expand one stored update into the public activity response shape.
fn format_update(
    schema: &Schema,
    connection: &Connection,
    update: &StoredUpdate,
    requested: &BTreeMap<String, Vec<String>>,
) -> ReadResult<Value> {
    let meta: Value =
        serde_json::from_str(&update.meta).map_err(|error| ReadError::Internal(Box::new(error)))?;
    let mut primary = json!({
        "type": update.primary_type,
        "id": update.primary_id,
        "name": event_log::entity_display_name(schema, connection, &update.primary_type, update.primary_id)?
    });
    let mut requested_fields = requested
        .get(&update.primary_type)
        .cloned()
        .unwrap_or_default();
    let has_status = schema
        .entities
        .get(&update.primary_type)
        .is_some_and(|entity| entity.fields.contains_key("sg_status_list"));
    if has_status {
        requested_fields.push("sg_status_list".to_owned());
    }
    if !requested_fields.is_empty()
        && let Some(record) = read_record(
            schema,
            connection,
            &update.primary_type,
            update.primary_id,
            &requested_fields
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>(),
        )?
    {
        if has_status {
            primary["status"] = record.get("sg_status_list").cloned().unwrap_or(Value::Null);
        }
        for field in requested.get(&update.primary_type).into_iter().flatten() {
            primary[field] = record.get(field).cloned().unwrap_or(Value::Null);
        }
    } else if has_status {
        primary["status"] = Value::Null;
    }
    let created_by = match (&update.created_by_type, update.created_by_id) {
        (Some(kind), Some(id)) => {
            let mut user = json!({
                "type": kind,
                "id": id,
                "name": event_log::entity_display_name(schema, connection, kind, id)?,
                "status": Value::Null,
                "image": Value::Null
            });
            if kind != "ApiUser"
                && schema
                    .entities
                    .get(kind)
                    .is_some_and(|entity| entity.fields.contains_key("sg_status_list"))
                && let Some(record) =
                    read_record(schema, connection, kind, id, &["sg_status_list"])?
            {
                user["status"] = record.get("sg_status_list").cloned().unwrap_or(Value::Null);
            }
            user
        }
        _ => Value::Null,
    };
    Ok(json!({
        "id": update.id,
        "update_type": update.update_type,
        "meta": meta,
        "created_at": update.created_at,
        "read": false,
        "primary_entity": primary,
        "created_by": created_by
    }))
}
