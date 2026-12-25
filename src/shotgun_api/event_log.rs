//! Automatically record Shotgun-compatible `EventLogEntry` rows for mutations.
//!
//! Real Shotgun servers create `EventLogEntry` records inside the same
//! transaction as entity creation, updates, retirement, revival, schema
//! modifications, and file/thumbnail uploads. This module builds and inserts
//! matching `EventLogEntry` rows (including `meta`, `description`, `entity`,
//! `project`, `user`, `session_uuid`, and reverse-field change events) while
//! silently skipping logging when the database schema does not include an
//! `EventLogEntry` table.

use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet};
use std::time::{SystemTime, UNIX_EPOCH};

use chrono::{DateTime, NaiveDate};
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde_json::{Map, Value, json};

use crate::schema::{self, Entity, Field, FieldType, Schema};

use super::read::ReadError;

pub(super) mod shares;
pub(super) mod urls;

thread_local! {
    /// Whether this thread's writes are being kept out of the event log.
    static QUIET: Cell<bool> = const { Cell::new(false) };
}

/// Run a write without logging it, for steps the source leaves out of its log.
pub(super) fn quietly<T>(write: impl FnOnce() -> Result<T, ReadError>) -> Result<T, ReadError> {
    /// Restores the previous setting even if the write panics.
    struct Restore(bool);
    impl Drop for Restore {
        /// Put back the setting that was active before the quiet write.
        fn drop(&mut self) {
            QUIET.set(self.0);
        }
    }
    let _restore = Restore(QUIET.replace(true));
    write()
}

/// SQLite temporary table holding the caller's optional `session_uuid`.
const SESSION_TABLE: &str = "_fake_sg_session";

/// Record the caller's optional `session_uuid` for the current SQLite connection.
///
/// The table is connection-local (`TEMP`) so every `EventLogEntry` emitted
/// during the request automatically inherits the caller's `session_uuid`
/// without threading it through every mutation helper.
pub(super) fn initialize_session(
    connection: &Connection,
    session_uuid: Option<&str>,
) -> Result<(), ReadError> {
    connection.execute_batch(&format!(
        "CREATE TEMP TABLE IF NOT EXISTS {SESSION_TABLE} (session_uuid TEXT);
         DELETE FROM {SESSION_TABLE};"
    ))?;
    if let Some(uuid) = session_uuid.filter(|value| !value.is_empty()) {
        connection.execute(
            &format!("INSERT INTO {SESSION_TABLE} (session_uuid) VALUES (?1)"),
            [uuid],
        )?;
    }
    Ok(())
}

/// Read the active request's `session_uuid`, if one was set via `set_session_uuid`.
fn current_session_uuid(connection: &Connection) -> Result<Option<String>, ReadError> {
    let exists: bool = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_temp_master WHERE type='table' AND name=?1)",
        [SESSION_TABLE],
        |row| row.get(0),
    )?;
    if !exists {
        return Ok(None);
    }
    Ok(connection
        .query_row(
            &format!("SELECT session_uuid FROM {SESSION_TABLE} LIMIT 1"),
            [],
            |row| row.get::<_, Option<String>>(0),
        )
        .optional()?
        .flatten())
}

/// Read the active caller `(entity_type, entity_id)` from `temp._fake_sg_actor`.
fn current_actor(connection: &Connection) -> Result<Option<(String, i64)>, ReadError> {
    let exists: bool = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_temp_master WHERE type='table' AND name='_fake_sg_actor')",
        [],
        |row| row.get(0),
    )?;
    if !exists {
        return Ok(None);
    }
    Ok(connection
        .query_row(
            "SELECT entity_type, entity_id FROM temp._fake_sg_actor LIMIT 1",
            [],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)),
        )
        .optional()?)
}

/// Read the account that signed in when the caller acts as someone else with `sudo_as_login`.
///
/// `write::initialize_actor` creates the table only for such callers.
fn sudo_actor(connection: &Connection) -> Result<Option<(String, i64)>, ReadError> {
    let exists: bool = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_temp_master WHERE type='table' AND name='_fake_sg_sudo_actor')",
        [],
        |row| row.get(0),
    )?;
    if !exists {
        return Ok(None);
    }
    Ok(connection
        .query_row(
            "SELECT entity_type, entity_id FROM temp._fake_sg_sudo_actor LIMIT 1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?)
}

/// Check whether `EventLogEntry` is enabled for the database and the current caller.
///
/// Returns `false` if the `EventLogEntry` table or required columns are absent,
/// if the active caller is an `ApiUser` whose `generate_event_log_entries`
/// checkbox is `false` (`0`), or during a [`quietly`] write.
pub(super) fn is_enabled(schema: &Schema, connection: &Connection) -> Result<bool, ReadError> {
    if QUIET.get() {
        return Ok(false);
    }
    let Some(entity) = schema.entities.get("EventLogEntry") else {
        return Ok(false);
    };
    if !entity.fields.contains_key("event_type")
        || !entity.fields.contains_key("attribute_name")
        || !entity.fields.contains_key("meta")
        || !entity.fields.contains_key("entity")
        || !entity.fields.contains_key("project")
        || !entity.fields.contains_key("user")
        || !entity.fields.contains_key("session_uuid")
    {
        return Ok(false);
    }
    let has_column: bool = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('EventLogEntry') WHERE name = 'event_type')",
        [],
        |row| row.get(0),
    )?;
    if !has_column {
        return Ok(false);
    }
    if let Some((actor_type, actor_id)) = current_actor(connection)?
        && actor_type == "ApiUser"
        && let Some(column) = schema
            .entities
            .get("ApiUser")
            .and_then(|api_user| api_user.fields.get("generate_event_log_entries"))
            .and_then(|field| field.storage.scalar_column())
    {
        let generate: Option<i64> = connection
            .query_row(
                &format!(
                    "SELECT {} FROM \"ApiUser\" WHERE id = ?1",
                    schema::quote(column)
                ),
                [actor_id],
                |row| row.get(0),
            )
            .optional()?
            .flatten();
        if generate == Some(0) {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Allocate the next monotonic ID for an entity table or synthetic sequence.
pub(super) fn next_sequence_id(
    transaction: &Transaction<'_>,
    name: &str,
) -> Result<i64, ReadError> {
    transaction.execute_batch(
        "CREATE TABLE IF NOT EXISTS _fake_sg_id_sequences (
            entity_type TEXT PRIMARY KEY, last_id INTEGER NOT NULL
        )",
    )?;
    let has_table: bool = transaction.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1)",
        [name],
        |row| row.get(0),
    )?;
    let max_existing: i64 = if has_table {
        transaction.query_row(
            &format!("SELECT COALESCE(MAX(id), 0) FROM {}", schema::quote(name)),
            [],
            |row| row.get(0),
        )?
    } else {
        0
    };
    transaction.execute(
        "INSERT OR IGNORE INTO _fake_sg_id_sequences (entity_type, last_id) VALUES (?1, ?2)",
        (name, max_existing),
    )?;
    transaction.execute(
        "UPDATE _fake_sg_id_sequences SET last_id = MAX(last_id, ?1) WHERE entity_type = ?2",
        (max_existing, name),
    )?;
    let previous: i64 = transaction.query_row(
        "SELECT last_id FROM _fake_sg_id_sequences WHERE entity_type = ?1",
        [name],
        |row| row.get(0),
    )?;
    let next = previous + 1;
    transaction.execute(
        "UPDATE _fake_sg_id_sequences SET last_id = ?1 WHERE entity_type = ?2",
        (next, name),
    )?;
    Ok(next)
}

/// Return the current UTC Unix timestamp in seconds.
fn now_unix_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_secs() as i64)
}

/// Format a UTC timestamp as Shotgun's `EventLogEntry.created_at` ISO-8601 string.
pub(super) fn now_iso_utc() -> String {
    DateTime::from_timestamp(now_unix_secs(), 0)
        .unwrap_or_default()
        .format("%Y-%m-%dT%H:%M:%SZ")
        .to_string()
}

/// Format a UTC Unix timestamp as Shotgun's `retirement_date` string (`YYYY-MM-DD HH:MM:SS UTC`).
pub(super) fn format_retirement_utc(timestamp_secs: i64) -> String {
    DateTime::from_timestamp(timestamp_secs, 0)
        .unwrap_or_default()
        .format("%Y-%m-%d %H:%M:%S UTC")
        .to_string()
}

/// Return the current UTC time formatted as `YYYY-MM-DD HH:MM:SS UTC`.
pub(super) fn now_retirement_utc() -> String {
    format_retirement_utc(now_unix_secs())
}

/// Read the human-readable display label for an entity type from its schema metadata.
///
/// Shotgun's events spell PlaylistShare without the space its label has.
fn entity_type_label(schema: &Schema, entity_type: &str) -> String {
    if entity_type == "PlaylistShare" {
        return entity_type.to_owned();
    }
    schema
        .entities
        .get(entity_type)
        .and_then(|entity| entity.official_schema.as_ref())
        .and_then(|official| official.get("name"))
        .and_then(|name| name.get("value"))
        .and_then(Value::as_str)
        .unwrap_or(entity_type)
        .to_owned()
}

/// Read the human-readable display label for a field from its schema metadata.
fn field_label(entity: Option<&Entity>, field_name: &str) -> String {
    let field = entity.and_then(|entity| entity.fields.get(field_name));
    field
        .and_then(Field::official_schema)
        .and_then(|official| official.get("name"))
        .and_then(|name| name.get("value"))
        .and_then(Value::as_str)
        .or_else(|| field.and_then(|field| field.display_name.as_deref()))
        .unwrap_or(match field_name {
            "tag_list" => "Tags",
            other => other,
        })
        .to_owned()
}

/// Read a record's display name for descriptions and entity references.
pub(super) fn entity_display_name(
    schema: &Schema,
    connection: &Connection,
    entity_type: &str,
    id: i64,
) -> Result<String, ReadError> {
    let Some(entity) = schema.entities.get(entity_type) else {
        return Ok(String::new());
    };
    let table = schema::quote(entity_type);
    for candidate in [
        "cached_display_name",
        "name",
        "code",
        "content",
        "subject",
        "filename",
        "description",
        "firstname",
    ] {
        let Some(column) = entity
            .fields
            .get(candidate)
            .and_then(|field| field.storage.scalar_column())
        else {
            continue;
        };
        let value: Option<String> = connection
            .query_row(
                &format!(
                    "SELECT {} FROM {table} WHERE id = ?1",
                    schema::quote(column)
                ),
                [id],
                |row| row.get::<_, Option<String>>(0),
            )
            .optional()?
            .flatten();
        if let Some(text) = value.filter(|text| !text.is_empty()) {
            return Ok(text);
        }
    }
    Ok(String::new())
}

/// Read the caller's display name for `EventLogEntry.description`.
fn actor_display_name(
    schema: &Schema,
    connection: &Connection,
    actor: Option<&(String, i64)>,
) -> Result<String, ReadError> {
    let Some((actor_type, actor_id)) = actor else {
        return Ok(String::new());
    };
    entity_display_name(schema, connection, actor_type, *actor_id)
}

/// Read the `project` ID linked to a record, returning `None` for `Project` itself.
pub(super) fn entity_project_id(
    schema: &Schema,
    connection: &Connection,
    entity_type: &str,
    id: i64,
) -> Result<Option<i64>, ReadError> {
    if entity_type == "Project" {
        return Ok(None);
    }
    let Some((_, id_col)) = schema
        .entities
        .get(entity_type)
        .and_then(|entity| entity.fields.get("project"))
        .and_then(|field| field.storage.entity_columns())
    else {
        return Ok(None);
    };
    let project_id = connection
        .query_row(
            &format!(
                "SELECT {} FROM {} WHERE id = ?1",
                schema::quote(id_col),
                schema::quote(entity_type)
            ),
            [id],
            |row| row.get::<_, Option<i64>>(0),
        )
        .optional()?
        .flatten();
    Ok(project_id)
}

/// Build the rich entity reference object stored inside `EventLogEntry.meta`.
pub(super) fn entity_ref_meta(
    schema: &Schema,
    connection: &Connection,
    entity_type: &str,
    id: i64,
) -> Result<Value, ReadError> {
    let name = entity_display_name(schema, connection, entity_type, id)?;
    let mut map = Map::new();
    map.insert("name".to_owned(), json!(name));
    map.insert("type".to_owned(), json!(entity_type));
    map.insert("id".to_owned(), json!(id));
    map.insert("valid".to_owned(), json!("valid"));
    if let Some(entity) = schema.entities.get(entity_type) {
        let table = schema::quote(entity_type);
        if let Some(col) = entity
            .fields
            .get("sg_status_list")
            .and_then(|field| field.storage.scalar_column())
            && let Some(status) = connection
                .query_row(
                    &format!("SELECT {} FROM {table} WHERE id = ?1", schema::quote(col)),
                    [id],
                    |row| row.get::<_, Option<String>>(0),
                )
                .optional()?
                .flatten()
        {
            map.insert("status".to_owned(), json!(status));
        }
        let stored_uuid = if let Some(col) = entity
            .fields
            .get("uuid")
            .and_then(|field| field.storage.scalar_column())
        {
            connection
                .query_row(
                    &format!("SELECT {} FROM {table} WHERE id = ?1", schema::quote(col)),
                    [id],
                    |row| row.get::<_, Option<String>>(0),
                )
                .optional()?
                .flatten()
        } else {
            None
        };
        if entity_type == "Note"
            && let Some(col) = entity
                .fields
                .get("client_note")
                .and_then(|field| field.storage.scalar_column())
        {
            let client_note: bool = connection
                .query_row(
                    &format!(
                        "SELECT COALESCE({}, 0) FROM {table} WHERE id = ?1",
                        schema::quote(col)
                    ),
                    [id],
                    |row| row.get(0),
                )
                .optional()?
                .unwrap_or(false);
            // Shotgun sends this as JSON text, not as an object.
            map.insert(
                "entity_state".to_owned(),
                json!(json!({"client_note": client_note}).to_string()),
            );
        }
        // Shotgun's Tags and uploaded files have no UUID.
        let lacks_uuid = entity_type == "Tag"
            || entity_type == "Attachment" && urls::is_uploaded_file(schema, connection, id)?;
        if !lacks_uuid {
            map.insert(
                "uuid".to_owned(),
                json!(stored_uuid.unwrap_or_else(|| super::write::generated_uuid(entity_type, id))),
            );
        }
    }
    Ok(Value::Object(map))
}

/// Insert one `EventLogEntry` row into SQLite and return its newly allocated ID.
#[allow(clippy::too_many_arguments)]
fn insert_event(
    schema: &Schema,
    transaction: &Transaction<'_>,
    event_type: &str,
    attribute_name: Option<&str>,
    description: &str,
    entity: Option<(&str, i64)>,
    project_id: Option<i64>,
    meta: &Value,
) -> Result<Option<i64>, ReadError> {
    if !is_enabled(schema, transaction)? {
        return Ok(None);
    }
    let id = next_sequence_id(transaction, "EventLogEntry")?;
    let created_at = now_iso_utc();
    let actor = current_actor(transaction)?;
    let session_uuid = current_session_uuid(transaction)?;
    let (entity_type, entity_id) = match entity {
        Some((kind, eid)) => (Some(kind), Some(eid)),
        None => (None, None),
    };
    let (project_type, project_id_val) = match project_id {
        Some(pid) => (Some("Project"), Some(pid)),
        None => (None, None),
    };
    let (user_type, user_id) = match actor.as_ref() {
        Some((kind, uid)) => (Some(kind.as_str()), Some(*uid)),
        None => (None, None),
    };
    // Every event of a `sudo_as_login` request starts by naming who really signed in.
    let sudo_meta = match (sudo_actor(transaction)?, meta.as_object()) {
        (Some((kind, uid)), Some(meta)) => {
            let mut with_user = Map::new();
            with_user.insert(
                "sudo_actual_user".to_owned(),
                entity_ref_meta(schema, transaction, &kind, uid)?,
            );
            with_user.extend(meta.clone());
            Some(Value::Object(with_user))
        }
        _ => None,
    };
    let meta_json = serde_json::to_string(sudo_meta.as_ref().unwrap_or(meta))
        .map_err(|error| ReadError::Internal(Box::new(error)))?;
    transaction.execute(
        "INSERT INTO \"EventLogEntry\" \
         (\"id\", \"event_type\", \"attribute_name\", \"created_at\", \"description\", \
          \"entity__type\", \"entity__id\", \"project__type\", \"project__id\", \
          \"user__type\", \"user__id\", \"session_uuid\", \"meta\") \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
        params![
            id,
            event_type,
            attribute_name,
            created_at,
            description,
            entity_type,
            entity_id,
            project_type,
            project_id_val,
            user_type,
            user_id,
            session_uuid,
            meta_json,
        ],
    )?;
    let defer_new_entity = meta.get("type").and_then(Value::as_str) == Some("new_entity")
        && matches!(
            meta.get("entity_type").and_then(Value::as_str),
            Some("Note" | "Reply")
        );
    if !defer_new_entity {
        super::activity::record_event(
            schema,
            transaction,
            id,
            meta,
            &created_at,
            project_id,
            actor
                .as_ref()
                .map(|(kind, actor_id)| (kind.as_str(), *actor_id)),
        )?;
    }
    Ok(Some(id))
}

/// Record a Note or Reply activity after its create fields have been written.
///
/// Their final links and publish status are needed to determine which stream
/// receives the update, but the EventLogEntry itself is inserted first.
pub(super) fn record_deferred_entity_activity(
    schema: &Schema,
    transaction: &Transaction<'_>,
    event_id: i64,
) -> Result<(), ReadError> {
    let event = transaction
        .query_row(
            "SELECT meta, created_at, project__id, user__type, user__id \
             FROM \"EventLogEntry\" WHERE id = ?1",
            [event_id],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<i64>>(2)?,
                    row.get::<_, Option<String>>(3)?,
                    row.get::<_, Option<i64>>(4)?,
                ))
            },
        )
        .optional()?;
    let Some((meta, created_at, project_id, actor_type, actor_id)) = event else {
        return Ok(());
    };
    let meta: Value =
        serde_json::from_str(&meta).map_err(|error| ReadError::Internal(Box::new(error)))?;
    super::activity::record_event(
        schema,
        transaction,
        event_id,
        &meta,
        &created_at,
        project_id,
        actor_type.as_deref().zip(actor_id),
    )
}

/// Format a field value as it appears inside `EventLogEntry.description`.
fn format_display_value(field_name: &str, data_type: Option<&str>, value: &Value) -> String {
    match value {
        Value::Null => String::new(),
        Value::Bool(flag) => {
            if *flag {
                "x".to_owned()
            } else {
                " ".to_owned()
            }
        }
        Value::String(text) => {
            if data_type == Some("date")
                && let Ok(date) = NaiveDate::parse_from_str(text, "%Y-%m-%d")
            {
                return date.format("%b %d %y").to_string();
            }
            if field_name == "read_by_current_user" {
                return match text.as_str() {
                    "read" => "Read".to_owned(),
                    "unread" => "Unread".to_owned(),
                    _ => text.clone(),
                };
            }
            if matches!(
                field_name,
                "viewed_by_current_user" | "media_center_viewed_by_current_user"
            ) {
                return match text.as_str() {
                    "read" => "Viewed".to_owned(),
                    "unread" => "Unviewed".to_owned(),
                    _ => text.clone(),
                };
            }
            text.clone()
        }
        Value::Number(num) => {
            if data_type == Some("duration")
                && let Some(mins) = num.as_i64()
                && mins > 0
                && mins % 480 == 0
            {
                let days = mins / 480;
                return if days == 1 {
                    "1 day".to_owned()
                } else {
                    format!("{days} days")
                };
            }
            num.to_string()
        }
        Value::Object(map) => map
            .get("name")
            .or_else(|| map.get("display_name"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned(),
        Value::Array(items) => items
            .iter()
            .filter_map(|item| match item {
                Value::String(text) => Some(text.as_str()),
                Value::Object(map) => map.get("name").and_then(Value::as_str),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join(", "),
    }
}

/// Map a `FieldType` to Shotgun's `field_data_type` string used in `EventLogEntry.meta`.
pub(super) fn field_data_type_name(data_type: &FieldType) -> Option<&'static str> {
    Some(match data_type {
        FieldType::Checkbox(_) => "checkbox",
        FieldType::Color(_) => "color",
        FieldType::Currency(_) => "currency",
        FieldType::Date(_) => "date",
        FieldType::DateTime(_) => "date_time",
        FieldType::Duration(_) => "duration",
        FieldType::Entity(_) => "entity",
        FieldType::EntityType(_) => "entity_type",
        FieldType::Float(_) => "float",
        FieldType::Footage(_) => "footage",
        FieldType::Image(_) => "image",
        FieldType::List(_) => "list",
        FieldType::MultiEntity(_) | FieldType::Addressing(_) | FieldType::TagList(_) => {
            "multi_entity"
        }
        FieldType::Number(_) => "number",
        FieldType::Password(_) => "password",
        FieldType::Percent(_) => "percent",
        FieldType::Serializable(_) => "serializable",
        FieldType::StatusList(_) => "status_list",
        FieldType::Text(_) => "text",
        FieldType::Timecode(_) => "timecode",
        FieldType::Url(_) => "url",
        FieldType::Uuid(_) => "uuid",
        _ => return None,
    })
}

/// List the fields on `target_type` that mirror `owner_type.field_name`.
///
/// Usually there is one, named by the link field's own metadata. When that
/// says nothing, every target field that names the link as its inverse counts:
/// `Note.tasks` shows up in both `Task.notes` and `Task.open_notes`.
fn resolve_reverse_fields(
    schema: &Schema,
    owner_type: &str,
    field_name: &str,
    target_type: &str,
) -> Vec<String> {
    let Some(field) = schema
        .entities
        .get(owner_type)
        .and_then(|entity| entity.fields.get(field_name))
    else {
        return Vec::new();
    };
    if field
        .javascript_schema()
        .and_then(|metadata| metadata.get("fake_sg_synthetic"))
        .and_then(Value::as_bool)
        == Some(true)
    {
        return Vec::new();
    }
    let Some(target_entity) = schema.entities.get(target_type) else {
        return Vec::new();
    };
    // 1. Explicit polymorphic `reverse_fields` mapping on single-entity fields.
    if let FieldType::Entity(meta) = &field.data_type
        && let Ok(Some(reverse_map)) = meta.javascript_reverse_fields()
        && let Some(rev) = reverse_map.get(target_type).and_then(Value::as_str)
        && target_entity.fields.contains_key(rev)
    {
        return vec![rev.to_owned()];
    }
    // 2. Inverse association metadata on entity or multi-entity fields.
    let inverses = match &field.data_type {
        FieldType::Entity(meta) => meta.javascript_inverse_associations().ok().flatten(),
        FieldType::MultiEntity(meta) => meta.javascript_inverse_associations().ok().flatten(),
        FieldType::Addressing(meta) => meta.javascript_inverse_associations().ok().flatten(),
        FieldType::TagList(meta) => meta.javascript_inverse_associations().ok().flatten(),
        _ => None,
    };
    if let Some(inverses) = inverses {
        for candidate in inverses {
            let rev_name = candidate
                .split_once('.')
                .and_then(|(prefix, name)| (prefix == target_type).then_some(name))
                .unwrap_or(candidate);
            if target_entity.fields.contains_key(rev_name) {
                return vec![rev_name.to_owned()];
            }
        }
    }
    // 3. Target fields that name this link as their inverse.
    let inverse = format!("{owner_type}.{field_name}");
    target_entity
        .fields
        .iter()
        .filter(|(_, field)| {
            matches!(&field.data_type, FieldType::MultiEntity(meta)
                if meta.javascript_inverse_associations().ok().flatten()
                    .is_some_and(|names| names.contains(&inverse.as_str())))
        })
        .map(|(name, _)| name.clone())
        .collect()
}

/// Emit `Shotgun_{EntityType}_New` when a new entity record is created.
pub(super) fn log_entity_new(
    schema: &Schema,
    transaction: &Transaction<'_>,
    entity_type: &str,
    id: i64,
    project_id: Option<i64>,
) -> Result<Option<i64>, ReadError> {
    if entity_type == "EventLogEntry" || !is_enabled(schema, transaction)? {
        return Ok(None);
    }
    let actor = current_actor(transaction)?;
    let actor_name = actor_display_name(schema, transaction, actor.as_ref())?;
    let type_label = entity_type_label(schema, entity_type);
    let mut display = entity_display_name(schema, transaction, entity_type, id)?;
    // Shotgun complains about these types' missing names but leaves others' empty.
    if display.is_empty() && matches!(entity_type, "PublishedFile" | "Playlist" | "Contract") {
        display = "ERROR - No display_name".to_owned();
    }
    if display.is_empty() && entity_type == "Phase" {
        display = "Noname Phase".to_owned();
    }
    let description = format!("{actor_name} created new {type_label} {display}");
    let effective_project = if entity_type == "Project" {
        None
    } else {
        project_id
    };
    let meta = json!({
        "type": "new_entity",
        "entity_type": entity_type,
        "entity_id": id,
    });
    insert_event(
        schema,
        transaction,
        &format!("Shotgun_{entity_type}_New"),
        None,
        &description,
        Some((entity_type, id)),
        effective_project,
        &meta,
    )
}

/// Emit `Shotgun_{EntityType}_Change` for a scalar or single-entity attribute change.
///
/// For single-entity link changes whose field defines a reverse association on
/// the old or new target, also emits the corresponding reverse
/// `Shotgun_{TargetType}_Change` events linking back to this event via
/// `original_event_log_entry_id`.
#[allow(clippy::too_many_arguments)]
pub(super) fn log_attribute_change(
    schema: &Schema,
    transaction: &Transaction<'_>,
    entity_type: &str,
    id: i64,
    field_name: &str,
    field_data_type: Option<&str>,
    old_value: Value,
    new_value: Value,
    in_create: bool,
) -> Result<Option<i64>, ReadError> {
    log_attribute_change_with(
        schema,
        transaction,
        entity_type,
        id,
        field_name,
        field_data_type,
        old_value,
        new_value,
        in_create,
        false,
    )
}

/// Log one attribute change, or with `unchanged` also a value that did not change.
///
/// Shotgun logs every status list when a record is created, even one that
/// stays empty, so create events can need a `None` to `None` entry.
#[allow(clippy::too_many_arguments)]
fn log_attribute_change_with(
    schema: &Schema,
    transaction: &Transaction<'_>,
    entity_type: &str,
    id: i64,
    field_name: &str,
    field_data_type: Option<&str>,
    old_value: Value,
    new_value: Value,
    in_create: bool,
    unchanged: bool,
) -> Result<Option<i64>, ReadError> {
    if entity_type == "EventLogEntry"
        || old_value == new_value && !unchanged
        || !is_enabled(schema, transaction)?
    {
        return Ok(None);
    }
    let actor = current_actor(transaction)?;
    let actor_name = actor_display_name(schema, transaction, actor.as_ref())?;
    let entity = schema.entities.get(entity_type);
    let type_label = entity_type_label(schema, entity_type);
    let attr_label = field_label(entity, field_name);
    let entity_name = entity_display_name(schema, transaction, entity_type, id)?;
    let old_display = format_display_value(field_name, field_data_type, &old_value);
    let new_display = format_display_value(field_name, field_data_type, &new_value);
    let description = format!(
        "{actor_name} changed \"{attr_label}\" from \"{old_display}\" to \"{new_display}\" on {type_label} {entity_name}"
    );
    let project_id = entity_project_id(schema, transaction, entity_type, id)?;
    let mut meta = Map::new();
    meta.insert("type".to_owned(), json!("attribute_change"));
    meta.insert("attribute_name".to_owned(), json!(field_name));
    meta.insert("entity_type".to_owned(), json!(entity_type));
    meta.insert("entity_id".to_owned(), json!(id));
    if in_create {
        meta.insert("in_create".to_owned(), json!(true));
    }
    if let Some(dt) = field_data_type {
        meta.insert("field_data_type".to_owned(), json!(dt));
    }
    meta.insert("old_value".to_owned(), old_value.clone());
    meta.insert("new_value".to_owned(), new_value.clone());
    let primary_id = insert_event(
        schema,
        transaction,
        &format!("Shotgun_{entity_type}_Change"),
        Some(field_name),
        &description,
        Some((entity_type, id)),
        project_id,
        &Value::Object(meta),
    )?;
    // Emit reverse multi-entity change events for single-entity link fields.
    if field_data_type == Some("entity")
        && let Some(orig_id) = primary_id
    {
        let self_ref = entity_ref_meta(schema, transaction, entity_type, id)?;
        if let Some((old_type, old_id)) = extract_entity_ref(&old_value) {
            for rev_field in resolve_reverse_fields(schema, entity_type, field_name, old_type) {
                emit_reverse_multi_change(
                    schema,
                    transaction,
                    old_type,
                    old_id,
                    &rev_field,
                    &[],
                    std::slice::from_ref(&self_ref),
                    &format!("{entity_type}.{field_name}"),
                    orig_id,
                    in_create,
                    None,
                )?;
            }
        }
        if let Some((new_type, new_id)) = extract_entity_ref(&new_value) {
            for rev_field in resolve_reverse_fields(schema, entity_type, field_name, new_type) {
                emit_reverse_multi_change(
                    schema,
                    transaction,
                    new_type,
                    new_id,
                    &rev_field,
                    std::slice::from_ref(&self_ref),
                    &[],
                    &format!("{entity_type}.{field_name}"),
                    orig_id,
                    in_create,
                    None,
                )?;
            }
        }
    }
    Ok(primary_id)
}

/// Extract `(entity_type, id)` from a JSON entity reference object.
fn extract_entity_ref(value: &Value) -> Option<(&str, i64)> {
    let map = value.as_object()?;
    let kind = map.get("type")?.as_str()?;
    let id = map.get("id")?.as_i64()?;
    Some((kind, id))
}

/// Emit a reverse `Shotgun_{TargetType}_Change` event caused by a link change on another entity.
///
/// The source also counts it as a change of the target, whose `updated_at`
/// moves. Links that log no reverse event, such as `Note.note_links`, leave
/// their targets alone, and so do retired Connections.
#[allow(clippy::too_many_arguments)]
fn emit_reverse_multi_change(
    schema: &Schema,
    transaction: &Transaction<'_>,
    target_type: &str,
    target_id: i64,
    reverse_field: &str,
    added: &[Value],
    removed: &[Value],
    actual_attribute_changed: &str,
    original_event_log_entry_id: i64,
    in_create: bool,
    empty_change_summary: Option<&str>,
) -> Result<Option<i64>, ReadError> {
    if target_type == "EventLogEntry"
        || (added.is_empty() && removed.is_empty() && empty_change_summary.is_none())
    {
        return Ok(None);
    }
    let actor = current_actor(transaction)?;
    let actor_name = actor_display_name(schema, transaction, actor.as_ref())?;
    let target_entity = schema.entities.get(target_type);
    if let Some(target_entity) = target_entity
        && !actual_attribute_changed.ends_with(".retirement_date")
    {
        super::write::touch_updated_at(target_entity, transaction, target_type, target_id)?;
    }
    let attr_label = field_label(target_entity, reverse_field);
    let target_name = entity_display_name(schema, transaction, target_type, target_id)?;
    let summary = empty_change_summary
        .map(str::to_owned)
        .unwrap_or_else(|| format_added_removed_quoted(added, removed));
    let description = format!("{actor_name} changed \"{attr_label}\" on {target_name}: {summary}");
    // The other side of a reverse field is a plain link that changed from or to one record.
    let single = target_entity
        .and_then(|entity| entity.fields.get(reverse_field))
        .is_some_and(|field| matches!(field.data_type, FieldType::Entity(_)));
    // A record taken off its Project is still logged under that Project.
    let project_id = match removed {
        [project] if single && reverse_field == "project" => {
            extract_entity_ref(project).map(|(_, id)| id)
        }
        _ => entity_project_id(schema, transaction, target_type, target_id)?,
    };
    let mut meta = Map::new();
    meta.insert("type".to_owned(), json!("attribute_change"));
    meta.insert("attribute_name".to_owned(), json!(reverse_field));
    meta.insert("entity_type".to_owned(), json!(target_type));
    meta.insert("entity_id".to_owned(), json!(target_id));
    if in_create {
        meta.insert("in_create".to_owned(), json!(true));
    }
    meta.insert(
        "field_data_type".to_owned(),
        json!(if single { "entity" } else { "multi_entity" }),
    );
    let links = if single {
        [
            ("old_value", json!(removed.first())),
            ("new_value", json!(added.first())),
        ]
    } else {
        [
            ("added", Value::Array(added.to_vec())),
            ("removed", Value::Array(removed.to_vec())),
        ]
    };
    let cause = [
        (
            "original_event_log_entry_id",
            json!(original_event_log_entry_id),
        ),
        ("actual_attribute_changed", json!(actual_attribute_changed)),
    ];
    // The source orders these keys the other way round for plain links and a new record's links.
    let (first, last) = if in_create || single {
        (cause, links)
    } else {
        (links, cause)
    };
    for (key, value) in first.into_iter().chain(last) {
        meta.insert(key.to_owned(), value);
    }
    insert_event(
        schema,
        transaction,
        &format!("Shotgun_{target_type}_Change"),
        Some(reverse_field),
        &description,
        Some((target_type, target_id)),
        project_id,
        &Value::Object(meta),
    )
}

/// Format added/removed item names for reverse multi-entity change descriptions.
fn format_added_removed_quoted(added: &[Value], removed: &[Value]) -> String {
    let names = |items: &[Value]| {
        items
            .iter()
            .map(|item| {
                let name = item.get("name").and_then(Value::as_str).unwrap_or("");
                format!("\"{name}\"")
            })
            .collect::<Vec<_>>()
            .join(", ")
    };
    match (!added.is_empty(), !removed.is_empty()) {
        (true, false) => format!("added {}.", names(added)),
        (false, true) => format!("removed {}.", names(removed)),
        (true, true) => format!("added {}; removed {}.", names(added), names(removed)),
        (false, false) => String::new(),
    }
}

/// Format added/removed item names for primary multi-entity change descriptions.
///
/// The source sorts the names, and ends a list of removed names with a comma
/// and a space even when nothing follows it.
fn format_added_removed_plain(added: &[Value], removed: &[Value]) -> String {
    let names = |items: &[Value]| {
        let mut names: Vec<&str> = items
            .iter()
            .map(|item| item.get("name").and_then(Value::as_str).unwrap_or(""))
            .collect();
        names.sort_unstable();
        names.join(", ")
    };
    let mut summary = String::new();
    if !removed.is_empty() {
        summary.push_str(&format!("removed {}, ", names(removed)));
    }
    if !added.is_empty() {
        summary.push_str(&format!("added {}.", names(added)));
    }
    summary
}

/// Emit `Shotgun_{EntityType}_Change` for a multi-entity field diff and its reverse fields.
#[allow(clippy::too_many_arguments)]
pub(super) fn log_multi_entity_change(
    schema: &Schema,
    transaction: &Transaction<'_>,
    entity_type: &str,
    id: i64,
    field_name: &str,
    added_links: &[(String, i64)],
    removed_links: &[(String, i64)],
    in_create: bool,
) -> Result<Option<i64>, ReadError> {
    if entity_type == "EventLogEntry"
        || (added_links.is_empty() && removed_links.is_empty())
        || !is_enabled(schema, transaction)?
    {
        return Ok(None);
    }
    let mut added = Vec::with_capacity(added_links.len());
    for (target_type, target_id) in added_links {
        added.push(entity_ref_meta(
            schema,
            transaction,
            target_type,
            *target_id,
        )?);
    }
    let mut removed = Vec::with_capacity(removed_links.len());
    for (target_type, target_id) in removed_links {
        removed.push(entity_ref_meta(
            schema,
            transaction,
            target_type,
            *target_id,
        )?);
    }
    let actor = current_actor(transaction)?;
    let actor_name = actor_display_name(schema, transaction, actor.as_ref())?;
    let entity = schema.entities.get(entity_type);
    let type_label = entity_type_label(schema, entity_type);
    let attr_label = field_label(entity, field_name);
    let entity_name = entity_display_name(schema, transaction, entity_type, id)?;
    let summary = format_added_removed_plain(&added, &removed);
    let description =
        format!("{actor_name} changed \"{attr_label}\" on {type_label} {entity_name}: {summary}");
    let project_id = entity_project_id(schema, transaction, entity_type, id)?;
    let mut meta = Map::new();
    meta.insert("type".to_owned(), json!("attribute_change"));
    meta.insert("attribute_name".to_owned(), json!(field_name));
    meta.insert("entity_type".to_owned(), json!(entity_type));
    meta.insert("entity_id".to_owned(), json!(id));
    if in_create {
        meta.insert("in_create".to_owned(), json!(true));
    }
    meta.insert("field_data_type".to_owned(), json!("multi_entity"));
    meta.insert("added".to_owned(), Value::Array(added));
    meta.insert("removed".to_owned(), Value::Array(removed));
    let primary_id = insert_event(
        schema,
        transaction,
        &format!("Shotgun_{entity_type}_Change"),
        Some(field_name),
        &description,
        Some((entity_type, id)),
        project_id,
        &Value::Object(meta),
    )?;
    if let Some(orig_id) = primary_id {
        let self_ref = entity_ref_meta(schema, transaction, entity_type, id)?;
        let actual = format!("{entity_type}.{field_name}");
        // The source logs dropped links before new ones.
        for (target_type, target_id) in removed_links {
            for rev_field in resolve_reverse_fields(schema, entity_type, field_name, target_type) {
                emit_reverse_multi_change(
                    schema,
                    transaction,
                    target_type,
                    *target_id,
                    &rev_field,
                    &[],
                    std::slice::from_ref(&self_ref),
                    &actual,
                    orig_id,
                    in_create,
                    None,
                )?;
            }
        }
        for (target_type, target_id) in added_links {
            for rev_field in resolve_reverse_fields(schema, entity_type, field_name, target_type) {
                emit_reverse_multi_change(
                    schema,
                    transaction,
                    target_type,
                    *target_id,
                    &rev_field,
                    std::slice::from_ref(&self_ref),
                    &[],
                    &actual,
                    orig_id,
                    in_create,
                    None,
                )?;
            }
        }
    }
    Ok(primary_id)
}

/// Emit `Shotgun_Reading_Change` followed by `Shotgun_{EntityType}_Change` for read/viewed state.
pub(super) fn log_reading_change(
    schema: &Schema,
    transaction: &Transaction<'_>,
    entity_type: &str,
    id: i64,
    field_name: &str,
    old_state: &str,
    new_state: &str,
) -> Result<(), ReadError> {
    if old_state == new_state {
        return Ok(());
    }
    let project_id = entity_project_id(schema, transaction, entity_type, id)?;
    log_reading(
        schema,
        transaction,
        entity_type,
        id,
        field_name,
        new_state,
        project_id,
    )?;
    log_attribute_change(
        schema,
        transaction,
        entity_type,
        id,
        field_name,
        Some("list"),
        json!(old_state),
        json!(new_state),
        false,
    )?;
    Ok(())
}

/// Emit only `Shotgun_Reading_Change`, as when a record is read by being written.
///
/// Nothing is logged without a known caller, whose read state it would be.
/// `project_id` is passed in because a new record's Project isn't stored yet.
pub(super) fn log_reading(
    schema: &Schema,
    transaction: &Transaction<'_>,
    entity_type: &str,
    id: i64,
    field_name: &str,
    new_state: &str,
    project_id: Option<i64>,
) -> Result<(), ReadError> {
    let actor = current_actor(transaction)?;
    if actor.is_none() || !is_enabled(schema, transaction)? {
        return Ok(());
    }
    let actor_name = actor_display_name(schema, transaction, actor.as_ref())?;
    let reading_desc = format!("{actor_name} {new_state} {entity_type} {id}");
    let reading_meta = json!({
        "type": "attribute_change",
        "attribute_name": field_name,
        "old_value": null,
        "new_value": new_state,
    });
    insert_event(
        schema,
        transaction,
        "Shotgun_Reading_Change",
        Some(field_name),
        &reading_desc,
        Some((entity_type, id)),
        project_id,
        &reading_meta,
    )?;
    Ok(())
}

/// Log that new text on a Note made it unread, and that its writer has read it.
///
/// A Note that was already unread for the caller only logs that it was read.
pub(super) fn log_note_reread(
    schema: &Schema,
    transaction: &Transaction<'_>,
    note_id: i64,
    project_id: Option<i64>,
    was_read: bool,
) -> Result<(), ReadError> {
    let states: &[&str] = if was_read {
        &["unread", "read"]
    } else {
        &["read"]
    };
    for state in states {
        log_reading(
            schema,
            transaction,
            "Note",
            note_id,
            "read_by_current_user",
            state,
            project_id,
        )?;
    }
    Ok(())
}

/// Move the events a batch's requests logged as they ran ahead of the rest.
///
/// The source logs read states, and creates the EventLogEntry records in
/// `created`, while the requests run and logs everything else once they are
/// done, so those get the batch's first event IDs. Events whose IDs the request
/// chose, in `fixed`, never move. `start` is the last event before the batch.
/// Returns the new ID of every event that moved, by its old ID.
pub(super) fn order_batch_events(
    transaction: &Transaction<'_>,
    start: i64,
    created: &BTreeSet<i64>,
    fixed: &BTreeSet<i64>,
) -> Result<BTreeMap<i64, i64>, ReadError> {
    let events = transaction
        .prepare(
            "SELECT id, event_type = 'Shotgun_Reading_Change' FROM \"EventLogEntry\" \
             WHERE id > ?1 ORDER BY id",
        )?
        .query_map([start], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<Result<Vec<(i64, bool)>, _>>()?
        .into_iter()
        .filter(|(id, _)| !fixed.contains(id))
        .collect::<Vec<_>>();
    let (immediate, other): (Vec<_>, Vec<_>) = events
        .iter()
        .partition(|(id, reading)| *reading || created.contains(id));
    let moved: BTreeMap<i64, i64> = immediate
        .iter()
        .chain(&other)
        .zip(&events)
        .map(|((old, _), (new, _))| (*old, *new))
        .filter(|(old, new)| old != new)
        .collect();
    // Negative IDs keep the renumbered rows from colliding with each other.
    for (old, new) in &moved {
        transaction.execute(
            "UPDATE \"EventLogEntry\" SET id = -?2 WHERE id = ?1",
            (old, new),
        )?;
    }
    if moved.is_empty() {
        return Ok(moved);
    }
    transaction.execute("UPDATE \"EventLogEntry\" SET id = -id WHERE id < 0", [])?;
    let metas = transaction
        .prepare("SELECT id, meta FROM \"EventLogEntry\" WHERE id > ?1 AND meta IS NOT NULL")?
        .query_map([start], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<Result<Vec<(i64, String)>, _>>()?;
    for (id, meta) in metas {
        let mut meta: Value =
            serde_json::from_str(&meta).map_err(|error| ReadError::Internal(Box::new(error)))?;
        if let Some(original) = meta.get_mut("original_event_log_entry_id")
            && let Some(new) = original.as_i64().and_then(|old| moved.get(&old))
        {
            *original = json!(new);
            transaction.execute(
                "UPDATE \"EventLogEntry\" SET meta = ?1 WHERE id = ?2",
                (meta.to_string(), id),
            )?;
        }
    }
    Ok(moved)
}

/// Return the newest event's ID, or `None` when this database logs no events.
pub(super) fn latest_event(
    schema: &Schema,
    transaction: &Transaction<'_>,
) -> Result<Option<i64>, ReadError> {
    if !is_enabled(schema, transaction)? {
        return Ok(None);
    }
    Ok(Some(transaction.query_row(
        "SELECT COALESCE(MAX(id), 0) FROM \"EventLogEntry\"",
        [],
        |row| row.get(0),
    )?))
}

/// Log a rejected password for an existing person, as an event about and by them.
///
/// The caller must have recorded that person as the transaction's actor.
pub(super) fn log_failed_login(
    schema: &Schema,
    transaction: &Transaction<'_>,
    user_id: i64,
) -> Result<(), ReadError> {
    let name = entity_display_name(schema, transaction, "HumanUser", user_id)?;
    insert_event(
        schema,
        transaction,
        "Shotgun_User_FailedLogin",
        None,
        &format!("{name} Invalid password"),
        Some(("HumanUser", user_id)),
        None,
        &json!({"failure_type": "Invalid password"}),
    )?;
    Ok(())
}

/// Emit `Shotgun_User_PasswordChange` when a `HumanUser` password is updated.
pub(super) fn log_password_change(
    schema: &Schema,
    transaction: &Transaction<'_>,
    target_user_id: i64,
    target_login: &str,
) -> Result<(), ReadError> {
    if !is_enabled(schema, transaction)? {
        return Ok(());
    }
    let actor = current_actor(transaction)?;
    let entity = actor
        .as_ref()
        .map(|(kind, uid)| (kind.as_str(), *uid))
        .unwrap_or(("HumanUser", target_user_id));
    let description = format!("{target_login} changed password");
    let meta = json!({
        "change_reason": null,
        "old_password_strength": null,
        "user_id": target_user_id,
        "user_type": "HumanUser",
    });
    insert_event(
        schema,
        transaction,
        "Shotgun_User_PasswordChange",
        None,
        &description,
        Some(entity),
        None,
        &meta,
    )?;
    Ok(())
}

/// Emit `Shotgun_{EntityType}_Change` (`retirement_date`) and `Shotgun_{EntityType}_Retirement`.
pub(super) fn log_entity_retirement(
    schema: &Schema,
    transaction: &Transaction<'_>,
    entity_type: &str,
    id: i64,
    retirement_utc: &str,
) -> Result<(), ReadError> {
    log_retirement_date_change(
        schema,
        transaction,
        entity_type,
        id,
        None,
        Some(retirement_utc),
    )?;
    log_retirement_event(schema, transaction, entity_type, id, retirement_utc)
}

/// Emit the `Shotgun_{EntityType}_Change` event for a `retirement_date` change.
///
/// Retirement sets the date (`old_value` null) and revival clears it
/// (`new_value` null). Shotgun logs only this event, without a matching
/// Retirement or Revival event, for records that most cascades revive, and
/// logs it for a Project before the records the Project's change cascades to.
pub(super) fn log_retirement_date_change(
    schema: &Schema,
    transaction: &Transaction<'_>,
    entity_type: &str,
    id: i64,
    old_value: Option<&str>,
    new_value: Option<&str>,
) -> Result<(), ReadError> {
    if entity_type == "EventLogEntry" || !is_enabled(schema, transaction)? {
        return Ok(());
    }
    let actor = current_actor(transaction)?;
    let actor_name = actor_display_name(schema, transaction, actor.as_ref())?;
    let type_label = entity_type_label(schema, entity_type);
    let display_name = entity_display_name(schema, transaction, entity_type, id)?;
    let project_id = entity_project_id(schema, transaction, entity_type, id)?;
    let change_desc = format!(
        "{actor_name} changed \"Retirement Date\" from \"{}\" to \"{}\" on {type_label} {display_name}",
        old_value.unwrap_or(""),
        new_value.unwrap_or(""),
    );
    let change_meta = json!({
        "type": "attribute_change",
        "attribute_name": "retirement_date",
        "entity_type": entity_type,
        "entity_id": id,
        "old_value": old_value,
        "new_value": new_value,
    });
    insert_event(
        schema,
        transaction,
        &format!("Shotgun_{entity_type}_Change"),
        Some("retirement_date"),
        &change_desc,
        Some((entity_type, id)),
        project_id,
        &change_meta,
    )?;
    Ok(())
}

/// Emit only the `Shotgun_{EntityType}_Retirement` event that follows a retirement date change.
pub(super) fn log_retirement_event(
    schema: &Schema,
    transaction: &Transaction<'_>,
    entity_type: &str,
    id: i64,
    retirement_utc: &str,
) -> Result<(), ReadError> {
    if entity_type == "EventLogEntry" || !is_enabled(schema, transaction)? {
        return Ok(());
    }
    let actor = current_actor(transaction)?;
    let actor_name = actor_display_name(schema, transaction, actor.as_ref())?;
    let display_name = entity_display_name(schema, transaction, entity_type, id)?;
    let project_id = entity_project_id(schema, transaction, entity_type, id)?;
    let retire_desc = format!("{actor_name} retired {entity_type} \"{display_name}\"");
    let retire_meta = json!({
        "type": "entity_retirement",
        "class_name": entity_type,
        "display_name": display_name,
        "entity_type": entity_type,
        "entity_id": id,
        "id": id,
        "retirement_date": retirement_utc,
    });
    insert_event(
        schema,
        transaction,
        &format!("Shotgun_{entity_type}_Retirement"),
        None,
        &retire_desc,
        Some((entity_type, id)),
        project_id,
        &retire_meta,
    )?;
    Ok(())
}

/// Emit connection retirement events when a multi-entity link is removed while
/// `generate_events_on_join_model_deletion` is enabled.
///
/// Matches Shotgun's event sequence for exposed Connection entities:
/// 1. `Shotgun_{Join}_Change` on `retirement_date`
/// 2. Reverse `Shotgun_{Target}_Change` referencing `{Join}.retirement_date`
/// 3. Reverse `Shotgun_{Owner}_Change` referencing `{Join}.retirement_date`
/// 4. `Shotgun_{Join}_Retirement`
#[allow(clippy::too_many_arguments)]
pub(super) fn log_join_model_deletion(
    schema: &Schema,
    transaction: &Transaction<'_>,
    join_entity_type: &str,
    connection_id: i64,
    owner_type: &str,
    owner_id: i64,
    owner_field: &str,
    target_type: &str,
    target_id: i64,
    project_id: Option<i64>,
) -> Result<(), ReadError> {
    if join_entity_type == "EventLogEntry" || !is_enabled(schema, transaction)? {
        return Ok(());
    }
    let retirement_utc = now_retirement_utc();
    let actor = current_actor(transaction)?;
    let actor_name = actor_display_name(schema, transaction, actor.as_ref())?;
    let type_label = entity_type_label(schema, join_entity_type);
    let mut display_name =
        entity_display_name(schema, transaction, join_entity_type, connection_id)?;
    if display_name.is_empty() {
        let mut endpoints = [(owner_type, owner_id), (target_type, target_id)];
        endpoints.sort_by(|left, right| left.0.cmp(right.0).then(left.1.cmp(&right.1)));
        display_name = format!(
            "{} {} {} {}",
            endpoints[0].0, endpoints[0].1, endpoints[1].0, endpoints[1].1
        );
    }
    let change_desc = format!(
        "{actor_name} changed \"Retirement Date\" from \"\" to \"{retirement_utc}\" on {type_label} {display_name}"
    );
    let change_meta = json!({
        "type": "attribute_change",
        "attribute_name": "retirement_date",
        "entity_type": join_entity_type,
        "entity_id": connection_id,
        "old_value": null,
        "new_value": retirement_utc,
    });
    let change_id = insert_event(
        schema,
        transaction,
        &format!("Shotgun_{join_entity_type}_Change"),
        Some("retirement_date"),
        &change_desc,
        None,
        project_id,
        &change_meta,
    )?;
    if let Some(orig_id) = change_id {
        let actual = format!("{join_entity_type}.retirement_date");
        let owner_ref = entity_ref_meta(schema, transaction, owner_type, owner_id)?;
        let target_ref = entity_ref_meta(schema, transaction, target_type, target_id)?;
        for rev_field in resolve_reverse_fields(schema, owner_type, owner_field, target_type) {
            emit_reverse_multi_change(
                schema,
                transaction,
                target_type,
                target_id,
                &rev_field,
                &[],
                std::slice::from_ref(&owner_ref),
                &actual,
                orig_id,
                false,
                None,
            )?;
        }
        emit_reverse_multi_change(
            schema,
            transaction,
            owner_type,
            owner_id,
            owner_field,
            &[],
            std::slice::from_ref(&target_ref),
            &actual,
            orig_id,
            false,
            None,
        )?;
    }
    let retire_desc = format!("{actor_name} retired {join_entity_type} \"{display_name}\"");
    let retire_meta = json!({
        "type": "entity_retirement",
        "class_name": join_entity_type,
        "display_name": display_name,
        "entity_type": join_entity_type,
        "entity_id": connection_id,
        "id": connection_id,
        "retirement_date": retirement_utc,
    });
    insert_event(
        schema,
        transaction,
        &format!("Shotgun_{join_entity_type}_Retirement"),
        None,
        &retire_desc,
        None,
        None,
        &retire_meta,
    )?;
    Ok(())
}

/// Emit connection events and endpoint changes caused by a cascade.
#[allow(clippy::too_many_arguments)]
pub(super) fn log_cascade_connection_change(
    schema: &Schema,
    transaction: &Transaction<'_>,
    join_type: &str,
    connection_id: i64,
    deleting: bool,
    retirement_utc: &str,
    previous_retirement_utc: Option<&str>,
    cause: Option<(&str, i64)>,
    after_change: impl FnOnce() -> Result<(), ReadError>,
) -> Result<(), ReadError> {
    let Some(join) = schema.entities.get(join_type) else {
        return after_change();
    };
    if join.javascript_schema.is_none() || !is_enabled(schema, transaction)? {
        return after_change();
    }

    let mut leading_type = String::new();
    for (index, character) in join_type
        .strip_suffix("Connection")
        .unwrap_or(join_type)
        .chars()
        .enumerate()
    {
        if (index == 0 && !character.is_ascii_alphabetic())
            || (index > 0 && !character.is_ascii_lowercase())
        {
            break;
        }
        leading_type.push(character.to_ascii_lowercase());
    }

    let mut endpoints = Vec::new();
    for (field_name, field) in &join.fields {
        if matches!(field_name.as_str(), "created_by" | "updated_by") {
            continue;
        }
        let FieldType::Entity(_) = &field.data_type else {
            continue;
        };
        if field
            .javascript_schema()
            .and_then(|metadata| metadata.get("fake_sg_synthetic"))
            .and_then(Value::as_bool)
            == Some(true)
        {
            continue;
        }
        let Some((type_column, id_column)) = field.storage.entity_columns() else {
            continue;
        };
        let columns = format!(
            "{}, {}",
            crate::schema::quote(type_column),
            crate::schema::quote(id_column)
        );
        let endpoint = transaction
            .query_row(
                &format!(
                    "SELECT {columns} FROM {} WHERE id = ?1",
                    crate::schema::quote(join_type)
                ),
                [connection_id],
                |row| {
                    Ok((
                        row.get::<_, Option<String>>(0)?,
                        row.get::<_, Option<i64>>(1)?,
                    ))
                },
            )
            .optional()?;
        if let Some((Some(entity_type), Some(entity_id))) = endpoint {
            endpoints.push((field_name.clone(), entity_type, entity_id));
        }
    }
    endpoints.sort_by(|left, right| {
        let rank = |field_name: &str| {
            if field_name.starts_with("parent") {
                (0, String::new())
            } else if field_name == leading_type {
                (1, String::new())
            } else {
                (2, field_name.to_owned())
            }
        };
        rank(&left.0).cmp(&rank(&right.0))
    });

    let mut display_name = entity_display_name(schema, transaction, join_type, connection_id)?;
    if display_name.is_empty() {
        if join_type == "NoteLink" {
            if let Some(note) = schema.entities.get("Note")
                && let Some(field) = note.fields.get("note_links")
            {
                let route = super::read::multi_route(schema, "Note", "note_links", field)?;
                let source = super::read::route_source(&route);
                let target_type = crate::schema::quote(route.target_type);
                let target_id = crate::schema::quote(route.target_id);
                if let Some((Some(endpoint_type), Some(endpoint_id))) = transaction
                    .query_row(
                        &format!("SELECT {target_type}, {target_id} FROM {source} WHERE id = ?1"),
                        [connection_id],
                        |row| {
                            Ok((
                                row.get::<_, Option<String>>(0)?,
                                row.get::<_, Option<i64>>(1)?,
                            ))
                        },
                    )
                    .optional()?
                {
                    display_name =
                        entity_display_name(schema, transaction, &endpoint_type, endpoint_id)?;
                }
            }
            if let Some((_, entity_type, entity_id)) =
                endpoints.iter().find(|(_, kind, _)| kind != "Note")
            {
                display_name = entity_display_name(schema, transaction, entity_type, *entity_id)?;
            }
        }
        if display_name.is_empty() {
            let mut labels = endpoints
                .iter()
                .map(|(_, kind, id)| (kind.as_str(), *id))
                .collect::<Vec<_>>();
            labels.sort();
            display_name = labels
                .iter()
                .map(|(kind, id)| format!("{kind} {id}"))
                .collect::<Vec<_>>()
                .join(" ");
        }
    }

    let actor = current_actor(transaction)?;
    let actor_name = actor_display_name(schema, transaction, actor.as_ref())?;
    let type_label = entity_type_label(schema, join_type);
    let old_value = previous_retirement_utc;
    let new_value = if deleting { Some(retirement_utc) } else { None };
    let change_desc = format!(
        "{actor_name} changed \"Retirement Date\" from \"{}\" to \"{}\" on {type_label} {display_name}",
        old_value.unwrap_or(""),
        new_value.unwrap_or(""),
    );
    let change_meta = json!({
        "type": "attribute_change",
        "attribute_name": "retirement_date",
        "entity_type": join_type,
        "entity_id": connection_id,
        "old_value": old_value,
        "new_value": new_value,
    });
    let project_id = if join_type == "NoteLink" {
        None
    } else {
        endpoints.first().map_or(Ok(None), |(_, kind, id)| {
            entity_project_id(schema, transaction, kind, *id)
        })?
    };
    let change_id = insert_event(
        schema,
        transaction,
        &format!("Shotgun_{join_type}_Change"),
        Some("retirement_date"),
        &change_desc,
        None,
        project_id,
        &change_meta,
    )?;

    if let Some(original_event_id) = change_id {
        let actual = format!("{join_type}.retirement_date");
        for (field_name, endpoint_type, endpoint_id) in &endpoints {
            if !deleting && cause == Some((endpoint_type.as_str(), *endpoint_id)) {
                continue;
            }
            let Some(reverse_field) =
                resolve_reverse_fields(schema, join_type, field_name, endpoint_type)
                    .into_iter()
                    .next()
            else {
                continue;
            };
            let other = endpoints
                .iter()
                .find(|(other_field, _, _)| other_field != field_name);
            let Some((_, other_type, other_id)) = other else {
                continue;
            };
            let other_ref = entity_ref_meta(schema, transaction, other_type, *other_id)?;
            if deleting {
                emit_reverse_multi_change(
                    schema,
                    transaction,
                    endpoint_type,
                    *endpoint_id,
                    &reverse_field,
                    &[],
                    std::slice::from_ref(&other_ref),
                    &actual,
                    original_event_id,
                    false,
                    None,
                )?;
            } else {
                let other_name = other_ref.get("name").and_then(Value::as_str).unwrap_or("");
                emit_reverse_multi_change(
                    schema,
                    transaction,
                    endpoint_type,
                    *endpoint_id,
                    &reverse_field,
                    &[],
                    &[],
                    &actual,
                    original_event_id,
                    false,
                    Some(&format!("added \"{other_name}\".")),
                )?;
            }
        }
    }

    after_change()?;

    if deleting {
        let retire_desc = format!("{actor_name} retired {join_type} \"{display_name}\"");
        let retire_meta = json!({
            "type": "entity_retirement",
            "class_name": join_type,
            "display_name": display_name,
            "entity_type": join_type,
            "entity_id": connection_id,
            "id": connection_id,
            "retirement_date": retirement_utc,
        });
        insert_event(
            schema,
            transaction,
            &format!("Shotgun_{join_type}_Retirement"),
            None,
            &retire_desc,
            None,
            None,
            &retire_meta,
        )?;
    }
    Ok(())
}

/// Emit `Shotgun_{EntityType}_Change` (`retirement_date`) and `Shotgun_{EntityType}_Revival`.
pub(super) fn log_entity_revival(
    schema: &Schema,
    transaction: &Transaction<'_>,
    entity_type: &str,
    id: i64,
    previous_retirement_utc: Option<&str>,
) -> Result<(), ReadError> {
    log_retirement_date_change(
        schema,
        transaction,
        entity_type,
        id,
        previous_retirement_utc,
        None,
    )?;
    log_revival_event(schema, transaction, entity_type, id)
}

/// Emit only the `Shotgun_{EntityType}_Revival` event that follows a cleared retirement date.
pub(super) fn log_revival_event(
    schema: &Schema,
    transaction: &Transaction<'_>,
    entity_type: &str,
    id: i64,
) -> Result<(), ReadError> {
    if entity_type == "EventLogEntry" || !is_enabled(schema, transaction)? {
        return Ok(());
    }
    let actor = current_actor(transaction)?;
    let actor_name = actor_display_name(schema, transaction, actor.as_ref())?;
    let display_name = entity_display_name(schema, transaction, entity_type, id)?;
    let project_id = entity_project_id(schema, transaction, entity_type, id)?;
    let revive_desc = format!("{actor_name} revived {entity_type} \"{display_name}\"");
    let revive_meta = json!({
        "type": "entity_revival",
        "class_name": entity_type,
        "display_name": display_name,
        "entity_type": entity_type,
        "entity_id": id,
        "id": id,
    });
    insert_event(
        schema,
        transaction,
        &format!("Shotgun_{entity_type}_Revival"),
        None,
        &revive_desc,
        Some((entity_type, id)),
        project_id,
        &revive_meta,
    )?;
    Ok(())
}

/// Emit `Shotgun_DisplayColumn_New` when a custom schema field is created.
pub(super) fn log_display_column_new(
    schema: &Schema,
    transaction: &Transaction<'_>,
    display_column_id: i64,
    field_name: &str,
) -> Result<(), ReadError> {
    if !is_enabled(schema, transaction)? {
        return Ok(());
    }
    let actor = current_actor(transaction)?;
    let actor_name = actor_display_name(schema, transaction, actor.as_ref())?;
    let description = format!("{actor_name} created new Field {field_name}");
    let meta = json!({
        "type": "new_entity",
        "entity_type": "DisplayColumn",
        "entity_id": display_column_id,
    });
    insert_event(
        schema,
        transaction,
        "Shotgun_DisplayColumn_New",
        None,
        &description,
        Some(("DisplayColumn", display_column_id)),
        None,
        &meta,
    )?;
    Ok(())
}

/// Emit `Shotgun_DisplayColumn_Change` when a schema field property is updated.
pub(super) fn log_display_column_change(
    schema: &Schema,
    transaction: &Transaction<'_>,
    display_column_id: i64,
    field_name: &str,
    attribute_name: &str,
    old_value: Value,
    new_value: Value,
) -> Result<(), ReadError> {
    if old_value == new_value || !is_enabled(schema, transaction)? {
        return Ok(());
    }
    let actor = current_actor(transaction)?;
    let actor_name = actor_display_name(schema, transaction, actor.as_ref())?;
    let label = match attribute_name {
        "name" => "Field Name",
        "description" => "Description",
        "properties" => "Properties",
        other => other,
    };
    let old_display = format_display_value(attribute_name, None, &old_value);
    let new_display = format_display_value(attribute_name, None, &new_value);
    let description = format!(
        "{actor_name} changed \"{label}\" from \"{old_display}\" to \"{new_display}\" on Field {field_name}"
    );
    let mut meta = Map::new();
    meta.insert("type".to_owned(), json!("attribute_change"));
    meta.insert("attribute_name".to_owned(), json!(attribute_name));
    meta.insert("entity_type".to_owned(), json!("DisplayColumn"));
    meta.insert("entity_id".to_owned(), json!(display_column_id));
    if matches!(attribute_name, "name" | "description") {
        meta.insert("field_data_type".to_owned(), json!("text"));
    }
    meta.insert("old_value".to_owned(), old_value);
    meta.insert("new_value".to_owned(), new_value);
    insert_event(
        schema,
        transaction,
        "Shotgun_DisplayColumn_Change",
        Some(attribute_name),
        &description,
        Some(("DisplayColumn", display_column_id)),
        None,
        &Value::Object(meta),
    )?;
    Ok(())
}

/// Emit `Shotgun_DisplayColumn_Change` (`retirement_date`) and `Shotgun_DisplayColumn_Retirement`.
pub(super) fn log_display_column_retirement(
    schema: &Schema,
    transaction: &Transaction<'_>,
    display_column_id: i64,
    field_name: &str,
    retirement_utc: &str,
) -> Result<(), ReadError> {
    if !is_enabled(schema, transaction)? {
        return Ok(());
    }
    let actor = current_actor(transaction)?;
    let actor_name = actor_display_name(schema, transaction, actor.as_ref())?;
    let change_desc = format!(
        "{actor_name} changed \"Retirement Date\" from \"\" to \"{retirement_utc}\" on Field {field_name}"
    );
    let change_meta = json!({
        "type": "attribute_change",
        "attribute_name": "retirement_date",
        "entity_type": "DisplayColumn",
        "entity_id": display_column_id,
        "old_value": null,
        "new_value": retirement_utc,
    });
    insert_event(
        schema,
        transaction,
        "Shotgun_DisplayColumn_Change",
        Some("retirement_date"),
        &change_desc,
        Some(("DisplayColumn", display_column_id)),
        None,
        &change_meta,
    )?;
    let retire_desc = format!("{actor_name} retired DisplayColumn \"{field_name}\"");
    let retire_meta = json!({
        "type": "entity_retirement",
        "class_name": "DisplayColumn",
        "display_name": field_name,
        "entity_type": "DisplayColumn",
        "entity_id": display_column_id,
        "id": display_column_id,
        "retirement_date": retirement_utc,
    });
    insert_event(
        schema,
        transaction,
        "Shotgun_DisplayColumn_Retirement",
        None,
        &retire_desc,
        Some(("DisplayColumn", display_column_id)),
        None,
        &retire_meta,
    )?;
    Ok(())
}

/// Emit `Shotgun_{EntityType}_Change` when an entity's thumbnail or filmstrip image changes.
///
/// Values are the field's stored URLs, logged by thumbnail ID. `transient`
/// marks a placeholder shown until the real image is made; the source leaves
/// it out when an image is cleared.
#[allow(clippy::too_many_arguments)]
pub(super) fn log_image_change(
    schema: &Schema,
    transaction: &Transaction<'_>,
    entity_type: &str,
    id: i64,
    field_name: &str,
    old_url: Option<&str>,
    new_url: Option<&str>,
    transient: Option<bool>,
) -> Result<(), ReadError> {
    if entity_type == "EventLogEntry" || old_url == new_url || !is_enabled(schema, transaction)? {
        return Ok(());
    }
    let actor = current_actor(transaction)?;
    let actor_name = actor_display_name(schema, transaction, actor.as_ref())?;
    let entity = schema.entities.get(entity_type);
    let type_label = entity_type_label(schema, entity_type);
    let attr_label = field_label(entity, field_name);
    let entity_name = entity_display_name(schema, transaction, entity_type, id)?;
    // Filmstrips are described by their thumbnail too, not by their own URL.
    let [(old_value, old_url), (new_value, new_url)] = [old_url, new_url].map(|url| {
        let id = url.and_then(super::upload::stored_thumbnail_id);
        let path = match (url, id) {
            (Some(url), _) if super::upload::is_pending(url) => {
                super::upload::PENDING_THUMBNAIL_PATH.to_owned()
            }
            (Some(_), Some(id)) => format!("/thumbnail/api_image/{id}"),
            (url, _) => url.unwrap_or_default().to_owned(),
        };
        (json!(id), path)
    });
    let description = format!(
        "{actor_name} changed \"{attr_label}\" from \"{old_url}\" to \"{new_url}\" on {type_label} {entity_name}"
    );
    let project_id = entity_project_id(schema, transaction, entity_type, id)?;
    let mut meta = Map::new();
    meta.insert("type".to_owned(), json!("attribute_change"));
    meta.insert("attribute_name".to_owned(), json!(field_name));
    meta.insert("entity_type".to_owned(), json!(entity_type));
    meta.insert("entity_id".to_owned(), json!(id));
    meta.insert("field_data_type".to_owned(), json!("image"));
    if let Some(transient) = transient {
        meta.insert("is_transient".to_owned(), json!(transient));
    }
    meta.insert("old_value".to_owned(), old_value);
    meta.insert("new_value".to_owned(), new_value);
    let meta = Value::Object(meta);
    insert_event(
        schema,
        transaction,
        &format!("Shotgun_{entity_type}_Change"),
        Some(field_name),
        &description,
        Some((entity_type, id)),
        project_id,
        &meta,
    )?;
    Ok(())
}

/// How a tracked scalar field's change is logged.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Tracked {
    /// The request wrote the field.
    Explicit,
    /// A default or side effect may fill the field; an empty value is not logged on create.
    Default,
    /// The source logs the field even when it does not change (a new record's status lists).
    Always,
}

/// A scalar field to compare once a mutation has applied.
struct TrackedField {
    name: String,
    before: Value,
    /// The new value to log, or `None` to read the stored one.
    after: Option<Value>,
    tracked: Tracked,
}

/// Snapshot of an entity's tracked field values taken before a mutation applies.
pub(super) struct EventSnapshot {
    scalar_before: Vec<TrackedField>,
    user_state_before: Vec<(String, super::user_state::Kind, Value)>,
    multi_before: Vec<(String, Vec<(String, i64)>)>,
    tag_names_before: Option<Vec<String>>,
    password_updated: bool,
}

impl EventSnapshot {
    /// Log a Phase's date and milestone changes step by step.
    ///
    /// Each requested field is replaced by the changes it caused, which include
    /// dates it dragged along and values later fields changed again.
    pub(super) fn use_phase_changes(&mut self, changes: &[super::write::phase::Change]) {
        let mut fields = Vec::with_capacity(self.scalar_before.len());
        for field in self.scalar_before.drain(..) {
            if !matches!(field.name.as_str(), "start_date" | "end_date" | "milestone") {
                fields.push(field);
                continue;
            }
            fields.extend(
                changes
                    .iter()
                    .filter(|change| change.cause == field.name)
                    .map(|change| TrackedField {
                        name: change.field.to_owned(),
                        before: change.old.clone(),
                        after: Some(change.new.clone()),
                        tracked: Tracked::Explicit,
                    }),
            );
        }
        self.scalar_before = fields;
    }
}

/// Read the current JSON value of a scalar or single-entity field for event diffing.
pub(super) fn read_field_value(
    schema: &Schema,
    transaction: &Transaction<'_>,
    entity: &Entity,
    entity_type: &str,
    id: i64,
    field_name: &str,
) -> Result<Value, ReadError> {
    let Some(field) = entity.fields.get(field_name) else {
        return Ok(Value::Null);
    };
    let table = schema::quote(entity_type);
    if let Some((type_col, id_col)) = field.storage.entity_columns() {
        let pair: Option<(Option<String>, Option<i64>)> = transaction
            .query_row(
                &format!(
                    "SELECT {}, {} FROM {table} WHERE id = ?1",
                    schema::quote(type_col),
                    schema::quote(id_col)
                ),
                [id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        return match pair {
            Some((Some(kind), Some(target_id))) => {
                entity_ref_meta(schema, transaction, &kind, target_id)
            }
            _ => Ok(Value::Null),
        };
    }
    let Some(column) = field.storage.scalar_column() else {
        return Ok(Value::Null);
    };
    let col = schema::quote(column);
    match &field.data_type {
        FieldType::Checkbox(_) => {
            let val: Option<i64> = transaction
                .query_row(
                    &format!("SELECT {col} FROM {table} WHERE id = ?1"),
                    [id],
                    |row| row.get(0),
                )
                .optional()?
                .flatten();
            Ok(json!(val.unwrap_or(0) != 0))
        }
        // Percent columns hold REAL values; whole ones are reported as integers, as reads do.
        FieldType::Percent(_) => {
            let val: Option<f64> = transaction
                .query_row(
                    &format!("SELECT {col} FROM {table} WHERE id = ?1"),
                    [id],
                    |row| row.get(0),
                )
                .optional()?
                .flatten();
            Ok(match val {
                Some(v) if v.fract() == 0.0 && v.abs() < 9.0e18 => json!(v as i64),
                Some(v) if v.is_finite() => json!(v),
                _ => Value::Null,
            })
        }
        FieldType::Number(_)
        | FieldType::Duration(_)
        | FieldType::Timecode(_)
        | FieldType::Footage(_) => {
            let val: Option<i64> = transaction
                .query_row(
                    &format!("SELECT {col} FROM {table} WHERE id = ?1"),
                    [id],
                    |row| row.get(0),
                )
                .optional()?
                .flatten();
            Ok(val.map_or(Value::Null, |v| json!(v)))
        }
        FieldType::Float(_) | FieldType::Currency(_) => {
            let val: Option<f64> = transaction
                .query_row(
                    &format!("SELECT {col} FROM {table} WHERE id = ?1"),
                    [id],
                    |row| row.get(0),
                )
                .optional()?
                .flatten();
            Ok(val.map_or(Value::Null, |v| json!(v)))
        }
        // Shotgun logs date-time values as `YYYY-MM-DD HH:MM:SS UTC` text.
        FieldType::DateTime(_) => {
            let raw: Option<String> = transaction
                .query_row(
                    &format!("SELECT {col} FROM {table} WHERE id = ?1"),
                    [id],
                    |row| row.get(0),
                )
                .optional()?
                .flatten();
            Ok(match raw {
                Some(text) => match chrono::DateTime::parse_from_rfc3339(&text) {
                    Ok(time) => json!(
                        time.with_timezone(&chrono::Utc)
                            .format("%Y-%m-%d %H:%M:%S UTC")
                            .to_string()
                    ),
                    Err(_) => Value::String(text),
                },
                None => Value::Null,
            })
        }
        FieldType::Url(_) | FieldType::Serializable(_) | FieldType::Jsonb(_) => {
            let raw: Option<String> = transaction
                .query_row(
                    &format!("SELECT {col} FROM {table} WHERE id = ?1"),
                    [id],
                    |row| row.get(0),
                )
                .optional()?
                .flatten();
            Ok(match raw {
                Some(text) => {
                    let value = serde_json::from_str(&text).unwrap_or(Value::String(text));
                    if matches!(field.data_type, FieldType::Url(_)) {
                        urls::event_value(schema, transaction, &value)?
                    } else {
                        value
                    }
                }
                None => Value::Null,
            })
        }
        _ => {
            let raw: Option<String> = transaction
                .query_row(
                    &format!("SELECT {col} FROM {table} WHERE id = ?1"),
                    [id],
                    |row| row.get(0),
                )
                .optional()?
                .flatten();
            Ok(raw.map_or(Value::Null, Value::String))
        }
    }
}

/// Read the caller's current value for a per-user state field (`read_by_current_user`, etc.).
fn read_user_state_value(
    transaction: &Transaction<'_>,
    entity_type: &str,
    id: i64,
    field_name: &str,
    kind: super::user_state::Kind,
) -> Result<Value, ReadError> {
    let flagged: bool = transaction.query_row(
        "SELECT EXISTS(SELECT 1 FROM temp._fake_sg_user_flag_state \
         WHERE entity_type = ?1 AND field = ?2 AND entity_id = ?3)",
        params![entity_type, field_name, id],
        |row| row.get(0),
    )?;
    Ok(match kind {
        super::user_state::Kind::ReadState => {
            if flagged {
                json!("read")
            } else {
                json!("unread")
            }
        }
        super::user_state::Kind::Favorite => json!(flagged),
        super::user_state::Kind::LastAccessed => Value::Null,
    })
}

/// Read the sorted names of Tags currently linked to a record via its `tags` multi-entity field.
fn read_tag_names(
    schema: &Schema,
    transaction: &Transaction<'_>,
    links: &[(String, i64)],
) -> Result<Vec<String>, ReadError> {
    let mut names = Vec::with_capacity(links.len());
    for (kind, target_id) in links {
        let name = entity_display_name(schema, transaction, kind, *target_id)?;
        if !name.is_empty() {
            names.push(name);
        }
    }
    Ok(names)
}

/// Return true if a field should never produce an `attribute_change` event.
fn is_ignored_event_field(field_name: &str, creating: bool) -> bool {
    matches!(
        field_name,
        "id" | "created_at"
            | "updated_at"
            | "created_by"
            | "updated_by"
            | "cached_display_name"
            | "password_proxy"
    ) || (creating && field_name == "project")
}

/// Report whether a field is a status list.
fn is_status_list(entity: &Entity, field_name: &str) -> bool {
    entity
        .fields
        .get(field_name)
        .is_some_and(|field| matches!(field.data_type, FieldType::StatusList(_)))
}

/// Name the field Shotgun logs as a record's identifier, right after its initial defaults.
fn create_identifier(entity_type: &str) -> Option<&'static str> {
    match entity_type {
        "Task" => Some("content"),
        "TimeLog" => Some("description"),
        "Project" | "Tag" | "Page" => Some("name"),
        "Delivery" => Some("title"),
        _ => super::write::generated_identifier(entity_type),
    }
}

/// Name the defaults Shotgun sets as a record is first built, which it logs first.
fn create_initial_fields(entity_type: &str) -> &'static [&'static str] {
    match entity_type {
        "Task" => &["color"],
        "Note" | "Reply" => &["user"],
        "TimeLog" => &["date"],
        _ => &[],
    }
}

/// Name the defaults Shotgun logs after a record's status lists.
fn create_later_defaults(entity_type: &str) -> &'static [&'static str] {
    match entity_type {
        "Shot" => &["sg_shot_type"],
        "Version" | "TimeLog" => &["user"],
        // Logged only when a name other than the link itself is given.
        "Attachment" => &["display_name"],
        "HumanUser" => &["email_inbox_notes", "email_inbox_general"],
        "Page" => &["page_type", "ui_category"],
        "Project" => &["layout_project"],
        _ => &[],
    }
}

/// List the fields a create may log beyond the request: initial defaults, the
/// identifier, every status list (`sg_status_list` first), and later defaults.
fn create_logged_fields(entity: &Entity, entity_type: &str) -> Vec<String> {
    let mut names: Vec<String> = create_initial_fields(entity_type)
        .iter()
        .map(|name| (*name).to_owned())
        .collect();
    names.extend(create_identifier(entity_type).map(str::to_owned));
    let mut status_lists: Vec<&String> = entity
        .fields
        .keys()
        .filter(|name| is_status_list(entity, name))
        .collect();
    status_lists.sort_by_key(|name| (name.as_str() != "sg_status_list", name.as_str()));
    names.extend(status_lists.into_iter().cloned());
    names.extend(
        create_later_defaults(entity_type)
            .iter()
            .map(|name| (*name).to_owned()),
    );
    if entity_type == "Task" {
        names.extend(["time_vs_est", "time_percent_of_est", "split_durations"].map(str::to_owned));
    }
    names
}

/// Return the value a created record's field is logged as changing from.
///
/// Shotgun logs a checkbox the request sets as changing from `false`, and a
/// TimeLog's `duration` from 0; other fields start empty.
fn create_old_value(
    entity: &Entity,
    entity_type: &str,
    field_name: &str,
    tracked: Tracked,
) -> Value {
    if entity_type == "WorkDayRule" && matches!(field_name, "precedence" | "day_of_week")
        || entity_type == "TimeLog" && field_name == "duration"
    {
        return json!(0);
    }
    if (entity_type, field_name) == ("Page", "name") {
        return json!("");
    }
    if matches!(entity_type, "HumanUser" | "ClientUser")
        && field_name == "password_change_next_login"
    {
        return json!(true);
    }
    if entity_type == "PlaylistShare" {
        match field_name {
            "can_see_notes" | "require_user_authentication" => return json!(true),
            "access_count" => return json!(0),
            _ => {}
        }
    }
    if tracked == Tracked::Explicit
        && entity
            .fields
            .get(field_name)
            .is_some_and(|field| matches!(field.data_type, FieldType::Checkbox(_)))
    {
        return json!(false);
    }
    Value::Null
}

/// Order a Task's schedule fields the way Shotgun logs them on create.
///
/// The order depends on which of the start date, due date, and duration the
/// request set (and, when it set the start date and duration, which came
/// first), and on whether it set `milestone` or `splits`.
fn task_schedule_order(requested: &[&str]) -> Vec<&'static str> {
    let given = |name: &str| requested.contains(&name);
    if given("splits") {
        return vec![
            "start_date",
            "due_date",
            "splits",
            "duration",
            "split_durations",
            "milestone",
        ];
    }
    if given("milestone") {
        return if given("start_date") && !given("due_date") {
            vec!["duration", "milestone", "due_date", "start_date"]
        } else {
            vec!["duration", "milestone", "start_date", "due_date"]
        };
    }
    match (given("start_date"), given("due_date"), given("duration")) {
        (true, false, true) => {
            let start_first = requested
                .iter()
                .find(|name| matches!(**name, "start_date" | "duration"))
                == Some(&"start_date");
            if start_first {
                vec!["start_date", "due_date", "duration"]
            } else {
                vec!["duration", "due_date", "start_date"]
            }
        }
        (false, true, true) => vec!["duration", "start_date", "due_date"],
        _ => vec!["start_date", "duration", "due_date"],
    }
}

/// Sort a create's tracked fields into the order Shotgun logs them.
///
/// Shotgun logs a new record's initial defaults (such as a Task's `color`),
/// then its identifier, its status lists, and its other defaults, then the
/// request's remaining fields in request order (a Task's estimate after the
/// figures derived from it), then a Task's schedule fields, a Playlist's lock
/// details, and a HumanUser's name, then any other side effects.
fn order_create_events(entity: &Entity, entity_type: &str, names: &mut Vec<(String, Tracked)>) {
    let requested_names: Vec<String> = names
        .iter()
        .filter(|(name, tracked)| match tracked {
            Tracked::Explicit => true,
            Tracked::Always => !is_status_list(entity, name),
            Tracked::Default => false,
        })
        .map(|(name, _)| name.clone())
        .collect();
    let requested: Vec<&str> = requested_names.iter().map(String::as_str).collect();
    let logged = create_logged_fields(entity, entity_type);
    let schedule = if entity_type == "Task" {
        task_schedule_order(&requested)
    } else {
        Vec::new()
    };
    let initial = create_initial_fields(entity_type);
    let identifier = create_identifier(entity_type);
    let later = create_later_defaults(entity_type);
    let estimate = requested.iter().position(|name| *name == "est_in_mins");
    let key = |position: usize, name: &str| -> (u8, usize, usize) {
        if let Some(index) = initial.iter().position(|field| *field == name) {
            return (0, index, 0);
        }
        if identifier == Some(name) {
            return (1, 0, 0);
        }
        if is_status_list(entity, name) {
            let index = logged
                .iter()
                .position(|field| field == name)
                .unwrap_or(position);
            return (2, index, 0);
        }
        if let Some(index) = later.iter().position(|field| *field == name) {
            return (3, index, 0);
        }
        if let Some(index) = schedule.iter().position(|field| *field == name) {
            return (5, index, 0);
        }
        if let (Some(at), Some(sub)) = (
            estimate,
            ["time_vs_est", "time_percent_of_est"]
                .iter()
                .position(|field| *field == name),
        ) {
            return (4, at, sub);
        }
        if let Some(at) = requested.iter().position(|field| *field == name) {
            return (4, at, 2);
        }
        match (entity_type, name) {
            ("Playlist", "locked_by") => (6, 0, 0),
            ("Playlist", "locked_at") => (6, 1, 0),
            ("HumanUser" | "ClientUser", "name") => (6, 0, 0),
            _ => (7, position, 0),
        }
    };
    let keys: Vec<(u8, usize, usize)> = names
        .iter()
        .enumerate()
        .map(|(position, (name, _))| key(position, name))
        .collect();
    let mut order: Vec<usize> = (0..names.len()).collect();
    order.sort_by_key(|index| keys[*index]);
    let mut entries: Vec<Option<(String, Tracked)>> = names.drain(..).map(Some).collect();
    names.extend(order.into_iter().filter_map(|index| entries[index].take()));
}

/// Capture an entity's pre-mutation values so `emit_after` can log exact diffs.
pub(super) fn capture_before(
    schema: &Schema,
    transaction: &Transaction<'_>,
    entity: &Entity,
    entity_type: &str,
    id: i64,
    fields: &[Value],
    creating: bool,
) -> Result<Option<EventSnapshot>, ReadError> {
    if entity_type == "EventLogEntry" || !is_enabled(schema, transaction)? {
        return Ok(None);
    }
    let mut scalar_names: Vec<(String, Tracked)> = Vec::new();
    let mut push_scalar = |name: &str, tracked: Tracked| {
        if is_ignored_event_field(name, creating) {
            return;
        }
        if let Some(field) = entity.fields.get(name)
            && !matches!(
                field.data_type,
                FieldType::MultiEntity(_)
                    | FieldType::Addressing(_)
                    | FieldType::TagList(_)
                    | FieldType::Password(_)
            )
            && super::user_state::kind(entity_type, name).is_none()
            && !scalar_names.iter().any(|(existing, _)| existing == name)
        {
            scalar_names.push((name.to_owned(), tracked));
        }
    };
    let mut user_state_before = Vec::new();
    let mut multi_before = Vec::new();
    let mut tag_names_before = None;
    let mut password_updated = false;

    for entry in fields {
        let Some(field_name) = entry.get("field_name").and_then(Value::as_str) else {
            continue;
        };
        if entity_type == "HumanUser" && field_name == "password_proxy" && !creating {
            password_updated = true;
            continue;
        }
        if let Some(kind) = super::user_state::kind(entity_type, field_name) {
            if !creating && !user_state_before.iter().any(|(n, _, _)| n == field_name) {
                let before = read_user_state_value(transaction, entity_type, id, field_name, kind)?;
                user_state_before.push((field_name.to_owned(), kind, before));
            }
            continue;
        }
        if let Some(field) = entity.fields.get(field_name)
            && matches!(field.data_type, FieldType::MultiEntity(_))
        {
            // The source logs nothing for links removed through a reverse field.
            if entry
                .get("multi_entity_update_mode")
                .and_then(Value::as_str)
                == Some("remove")
                && super::write::is_reverse_link(schema, entity_type, field_name, field)?
            {
                continue;
            }
            if !multi_before.iter().any(|(n, _)| n == field_name) {
                let links = if creating {
                    Vec::new()
                } else {
                    super::write::read_multi_links(
                        schema,
                        transaction,
                        entity_type,
                        id,
                        field_name,
                    )?
                    .unwrap_or_default()
                };
                // Every tagged type logs `tag_list` too, whether or not its schema lists it.
                if field_name == "tags" {
                    tag_names_before = Some(read_tag_names(schema, transaction, &links)?);
                }
                multi_before.push((field_name.to_owned(), links));
            }
            continue;
        }
        // An uploaded or linked file is described by its Attachment's other events, and a
        // new share's links by its `CRS_PlaylistShare_Create` event.
        if (entity_type, field_name) == ("Attachment", "this_file")
            || creating
                && entity_type == "PlaylistShare"
                && matches!(field_name, "playlist" | "user")
        {
            continue;
        }
        if field_name == "filmstrip_image" {
            continue;
        }
        // Clearing the image clears the filmstrip first.
        if field_name == "image" {
            push_scalar("filmstrip_image", Tracked::Explicit);
        }
        // Turning off sign-in for a share is ignored but still logged.
        let ignored_write = (entity_type, field_name)
            == ("PlaylistShare", "require_user_authentication")
            && entry.get("value") == Some(&json!(false));
        push_scalar(
            field_name,
            if ignored_write {
                Tracked::Always
            } else {
                Tracked::Explicit
            },
        );
    }

    // Track default-populated and side-effect scalar fields.
    if creating {
        for default_field in create_logged_fields(entity, entity_type) {
            let tracked = if is_status_list(entity, &default_field) {
                Tracked::Always
            } else {
                Tracked::Default
            };
            push_scalar(&default_field, tracked);
        }
        for default_field in [
            "sg_status_list",
            "color",
            "sg_shot_type",
            "precedence",
            "day_of_week",
            "duration",
            "start_date",
            "due_date",
            "inventory_date",
        ] {
            push_scalar(default_field, Tracked::Default);
        }
    }
    if entity_type == "Task" {
        for task_field in [
            "start_date",
            "due_date",
            "duration",
            "inventory_date",
            "pinned",
            "dependency_violation",
        ] {
            push_scalar(task_field, Tracked::Default);
        }
    } else if entity_type == "Shot" {
        for cut_field in [
            "sg_cut_in",
            "sg_cut_out",
            "sg_cut_duration",
            "sg_head_in",
            "sg_head_duration",
            "sg_tail_out",
            "sg_tail_duration",
            "sg_working_duration",
        ] {
            push_scalar(cut_field, Tracked::Default);
        }
    } else if matches!(entity_type, "HumanUser" | "ClientUser") {
        for name_field in ["name", "firstname", "lastname"] {
            push_scalar(name_field, Tracked::Default);
        }
    }

    if creating && entity_type == "Delivery" {
        push_scalar("delivery_number", Tracked::Default);
    }
    if entity_type == "Playlist" {
        for lock_field in ["locked_by", "locked_at"] {
            push_scalar(lock_field, Tracked::Default);
        }
    } else if entity_type == "Version" {
        for approval_field in ["client_approved_at", "client_approved_by"] {
            push_scalar(approval_field, Tracked::Default);
        }
    }
    if creating {
        order_create_events(entity, entity_type, &mut scalar_names);
    } else if entity_type == "Task"
        && let Some(at) = scalar_names
            .iter()
            .position(|(name, _)| name == "est_in_mins")
    {
        // Shotgun logs the figures derived from an estimate just before the estimate.
        for (offset, derived) in ["time_vs_est", "time_percent_of_est"].iter().enumerate() {
            if entity.fields.contains_key(*derived)
                && !scalar_names.iter().any(|(name, _)| name == derived)
            {
                scalar_names.insert(at + offset, ((*derived).to_owned(), Tracked::Default));
            }
        }
    }

    let mut scalar_before = Vec::with_capacity(scalar_names.len());
    for (field_name, tracked) in scalar_names {
        let before = if creating {
            create_old_value(entity, entity_type, &field_name, tracked)
        } else {
            read_field_value(schema, transaction, entity, entity_type, id, &field_name)?
        };
        scalar_before.push(TrackedField {
            name: field_name,
            before,
            after: None,
            tracked,
        });
    }

    Ok(Some(EventSnapshot {
        scalar_before,
        user_state_before,
        multi_before,
        tag_names_before,
        password_updated,
    }))
}

/// Diff the entity's post-mutation state against `snapshot` and emit `EventLogEntry` rows.
pub(super) fn emit_after(
    schema: &Schema,
    transaction: &Transaction<'_>,
    entity: &Entity,
    entity_type: &str,
    id: i64,
    snapshot: EventSnapshot,
    creating: bool,
) -> Result<(), ReadError> {
    emit_after_with(
        schema,
        transaction,
        entity,
        entity_type,
        id,
        snapshot,
        creating,
        None,
    )
}

/// A side effect to run right after a field's change event is logged; it gets the field's name.
pub(super) type FieldHook<'a> = dyn FnMut(&str) -> Result<(), ReadError> + 'a;

/// Emit a write's events, running `after_field` right after each field's change event.
///
/// Shotgun applies some field side effects, such as a new TaskTemplate's
/// Tasks or a TimeLog's Task totals, as soon as the field is written, so
/// their events come before the events of the request's later fields. The
/// hook runs only for fields that logged a change.
#[allow(clippy::too_many_arguments)]
pub(super) fn emit_after_with(
    schema: &Schema,
    transaction: &Transaction<'_>,
    entity: &Entity,
    entity_type: &str,
    id: i64,
    snapshot: EventSnapshot,
    creating: bool,
    mut after_field: Option<&mut FieldHook<'_>>,
) -> Result<(), ReadError> {
    for (field_name, kind, old_val) in snapshot.user_state_before {
        let new_val = read_user_state_value(transaction, entity_type, id, &field_name, kind)?;
        if old_val == new_val {
            continue;
        }
        match kind {
            super::user_state::Kind::ReadState => {
                let old_str = old_val.as_str().unwrap_or("unread");
                let new_str = new_val.as_str().unwrap_or("read");
                log_reading_change(
                    schema,
                    transaction,
                    entity_type,
                    id,
                    &field_name,
                    old_str,
                    new_str,
                )?;
            }
            super::user_state::Kind::Favorite => {
                // Shotgun only logs `current_user_favorite` when toggled to True.
                if new_val == json!(true) {
                    log_attribute_change(
                        schema,
                        transaction,
                        entity_type,
                        id,
                        &field_name,
                        Some("checkbox"),
                        old_val,
                        new_val,
                        false,
                    )?;
                }
            }
            super::user_state::Kind::LastAccessed => {}
        }
    }

    if snapshot.password_updated {
        let login = entity
            .fields
            .get("login")
            .and_then(|field| field.storage.scalar_column())
            .map(|col| {
                transaction
                    .query_row(
                        &format!(
                            "SELECT {} FROM \"HumanUser\" WHERE id = ?1",
                            schema::quote(col)
                        ),
                        [id],
                        |row| row.get::<_, Option<String>>(0),
                    )
                    .optional()
            })
            .transpose()?
            .flatten()
            .flatten()
            .unwrap_or_default();
        log_password_change(schema, transaction, id, &login)?;
    }

    for TrackedField {
        name: field_name,
        before: old_val,
        after,
        tracked,
    } in snapshot.scalar_before
    {
        let new_val = match after {
            Some(value) => value,
            None => read_field_value(schema, transaction, entity, entity_type, id, &field_name)?,
        };
        let always = tracked == Tracked::Always;
        // A new Attachment goes by its URL or path until it is named.
        let old_val =
            if creating && (entity_type, field_name.as_str()) == ("Attachment", "display_name") {
                urls::unnamed_display(schema, transaction, id)?
            } else {
                old_val
            };
        if old_val == new_val && !always {
            continue;
        }
        if creating && tracked == Tracked::Default && (new_val.is_null() || new_val == json!(false))
        {
            continue;
        }
        let field = entity.fields.get(&field_name);
        if field.is_some_and(|field| matches!(field.data_type, FieldType::Image(_))) {
            log_image_change(
                schema,
                transaction,
                entity_type,
                id,
                &field_name,
                old_val.as_str(),
                new_val.as_str(),
                None,
            )?;
            continue;
        }
        let data_type = field.and_then(|field| field_data_type_name(&field.data_type));
        log_attribute_change_with(
            schema,
            transaction,
            entity_type,
            id,
            &field_name,
            data_type,
            old_val,
            new_val,
            creating,
            always,
        )?;
        if let Some(hook) = after_field.as_mut() {
            hook(&field_name)?;
        }
    }

    for (field_name, old_links) in snapshot.multi_before {
        let new_links =
            super::write::read_multi_links(schema, transaction, entity_type, id, &field_name)?
                .unwrap_or_default();
        let added: Vec<(String, i64)> = new_links
            .iter()
            .filter(|link| !old_links.contains(link))
            .cloned()
            .collect();
        let removed: Vec<(String, i64)> = old_links
            .iter()
            .filter(|link| !new_links.contains(link))
            .cloned()
            .collect();
        if added.is_empty() && removed.is_empty() {
            continue;
        }
        log_multi_entity_change(
            schema,
            transaction,
            entity_type,
            id,
            &field_name,
            &added,
            &removed,
            creating,
        )?;
        if field_name == "tags"
            && let Some(old_tags) = snapshot.tag_names_before.as_ref()
        {
            let new_tags = read_tag_names(schema, transaction, &new_links)?;
            if old_tags != &new_tags {
                log_attribute_change(
                    schema,
                    transaction,
                    entity_type,
                    id,
                    "tag_list",
                    Some("multi_entity"),
                    json!(old_tags),
                    json!(new_tags),
                    creating,
                )?;
            }
        }
    }

    Ok(())
}
