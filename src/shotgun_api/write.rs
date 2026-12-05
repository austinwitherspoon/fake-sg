//! Apply Shotgun mutations atomically to the cloned SQLite database.

use std::{path::Path, time::Duration};

use rusqlite::{
    Connection, OpenFlags, OptionalExtension, Transaction, TransactionBehavior, params_from_iter,
    types::Value as SqlValue,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::{identity::Claim, read::ReadError};
use crate::{
    preferences::SitePreferences,
    schema::{self, FieldType, Schema},
};

/// Return a client-facing fault rather than an internal SQLite failure.
fn fault(message: impl Into<String>) -> ReadError {
    ReadError::Fault(message.into())
}

/// Match the source fault for an entity reference that is not a legal live target.
fn illegal_link(owner: &str, field_name: &str) -> ReadError {
    fault(format!(
        "API update() CRUD ERROR #5: Update failed for [{owner}.{field_name}]: Value is not legal."
    ))
}

/// Ruby classes the source accepts for single-entity field values.
pub(super) const ENTITY_VALUE_CLASSES: [&str; 5] = [
    "Hash",
    "ActiveSupport::HashWithIndifferentAccess",
    "ActionDispatch::Http::Parameters",
    "ActionDispatch::Http::ParamsHashWithIndifferentAccess",
    "NilClass",
];

/// Check whether a request names an API-visible entity type.
pub(super) fn is_api_entity(schema: &Schema, name: &str) -> bool {
    schema
        .entities
        .get(name)
        .is_some_and(|entity| entity.official_schema.is_some())
}

/// Render the source's sorted list of valid entity types for type faults.
pub(super) fn valid_entity_types(schema: &Schema) -> String {
    let mut names = schema
        .entities
        .iter()
        .filter(|(_, entity)| entity.official_schema.is_some())
        .map(|(name, _)| name.as_str())
        .collect::<Vec<_>>();
    names.sort_unstable();
    super::ruby::pretty_strings(names)
}

/// Resolve the entity type named by a mutation request, or return the source fault.
fn request_entity<'a>(
    schema: &'a Schema,
    prefs: &SitePreferences,
    method: &str,
    params: &Value,
) -> Result<(&'a str, &'a schema::Entity), ReadError> {
    params
        .get("type")
        .and_then(Value::as_str)
        .filter(|name| prefs.is_entity_enabled(name))
        .and_then(|name| schema.entities.get_key_value(name))
        .filter(|(_, entity)| entity.official_schema.is_some())
        .map(|(name, entity)| (name.as_str(), entity))
        .ok_or_else(|| {
            let valid: Vec<Value> = schema
                .entities
                .iter()
                .filter(|(etype, entity)| {
                    entity.official_schema.is_some() && prefs.is_entity_enabled(etype)
                })
                .map(|(etype, _)| Value::String(etype.clone()))
                .collect();
            fault(format!(
                "API {method}() invalid/missing string entity 'type':\n{}\nValid entity types:\n{}",
                super::read::ruby_value(params),
                super::read::ruby_value(&Value::Array(valid))
            ))
        })
}

/// Read the integer record ID of a mutation request, or return the source fault.
fn request_id(method: &str, params: &Value) -> Result<i64, ReadError> {
    params
        .get("id")
        .filter(|id| json_integer(id))
        .and_then(Value::as_i64)
        .ok_or_else(|| {
            fault(format!(
                "API {method}() invalid/missing integer entity 'id':\n{}",
                super::read::ruby_value(params)
            ))
        })
}

/// Validate the shape of one entity hash and return its type and ID.
pub(super) fn entity_hash<'a>(
    schema: &Schema,
    method: &str,
    value: &'a Value,
) -> Result<(&'a str, i64), ReadError> {
    let Value::Object(object) = value else {
        return Err(fault(format!(
            "API {method}() invalid/missing entity hash:\n{}",
            super::read::ruby_value(value)
        )));
    };
    let kind = object
        .get("type")
        .and_then(Value::as_str)
        .filter(|kind| is_api_entity(schema, kind))
        .ok_or_else(|| {
            fault(format!(
                "API {method}() invalid/missing entity hash string 'type':\n{}\nValid entity types:\n{}",
                super::read::ruby_value(value),
                valid_entity_types(schema)
            ))
        })?;
    let id = object
        .get("id")
        .filter(|id| json_integer(id))
        .and_then(Value::as_i64)
        .ok_or_else(|| {
            fault(format!(
                "API {method}() invalid/missing entity hash integer 'id':\n{}",
                super::read::ruby_value(value)
            ))
        })?;
    Ok((kind, id))
}

/// Run the source's request validation pass over every field before any CRUD checks.
///
/// The source reports unknown fields, read-only fields, update-mode keys, value
/// classes, and malformed entity hashes in field order before it looks up the
/// record or validates values against stored data.
fn validate_fields(
    schema: &Schema,
    method: &str,
    name: &str,
    entity: &schema::Entity,
    fields: &[Value],
) -> Result<(), ReadError> {
    let creating = method == "create";
    for entry in fields {
        let field_name = entry
            .get("field_name")
            .and_then(Value::as_str)
            .ok_or_else(|| fault("Mutation field name must be a string"))?;
        let value = entry
            .get("value")
            .ok_or_else(|| fault("Mutation field value is missing"))?;
        let field = entity.fields.get(field_name).ok_or_else(|| {
            fault(format!(
                "API {method}() {name}.{field_name} doesn't exist:\n{}",
                super::read::ruby_value(entry)
            ))
        })?;
        // `Note.meta` is create-only on the source even though its metadata
        // only says it isn't editable.
        let create_only = field
            .javascript_schema()
            .and_then(|schema| schema.get("create_only"))
            .and_then(Value::as_bool)
            == Some(true)
            || (name, field_name) == ("Note", "meta");
        if create_only && !creating {
            return Err(fault(format!(
                "API update() {name}.{field_name} is editable on create only:\n{}",
                super::read::ruby_value(entry)
            )));
        }
        if !(creating && create_only)
            && !writable_despite_schema_read_only(name, field_name)
            && field
                .official_schema()
                .and_then(|schema| schema.get("editable"))
                .and_then(|editable| editable.get("value"))
                .and_then(Value::as_bool)
                == Some(false)
        {
            return Err(fault(format!(
                "API {method}() {name}.{field_name} is read only:\n{}",
                super::read::ruby_value(entry)
            )));
        }
        if let Some(mode) = entry.get("multi_entity_update_mode") {
            if !matches!(field.data_type, FieldType::MultiEntity(_)) {
                return Err(fault(format!(
                    "API {method}() unrecognized 'multi_entity_update_mode' key:\n{}",
                    super::read::ruby_value(entry)
                )));
            }
            if !mode
                .as_str()
                .is_some_and(|mode| matches!(mode, "set" | "add" | "remove"))
            {
                return Err(fault(format!(
                    "API {method}() invalid/missing string 'multi_entity_update_mode':\n{}",
                    super::read::ruby_value(entry)
                )));
            }
        }
        match &field.data_type {
            FieldType::MultiEntity(_) => {
                let links = value.as_array().ok_or_else(|| {
                    fault(format!(
                        "API {method}() {name}.{field_name} expected [Array] data type(s) but got {}:\n{}",
                        ruby_class(value),
                        super::read::ruby_value(value)
                    ))
                })?;
                for link in links {
                    entity_hash(schema, method, link)?;
                }
            }
            FieldType::Entity(_) if !value.is_null() => {
                if !value.is_object() {
                    return Err(fault(format!(
                        "API {method}() {name}.{field_name} expected {} data type(s) but got {}:\n{}",
                        super::ruby::pretty_names(&ENTITY_VALUE_CLASSES),
                        ruby_class(value),
                        super::read::ruby_value(value)
                    )));
                }
                entity_hash(schema, method, value)?;
            }
            FieldType::Image(_) if !value.is_null() => {
                if !value.is_object() {
                    return Err(fault(format!(
                        "API {method}() {name}.{field_name} expected {} data type(s) but got {}:\n{}",
                        super::ruby::pretty_names(&ENTITY_VALUE_CLASSES),
                        ruby_class(value),
                        super::read::ruby_value(value)
                    )));
                }
                entity_hash(schema, method, value)?;
                return Err(fault(format!(
                    "API {method}(): Write access of the 'image' data type ({name}.{field_name}) not yet supported in API"
                )));
            }
            FieldType::Checkbox(_) if !value.is_boolean() => {
                return Err(fault(format!(
                    "API {method}() {name}.{field_name} expected [FalseClass, TrueClass] data type(s) but got {}:\n{}",
                    ruby_class(value),
                    super::read::ruby_value(value)
                )));
            }
            kind => scalar_class(method, name, field_name, kind, value)?,
        }
    }
    Ok(())
}

/// Describe why a well-formed link target has the wrong entity type for its field.
///
/// Polymorphic fields accept any existing entity. Single-type fields report the
/// expected type unless the source skips the check for that field, and
/// Connection-backed multi-entity fields report the rejected type instead.
fn link_type_error(
    method: &str,
    owner: &str,
    field_name: &str,
    field: &schema::Field,
    kind: &str,
    enforce_polymorphic: bool,
) -> Result<Option<String>, ReadError> {
    // Only updates check that Note recipients are users or groups.
    if method == "update"
        && owner == "Note"
        && matches!(field_name, "addressings_to" | "addressings_cc")
        && !matches!(kind, "HumanUser" | "Group" | "ClientUser" | "ApiUser")
    {
        return Ok(Some(format!(
            "undefined method 'can_see_all?' for an instance of {kind}"
        )));
    }
    let (allowed, inverse, single) = match &field.data_type {
        FieldType::Entity(metadata) => (
            metadata.allowed_types()?,
            metadata.javascript_inverse_associations()?,
            true,
        ),
        FieldType::MultiEntity(metadata) => (
            metadata.allowed_types()?,
            metadata.javascript_inverse_associations()?,
            false,
        ),
        _ => return Ok(None),
    };
    let Some(allowed) = allowed else {
        return Ok(None);
    };
    let [expected] = allowed.as_slice() else {
        if !single && enforce_polymorphic && !allowed.contains(&kind) {
            return Ok(Some(format!("Invalid entity type: {kind}")));
        }
        return Ok(None);
    };
    if *expected == kind {
        return Ok(None);
    }
    let javascript = field.javascript_schema();
    let has_inverse = inverse.is_some_and(|inverse| !inverse.is_empty());
    if single {
        if *expected == "LocalStorage" {
            return Ok(Some("Value is not legal.".to_owned()));
        }
        let system_owned = javascript
            .and_then(|schema| schema.get("field_type"))
            .and_then(Value::as_str)
            == Some("system_owned");
        if system_owned && has_inverse {
            return Ok(None);
        }
        return Ok(Some(format!("{expected} expected, got {kind}")));
    }
    let through_join = javascript
        .and_then(|schema| schema.get("through_join_entity_type"))
        .is_some();
    Ok(Some(if has_inverse && !through_join {
        format!("{expected} expected, got {kind}")
    } else {
        format!("Invalid entity type: {kind}")
    }))
}

/// Give an unnamed Attachment the name of its file.
///
/// After every write the source fills an empty `display_name` from the stored
/// `original_fname`, or else from the name of the stored `this_file` value,
/// and displays the Attachment by that name.
fn fill_attachment_display_name(
    entity: &schema::Entity,
    transaction: &Transaction<'_>,
    id: i64,
) -> Result<(), ReadError> {
    let column = |name| {
        entity
            .fields
            .get(name)
            .and_then(|field| field.storage.scalar_column())
    };
    let (Some(display_name), Some(display)) =
        (column("display_name"), column("cached_display_name"))
    else {
        return Ok(());
    };
    let stored = |name| -> Result<Option<String>, ReadError> {
        let Some(column) = column(name) else {
            return Ok(None);
        };
        Ok(transaction.query_row(
            &format!(
                "SELECT {} FROM \"Attachment\" WHERE id = ?1",
                schema::quote(column)
            ),
            [id],
            |row| row.get(0),
        )?)
    };
    if stored("display_name")?.is_some() {
        return Ok(());
    }
    let file_name = stored("this_file")?
        .and_then(|file| serde_json::from_str::<Value>(&file).ok())
        .and_then(|file| file.get("name").and_then(Value::as_str).map(str::to_owned));
    let candidate = stored("original_fname")?
        .or(file_name)
        .filter(|name| normalized_text(name).is_some());
    let Some(candidate) = candidate else {
        return Ok(());
    };
    transaction.execute(
        &format!(
            "UPDATE \"Attachment\" SET {0} = ?1, {1} = ?1 WHERE id = ?2 AND {0} IS NULL",
            schema::quote(display_name),
            schema::quote(display)
        ),
        (candidate, id),
    )?;
    Ok(())
}

/// Check whether a record is currently retired.
pub(super) fn is_retired(
    transaction: &Transaction<'_>,
    name: &str,
    id: i64,
) -> Result<bool, ReadError> {
    let table: bool = transaction.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='_fake_sg_retired_entities')",
        [],
        |row| row.get(0),
    )?;
    Ok(table
        && transaction.query_row(
            "SELECT EXISTS(SELECT 1 FROM _fake_sg_retired_entities WHERE entity_type = ?1 AND entity_id = ?2)",
            (name, id),
            |row| row.get(0),
        )?)
}

/// Require both endpoints of a directly created Connection entity, like the source.
///
/// An entity is a Connection when some multi-entity field stores its links
/// through it. Its two endpoint columns come from that field's route.
fn validate_connection_links(
    schema: &Schema,
    transaction: &Transaction<'_>,
    name: &str,
    id: i64,
) -> Result<(), ReadError> {
    for (owner, entity) in &schema.entities {
        for (field_name, field) in &entity.fields {
            if !matches!(field.data_type, FieldType::MultiEntity(_)) {
                continue;
            }
            let joins_here = [field.javascript_schema(), field.inferred_schema()]
                .into_iter()
                .flatten()
                .any(|metadata| {
                    metadata
                        .get("through_join_entity_type")
                        .and_then(Value::as_str)
                        == Some(name)
                });
            if !joins_here {
                continue;
            }
            let Ok(route) = super::read::multi_route(schema, owner, field_name, field) else {
                continue;
            };
            if route.join != name || route.reverse_columns.is_some() {
                continue;
            }
            let complete: bool = transaction.query_row(
                &format!(
                    "SELECT {} IS NOT NULL AND {} IS NOT NULL FROM {} WHERE id = ?1",
                    schema::quote(route.source_id),
                    schema::quote(route.target_id),
                    schema::quote(name)
                ),
                [id],
                |row| row.get(0),
            )?;
            if !complete {
                return Err(fault(format!(
                    "API create() CRUD ERROR #10: Create failed for entity type [{name}]: Connection entity must have valid entities on both links."
                )));
            }
            return Ok(());
        }
    }
    Ok(())
}

/// Enforce the source's publish status values and one-way transitions.
///
/// A status may stay the same or move from `pending_publication` to
/// `published`. New records start as `published` but may be created as
/// `draft` or `pending_publication`.
fn validate_publish_status(
    transaction: &Transaction<'_>,
    creating: bool,
    name: &str,
    column: &str,
    id: i64,
    value: &Value,
) -> Result<(), ReadError> {
    const STATUSES: [&str; 3] = ["draft", "pending_publication", "published"];
    let requested = value.as_str().and_then(normalized_text).unwrap_or_default();
    let invalid = !requested.is_empty() && !STATUSES.contains(&requested);
    let invalid_message = format!(
        "Publish status publish_status '{requested}' is invalid, accepted values are: draft, pending_publication, published."
    );
    if creating {
        return if invalid {
            Err(fault(format!(
                "API create() CRUD ERROR #2: Create failed for [{name}]: Validation failed: {invalid_message}"
            )))
        } else if requested.is_empty() {
            Err(fault(format!(
                "API create() CRUD ERROR #6: Create failed for [{name}]: Validation failed: Publish status can't go from published to "
            )))
        } else {
            Ok(())
        };
    }
    let current: Option<String> = transaction.query_row(
        &format!(
            "SELECT {} FROM {} WHERE id = ?1",
            schema::quote(column),
            schema::quote(name)
        ),
        [id],
        |row| row.get(0),
    )?;
    let current = current.unwrap_or_default();
    let allowed =
        requested == current || current == "pending_publication" && requested == "published";
    if allowed && !invalid {
        return Ok(());
    }
    let mut message = String::new();
    if invalid {
        message.push_str(&invalid_message);
        message.push('\n');
    }
    message.push_str(&format!(
        "Publish status can't go from {current} to {requested}"
    ));
    Err(fault(format!(
        "API update() CRUD ERROR #5: Update failed for [{name}.publish_status]: {message}"
    )))
}

/// Read whether a Playlist is locked and the code used in lock faults.
fn playlist_lock_state(
    entity: &schema::Entity,
    transaction: &Transaction<'_>,
    id: i64,
) -> Result<Option<(bool, String)>, ReadError> {
    let column = |name| {
        entity
            .fields
            .get(name)
            .and_then(|field| field.storage.scalar_column())
    };
    let (Some(locked), Some(code)) = (column("locked"), column("code")) else {
        return Ok(None);
    };
    let (locked, code): (Option<bool>, Option<String>) = transaction.query_row(
        &format!(
            "SELECT {}, {} FROM \"Playlist\" WHERE id = ?1",
            schema::quote(locked),
            schema::quote(code)
        ),
        [id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    Ok(Some((locked == Some(true), code.unwrap_or_default())))
}

/// Quote list choices like the source, which renders an empty list as `''`.
fn quoted_choices(choices: &[&str]) -> String {
    format!("'{}'", choices.join("', '"))
}

/// The fixed text the source returns for every Note's `reply_content` field.
const NOTE_REPLY_CONTENT: &str = "Warning: If you see this displayed in the UI, it means the widget is not respecting grid_column = false.";

/// Recompute a Note's display name from its subject and content like the source.
///
/// The source joins the non-empty subject and content with ` - ` and uses an
/// empty string when both are empty.
fn update_note_display_name(
    entity: &schema::Entity,
    transaction: &Transaction<'_>,
    id: i64,
) -> Result<(), ReadError> {
    let column = |name| {
        entity
            .fields
            .get(name)
            .and_then(|field| field.storage.scalar_column())
    };
    let Some(display) = column("cached_display_name") else {
        return Ok(());
    };
    let source = |name| column(name).map_or_else(|| "NULL".to_owned(), schema::quote);
    let (subject, content): (Option<String>, Option<String>) = transaction.query_row(
        &format!(
            "SELECT {}, {} FROM \"Note\" WHERE id = ?1",
            source("subject"),
            source("content")
        ),
        [id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    let name = [subject, content]
        .into_iter()
        .flatten()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" - ");
    transaction.execute(
        &format!(
            "UPDATE \"Note\" SET {0} = ?1 WHERE id = ?2 AND {0} IS NOT ?1",
            schema::quote(display)
        ),
        (name, id),
    )?;
    Ok(())
}

/// Add the parent entities of newly linked Tasks to a Note's `note_links`.
///
/// The source keeps a Note attached to the Shot, Asset, or other entity of every
/// Task it is linked to. Removing Tasks leaves existing links in place.
fn link_note_task_parents(
    schema: &Schema,
    transaction: &Transaction<'_>,
    note_id: i64,
    fields: &[Value],
    method: &str,
) -> Result<bool, ReadError> {
    let Some(entry) = fields
        .iter()
        .find(|entry| entry.get("field_name").and_then(Value::as_str) == Some("tasks"))
    else {
        return Ok(false);
    };
    if entry
        .get("multi_entity_update_mode")
        .and_then(Value::as_str)
        == Some("remove")
    {
        return Ok(false);
    }
    let (Some(note), Some(task)) = (schema.entities.get("Note"), schema.entities.get("Task"))
    else {
        return Ok(false);
    };
    let (Some(links), Some((kind_column, id_column))) = (
        note.fields.get("note_links"),
        task.fields
            .get("entity")
            .and_then(|field| field.storage.entity_columns()),
    ) else {
        return Ok(false);
    };
    let mut parents = Vec::new();
    for link in entry
        .get("value")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let Some(task_id) = link.get("id").and_then(Value::as_i64) else {
            continue;
        };
        let parent: Option<(Option<String>, Option<i64>)> = transaction
            .query_row(
                &format!(
                    "SELECT {}, {} FROM \"Task\" WHERE id = ?1",
                    schema::quote(kind_column),
                    schema::quote(id_column)
                ),
                [task_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        let Some((Some(kind), Some(parent_id))) = parent else {
            continue;
        };
        let retired: bool = transaction.query_row(
            "SELECT EXISTS(SELECT 1 FROM _fake_sg_retired_entities WHERE entity_type = ?1 AND entity_id = ?2)",
            (&kind, parent_id),
            |row| row.get(0),
        )?;
        if !retired {
            parents.push(json!({"type": kind, "id": parent_id}));
        }
    }
    if parents.is_empty() {
        return Ok(false);
    }
    let entry = json!({
        "field_name": "note_links", "value": parents, "multi_entity_update_mode": "add",
    });
    let prefs = SitePreferences::default();
    update_multi(
        schema,
        transaction,
        "Note",
        note_id,
        links,
        &entry,
        method,
        &prefs,
        None,
        None,
    )
}

/// Rewrite returned entity links in the `name`, `type`, `id` layout of update results.
///
/// Update responses list link keys in a different order than reads and omit the
/// extra `template_task_id` key that reads include for connected Tasks.
fn reorder_update_links(value: &mut Value) {
    match value {
        Value::Array(values) => values.iter_mut().for_each(reorder_update_links),
        Value::Object(object)
            if object.len() >= 3
                && object.contains_key("type")
                && object.contains_key("id")
                && object.contains_key("name") =>
        {
            let mut link = serde_json::Map::new();
            for key in ["name", "type", "id"] {
                if let Some(item) = object.remove(key) {
                    link.insert(key.to_owned(), item);
                }
            }
            object.remove("template_task_id");
            link.append(object);
            *object = link;
        }
        _ => {}
    }
}

/// Return the identifier field and label used by source-generated ID-based defaults.
fn generated_identifier(entity_type: &str) -> Option<(&'static str, &str)> {
    match entity_type {
        "Asset" | "Shot" | "Version" | "Sequence" | "Episode" | "Playlist" | "Level" | "Cut"
        | "Performer" | "Composition" | "Group" | "TaskTemplate" | "Department"
        | "FilesystemLocation" | "Contract" => Some(("code", entity_type)),
        "Project" | "Tag" => Some(("name", entity_type)),
        "PublishedFile" => Some(("code", "Published File")),
        "PipelineConfiguration" => Some(("code", "Pipeline Configuration")),
        "CutItem" => Some(("code", "Cut Item")),
        "MocapPass" => Some(("code", "Mocap Pass")),
        "MocapSetup" => Some(("code", "Mocap Setup")),
        "MocapTake" => Some(("code", "Mocap Take")),
        "MocapTakeRange" => Some(("code", "Mocap Take Range")),
        "Routine" => Some(("code", "Mocap Routine")),
        "SavedFilter" => Some(("code", entity_type)),
        "RvLicense" => Some(("code", "Rv License")),
        "PublishedFileType" => Some(("code", "Published File Type")),
        "Task" => Some(("content", entity_type)),
        _ => None,
    }
}

/// Identify entity types that require a Project field when they are created.
fn requires_project(entity_type: &str) -> bool {
    matches!(
        entity_type,
        "Asset"
            | "Shot"
            | "Version"
            | "Sequence"
            | "Episode"
            | "Playlist"
            | "PublishedFile"
            | "Composition"
            | "Level"
            | "Cut"
            | "CutItem"
            | "Performer"
            | "MocapPass"
            | "MocapSetup"
            | "MocapTake"
            | "MocapTakeRange"
            | "Routine"
            | "Task"
            | "Note"
            | "TimeLog"
            | "FilesystemLocation"
    )
}

/// Record the current maximum before a connection can be removed or an ID allocated.
fn initialize_id_sequence(transaction: &Transaction<'_>, name: &str) -> Result<(), ReadError> {
    transaction.execute_batch(
        "CREATE TABLE IF NOT EXISTS _fake_sg_id_sequences (
            entity_type TEXT PRIMARY KEY, last_id INTEGER NOT NULL
        )",
    )?;
    let maximum: i64 = transaction.query_row(
        &format!("SELECT COALESCE(MAX(id), 0) FROM {}", schema::quote(name)),
        [],
        |row| row.get(0),
    )?;
    transaction.execute(
        "INSERT INTO _fake_sg_id_sequences (entity_type, last_id) VALUES (?1, ?2)
         ON CONFLICT(entity_type) DO UPDATE SET last_id = MAX(last_id, excluded.last_id)",
        (name, maximum.max(0)),
    )?;
    Ok(())
}

/// Allocate an ID without reusing IDs of physically removed connection rows.
pub(super) fn next_id(transaction: &Transaction<'_>, name: &str) -> Result<i64, ReadError> {
    initialize_id_sequence(transaction, name)?;
    let previous: i64 = transaction.query_row(
        "SELECT last_id FROM _fake_sg_id_sequences WHERE entity_type = ?1",
        [name],
        |row| row.get(0),
    )?;
    let id = previous
        .checked_add(1)
        .ok_or_else(|| fault("Entity ID space exhausted"))?;
    transaction.execute(
        "UPDATE _fake_sg_id_sequences SET last_id = ?1 WHERE entity_type = ?2",
        (id, name),
    )?;
    Ok(id)
}

/// Resolve the caller's identity into connection-local context for reads and writes.
pub(super) fn initialize_actor(
    schema: &Schema,
    transaction: &Connection,
    claim: Option<&Claim>,
) -> Result<(), ReadError> {
    transaction.execute_batch(
        "CREATE TEMP TABLE _fake_sg_actor (entity_type TEXT NOT NULL, entity_id INTEGER NOT NULL)",
    )?;
    let Some(claim) = claim else {
        return Ok(());
    };
    let (kind, field, name) = match claim {
        Claim::Human(name) => ("HumanUser", "login", name),
        Claim::Script(name) => ("ApiUser", "firstname", name),
    };
    let Some(column) = schema
        .entities
        .get(kind)
        .and_then(|entity| entity.fields.get(field))
        .and_then(|field| field.storage.scalar_column())
    else {
        return Ok(());
    };
    let collation = if kind == "HumanUser" {
        " COLLATE NOCASE"
    } else {
        ""
    };
    let has_retirement: bool = transaction.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='_fake_sg_retired_entities')",
        [],
        |row| row.get(0),
    )?;
    let active = if has_retirement {
        " AND NOT EXISTS \
         (SELECT 1 FROM _fake_sg_retired_entities r WHERE r.entity_type = ?2 AND r.entity_id = u.id)"
    } else {
        " AND ?2 IS NOT NULL"
    };
    let mut statement = transaction.prepare(&format!(
        "SELECT id FROM {} u WHERE {} = ?1{collation}{active} ORDER BY id LIMIT 2",
        schema::quote(kind),
        schema::quote(column),
    ))?;
    let ids = statement
        .query_map((name, kind), |row| row.get::<_, i64>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    if ids.len() > 1 {
        return Err(fault("Caller identity matches more than one active user"));
    }
    if let Some(id) = ids.first() {
        transaction.execute("INSERT INTO _fake_sg_actor VALUES (?1, ?2)", (kind, id))?;
    }
    Ok(())
}

/// Mark a Reply's parent Note read for the caller after the Reply is written,
/// and auto-follow the parent Note for the Reply's HumanUser author on create.
fn mark_reply_note_read(
    entity: &schema::Entity,
    transaction: &Transaction<'_>,
    reply_id: i64,
    creating: bool,
) -> Result<(), ReadError> {
    let Some((kind_column, id_column)) = entity
        .fields
        .get("entity")
        .and_then(|field| field.storage.entity_columns())
    else {
        return Ok(());
    };
    let parent: (Option<String>, Option<i64>) = transaction.query_row(
        &format!(
            "SELECT {}, {} FROM \"Reply\" WHERE id = ?1",
            schema::quote(kind_column),
            schema::quote(id_column)
        ),
        [reply_id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    if let (Some(kind), Some(note_id)) = parent
        && kind == "Note"
    {
        super::user_state::set(transaction, "Note", note_id, "read_by_current_user", true)?;
        if creating
            && let Some((user_type_col, user_id_col)) = entity
                .fields
                .get("user")
                .and_then(|field| field.storage.entity_columns())
        {
            let reply_user: (Option<String>, Option<i64>) = transaction.query_row(
                &format!(
                    "SELECT {}, {} FROM \"Reply\" WHERE id = ?1",
                    schema::quote(user_type_col),
                    schema::quote(user_id_col)
                ),
                [reply_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?;
            if let (Some(user_kind), Some(user_id)) = reply_user
                && user_kind == "HumanUser"
            {
                super::follow::add_follow(transaction, user_id, "Note", note_id)?;
            }
        }
    }
    Ok(())
}

/// Read the optional caller identity shared by this transaction's nested writes.
fn current_actor(transaction: &Transaction<'_>) -> Result<Option<(String, i64)>, ReadError> {
    Ok(transaction
        .query_row(
            "SELECT entity_type, entity_id FROM _fake_sg_actor",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?)
}

/// Execute a mutation in an immediate transaction so concurrent writes serialize.
pub(super) fn write(
    schema: &Schema,
    path: &Path,
    method: &str,
    params: Option<&Value>,
    origin: Option<&str>,
    claim: Option<&Claim>,
    session_uuid: Option<&str>,
) -> Result<Value, ReadError> {
    let mut database = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    database.busy_timeout(Duration::from_secs(5))?;
    let transaction = database.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let params = params.ok_or_else(|| fault("Missing mutation parameters"))?;
    transaction.execute_batch("SAVEPOINT fake_sg_mutation")?;
    let mut kept_tags = false;
    let result = crate::schema_clone::records::ensure_connection_constraints(schema, &transaction)
        .map_err(ReadError::from)
        .and_then(|()| initialize_actor(schema, &transaction, claim))
        .and_then(|()| super::event_log::initialize_session(&transaction, session_uuid))
        .and_then(|()| super::user_state::ensure_table(&transaction))
        .and_then(|()| super::user_state::initialize(&transaction))
        .and_then(|()| {
            kept_tags = keep_tag_list_tags(schema, &transaction, method, params)?;
            transaction.execute_batch("SAVEPOINT fake_sg_request")?;
            mutate(schema, &transaction, method, params, origin)
        });
    match result {
        Ok(result) => {
            transaction.execute_batch("RELEASE fake_sg_request; RELEASE fake_sg_mutation")?;
            transaction.commit()?;
            Ok(result)
        }
        Err(error) => {
            let sequences = sequence_values(&transaction)?;
            transaction.execute_batch(if kept_tags {
                // Keep the `tag_list` Tags the source would already have saved.
                "ROLLBACK TO fake_sg_request; RELEASE fake_sg_request; RELEASE fake_sg_mutation"
            } else {
                "ROLLBACK TO fake_sg_mutation; RELEASE fake_sg_mutation"
            })?;
            if !sequences.is_empty() {
                transaction.execute_batch(
                    "CREATE TABLE IF NOT EXISTS _fake_sg_id_sequences (
                        entity_type TEXT PRIMARY KEY, last_id INTEGER NOT NULL
                    )",
                )?;
                for (name, last_id) in &sequences {
                    transaction.execute(
                        "INSERT INTO _fake_sg_id_sequences (entity_type, last_id) VALUES (?1, ?2)
                         ON CONFLICT(entity_type) DO UPDATE SET last_id = MAX(last_id, excluded.last_id)",
                        (name, last_id),
                    )?;
                }
            }
            if kept_tags || !sequences.is_empty() {
                transaction.commit()?;
            }
            Err(error)
        }
    }
}

/// Update a studio, project, or user work schedule for one date in an immediate transaction.
pub(super) fn work_schedule_update(
    schema: &Schema,
    path: &Path,
    params: Option<&Value>,
    claim: Option<&Claim>,
    session_uuid: Option<&str>,
) -> Result<Value, ReadError> {
    let mut database = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    database.busy_timeout(Duration::from_secs(5))?;
    let transaction = database.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let params = params.ok_or_else(|| fault("Missing work_schedule_update parameters"))?;
    transaction.execute_batch("SAVEPOINT fake_sg_mutation")?;
    let result = crate::schema_clone::records::ensure_connection_constraints(schema, &transaction)
        .map_err(ReadError::from)
        .and_then(|()| initialize_actor(schema, &transaction, claim))
        .and_then(|()| super::event_log::initialize_session(&transaction, session_uuid))
        .and_then(|()| apply_work_schedule_update(schema, &transaction, params));
    match result {
        Ok(result) => {
            transaction.execute_batch("RELEASE fake_sg_mutation")?;
            transaction.commit()?;
            Ok(result)
        }
        Err(error) => {
            let sequences = sequence_values(&transaction)?;
            transaction.execute_batch("ROLLBACK TO fake_sg_mutation; RELEASE fake_sg_mutation")?;
            if !sequences.is_empty() {
                transaction.execute_batch(
                    "CREATE TABLE IF NOT EXISTS _fake_sg_id_sequences (
                        entity_type TEXT PRIMARY KEY, last_id INTEGER NOT NULL
                    )",
                )?;
                for (name, last_id) in sequences {
                    transaction.execute(
                        "INSERT INTO _fake_sg_id_sequences (entity_type, last_id) VALUES (?1, ?2)
                         ON CONFLICT(entity_type) DO UPDATE SET last_id = MAX(last_id, excluded.last_id)",
                        (name, last_id),
                    )?;
                }
                transaction.commit()?;
            }
            Err(error)
        }
    }
}

/// Apply one `work_schedule_update` inside an active write transaction.
fn apply_work_schedule_update(
    schema: &Schema,
    transaction: &Transaction<'_>,
    params: &Value,
) -> Result<Value, ReadError> {
    let prefs = SitePreferences::load(transaction);
    let request = super::schedule::parse_work_schedule_update(
        params,
        prefs.field_to_recalculate_on_task_schedule_changes(),
    )?;
    let has_settings: bool = transaction.query_row(
        "SELECT COUNT(*) = 2 FROM sqlite_master WHERE type = 'table' AND name IN \
         ('_fake_sg_site_preferences', '_fake_sg_global_workday_rules')",
        [],
        |row| row.get(0),
    )?;
    if !has_settings {
        return Err(fault(
            "work_schedule_update requires cloned workday settings",
        ));
    }
    let complete: bool = transaction
        .query_row(
            "SELECT value = 1 FROM _fake_sg_site_preferences WHERE name = 'workday_rules_complete'",
            [],
            |row| row.get(0),
        )
        .optional()?
        .ok_or_else(|| fault("work_schedule_update requires complete workday settings"))?;
    if !complete {
        return Err(fault(
            "work_schedule_update requires a full-data clone of workday rules",
        ));
    }
    if let Some(project_id) = request.project_id {
        let exists: bool = transaction.query_row(
            "SELECT EXISTS(SELECT 1 FROM \"Project\" WHERE id = ?1)",
            [project_id],
            |row| row.get(0),
        )?;
        if !exists {
            return Err(fault(format!(
                "Invalid project: project [{project_id}] does not exist."
            )));
        }
    }
    if let Some(user_id) = request.user_id {
        let active: bool = transaction.query_row(
            "SELECT EXISTS(SELECT 1 FROM \"HumanUser\" u WHERE u.id = ?1 \
             AND NOT EXISTS (SELECT 1 FROM _fake_sg_retired_entities r \
                 WHERE r.entity_type = 'HumanUser' AND r.entity_id = u.id))",
            [user_id],
            |row| row.get(0),
        )?;
        if !active {
            return Err(fault(
                "Invalid field value, update failed [5 - Update failed for [WorkDayRule.user]: Value is not legal.]",
            ));
        }
    }
    // The source replaces the day's rule, so even changing an existing day
    // needs `create_entity` on WorkDayRule; its fault names no rule.
    if let Some(permissions) = super::permissions::ReadPermissions::load(schema, transaction)?
        && !permissions.entity_allows("create_entity", "WorkDayRule")?
    {
        return Err(fault(
            "Entity of type WorkDayRule cannot be created by this user.",
        ));
    }
    let weekday = super::schedule::weekday_of_date(transaction, request.date)?;
    super::schedule::retire_matching_schedule_rules(
        schema,
        transaction,
        request.date,
        request.project_id,
        request.user_id,
    )?;
    let mut fields = vec![
        json!({"field_name": "day_of_week", "value": weekday}),
        json!({"field_name": "working", "value": request.working}),
        json!({"field_name": "start_date", "value": request.date}),
        json!({"field_name": "end_date", "value": request.date}),
        json!({"field_name": "precedence", "value": 1}),
    ];
    if let Some(description) = request.description {
        fields.push(json!({"field_name": "description", "value": description}));
    }
    if let Some(project_id) = request.project_id {
        fields
            .push(json!({"field_name": "project", "value": {"type": "Project", "id": project_id}}));
    }
    if let Some(user_id) = request.user_id {
        fields.push(json!({"field_name": "user", "value": {"type": "HumanUser", "id": user_id}}));
    }
    let created = create_with_schedule_mode(
        schema,
        transaction,
        &json!({
            "type": "WorkDayRule",
            "fields": fields,
            "return_fields": ["description", "project", "user"],
        }),
        request.mode,
        false,
    )?;
    Ok(json!({
        "date": request.date,
        "working": request.working,
        "description": created.get("description").cloned().unwrap_or(Value::Null),
        "project": created.get("project").cloned().unwrap_or(Value::Null),
        "user": created.get("user").cloned().unwrap_or(Value::Null),
    }))
}

/// Create an uploaded Attachment and its optional owner field atomically.
pub(super) fn upload(
    schema: &Schema,
    path: &Path,
    upload: super::upload::Upload,
    claim: Option<&Claim>,
) -> Result<i64, ReadError> {
    let mut database = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    database.busy_timeout(Duration::from_secs(5))?;
    let transaction = database.transaction_with_behavior(TransactionBehavior::Immediate)?;
    crate::schema_clone::records::ensure_connection_constraints(schema, &transaction)?;
    initialize_actor(schema, &transaction, claim)?;
    let owner = schema
        .entities
        .get(&upload.entity_type)
        .filter(|entity| entity.official_schema.is_some())
        .ok_or_else(|| fault("Unknown upload entity type"))?;
    let exists: bool = transaction.query_row(
        &format!(
            "SELECT EXISTS(SELECT 1 FROM {} WHERE id = ?1)",
            schema::quote(&upload.entity_type)
        ),
        [upload.entity_id],
        |row| row.get(0),
    )?;
    if !exists {
        return Err(fault("Upload owner does not exist"));
    }
    let target_column = if let Some(name) = &upload.field_name {
        let field = owner
            .fields
            .get(name)
            .ok_or_else(|| fault("Upload field does not exist"))?;
        if !matches!(field.data_type, FieldType::Url(_))
            || field
                .official_schema()
                .and_then(|schema| schema.get("editable"))
                .and_then(|editable| editable.get("value"))
                .and_then(Value::as_bool)
                == Some(false)
        {
            return Err(fault("Upload field is not an editable URL field"));
        }
        Some(
            field
                .storage
                .scalar_column()
                .ok_or_else(|| fault("Upload field storage is unavailable"))?,
        )
    } else {
        None
    };
    let project = attachment_project(
        schema,
        &transaction,
        &upload.entity_type,
        upload.entity_id,
        &[],
    )?;
    let mut fields = vec![json!({
        "field_name": "attachment_links",
        "value": [{"type": upload.entity_type, "id": upload.entity_id}]
    })];
    if let Some(project) = project {
        fields.push(json!({"field_name": "project", "value": project}));
    }
    if let Some(tag_list) = &upload.tag_list {
        let tags = upload_tags(schema, &transaction, tag_list)?;
        fields.push(json!({"field_name": "tags", "value": tags}));
    }
    let result = create(
        schema,
        &transaction,
        &json!({"type": "Attachment", "fields": fields}),
        false,
    )?;
    let id = result
        .get("id")
        .and_then(Value::as_i64)
        .ok_or_else(|| fault("Created Attachment has no ID"))?;
    let attachment = schema
        .entities
        .get("Attachment")
        .ok_or_else(|| fault("Attachment schema is unavailable"))?;
    let file_column = attachment
        .fields
        .get("this_file")
        .and_then(|field| field.storage.scalar_column())
        .ok_or_else(|| fault("Attachment file storage is unavailable"))?;
    let value = json!({
        "url": super::upload::stored_url(id), "name": upload.display_name,
        "content_type": upload.content_type, "link_type": "upload",
        "type": "Attachment", "id": id,
    })
    .to_string();
    transaction.execute(
        &format!(
            "UPDATE \"Attachment\" SET {} = ?1 WHERE id = ?2",
            schema::quote(file_column)
        ),
        (&value, id),
    )?;
    let column = attachment
        .fields
        .get("file_size")
        .and_then(|field| field.storage.scalar_column())
        .ok_or_else(|| fault("Attachment file size storage is unavailable"))?;
    let size = i64::try_from(upload.bytes.len()).map_err(|_| fault("Upload file is too large"))?;
    transaction.execute(
        &format!(
            "UPDATE \"Attachment\" SET {} = ?1 WHERE id = ?2",
            schema::quote(column)
        ),
        (size, id),
    )?;
    if let Some(created_at) = &upload.created_at {
        let column = attachment
            .fields
            .get("created_at")
            .and_then(|field| field.storage.scalar_column())
            .ok_or_else(|| fault("Attachment creation time storage is unavailable"))?;
        let (seconds, suffix) = created_at
            .split_at_checked(19)
            .ok_or_else(|| fault("Invalid upload creation time"))?;
        let suffix = if let Some(fraction) = suffix.strip_prefix('.') {
            let digits = fraction.bytes().take_while(u8::is_ascii_digit).count();
            if digits == 0 {
                return Err(fault("Invalid upload creation time"));
            }
            &fraction[digits..]
        } else {
            suffix
        };
        let value = format!("{seconds}{suffix}");
        let normalized: Option<String> = transaction.query_row(
            "SELECT strftime('%Y-%m-%dT%H:%M:%SZ', ?1)",
            [value],
            |row| row.get(0),
        )?;
        let normalized = normalized
            .filter(|value| super::read::valid_datetime(value))
            .ok_or_else(|| fault("Invalid upload creation time"))?;
        transaction.execute(
            &format!(
                "UPDATE \"Attachment\" SET {} = ?1 WHERE id = ?2",
                schema::quote(column)
            ),
            (normalized, id),
        )?;
    }
    if let Some(column) = target_column {
        transaction.execute(
            &format!(
                "UPDATE {} SET {} = ?1 WHERE id = ?2",
                schema::quote(&upload.entity_type),
                schema::quote(column)
            ),
            (&value, upload.entity_id),
        )?;
        touch_updated_at(owner, &transaction, &upload.entity_type, upload.entity_id)?;
    }
    transaction.execute_batch(
        "CREATE TABLE IF NOT EXISTS _fake_sg_uploads (
            attachment_id INTEGER PRIMARY KEY, content_type TEXT NOT NULL, contents BLOB NOT NULL
        )",
    )?;
    transaction.execute(
        "INSERT INTO _fake_sg_uploads (attachment_id, content_type, contents) VALUES (?1, ?2, ?3)",
        (id, upload.content_type, upload.bytes),
    )?;
    transaction.commit()?;
    Ok(id)
}

/// Store a thumbnail and atomically set its entity image field.
pub(super) fn upload_thumbnail(
    schema: &Schema,
    path: &Path,
    thumbnail: super::upload::Thumbnail,
    claim: Option<&Claim>,
) -> Result<i64, ReadError> {
    let mut database = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    database.busy_timeout(Duration::from_secs(5))?;
    let transaction = database.transaction_with_behavior(TransactionBehavior::Immediate)?;
    crate::schema_clone::records::ensure_connection_constraints(schema, &transaction)?;
    initialize_actor(schema, &transaction, claim)?;
    let entity = schema
        .entities
        .get(&thumbnail.entity_type)
        .filter(|entity| entity.official_schema.is_some())
        .ok_or_else(|| fault("Unknown thumbnail entity type"))?;
    let name = if thumbnail.filmstrip {
        "filmstrip_image"
    } else {
        "image"
    };
    let field = entity
        .fields
        .get(name)
        .filter(|field| matches!(field.data_type, FieldType::Image(_)))
        .ok_or_else(|| fault("Thumbnail field is unavailable"))?;
    let column = field
        .storage
        .scalar_column()
        .ok_or_else(|| fault("Thumbnail storage is unavailable"))?;
    let exists: bool = transaction.query_row(
        &format!("SELECT EXISTS(SELECT 1 FROM {} e WHERE e.id = ?1 \
         AND NOT EXISTS (SELECT 1 FROM _fake_sg_retired_entities r WHERE r.entity_type = ?2 AND r.entity_id = e.id))",
         schema::quote(&thumbnail.entity_type)),
        (&thumbnail.entity_id, &thumbnail.entity_type),
        |row| row.get(0),
    )?;
    if !exists {
        return Err(fault("Thumbnail owner does not exist or is retired"));
    }
    transaction.execute_batch(
        "CREATE TABLE IF NOT EXISTS _fake_sg_thumbnails (
            id INTEGER PRIMARY KEY AUTOINCREMENT, entity_type TEXT NOT NULL, entity_id INTEGER NOT NULL,
            filmstrip INTEGER NOT NULL, content_type TEXT NOT NULL, contents BLOB NOT NULL
        )",
    )?;
    transaction.execute(
        "INSERT INTO _fake_sg_thumbnails (entity_type, entity_id, filmstrip, content_type, contents) VALUES (?1, ?2, ?3, ?4, ?5)",
        (&thumbnail.entity_type, thumbnail.entity_id, thumbnail.filmstrip, &thumbnail.content_type, &thumbnail.bytes),
    )?;
    let id = transaction.last_insert_rowid();
    let old_url: Option<String> = transaction
        .query_row(
            &format!(
                "SELECT {} FROM {} WHERE id = ?1",
                schema::quote(column),
                schema::quote(&thumbnail.entity_type)
            ),
            [thumbnail.entity_id],
            |row| row.get(0),
        )
        .optional()?
        .flatten();
    let old_val = old_url
        .as_deref()
        .and_then(|u| u.rsplit('/').next())
        .and_then(|s| s.parse::<i64>().ok())
        .map_or(Value::Null, |v| json!(v));
    let url = super::upload::stored_thumbnail_url(
        id,
        &thumbnail.entity_type,
        thumbnail.entity_id,
        thumbnail.filmstrip,
    );
    transaction.execute(
        &format!(
            "UPDATE {} SET {} = ?1 WHERE id = ?2",
            schema::quote(&thumbnail.entity_type),
            schema::quote(column)
        ),
        (&url, thumbnail.entity_id),
    )?;
    touch_updated_at(
        entity,
        &transaction,
        &thumbnail.entity_type,
        thumbnail.entity_id,
    )?;
    super::event_log::log_image_change(
        schema,
        &transaction,
        &thumbnail.entity_type,
        thumbnail.entity_id,
        name,
        old_val,
        json!(id),
        old_url.as_deref().unwrap_or(""),
        &url,
    )?;
    transaction.commit()?;
    Ok(id)
}

/// Find the image column for an active thumbnail owner.
fn thumbnail_owner<'a>(
    schema: &'a Schema,
    transaction: &Transaction<'_>,
    entity_type: &str,
    id: i64,
    filmstrip: bool,
) -> Result<(&'a schema::Entity, &'a str), ReadError> {
    let entity = schema
        .entities
        .get(entity_type)
        .filter(|entity| entity.official_schema.is_some())
        .ok_or_else(|| fault("Unknown thumbnail entity type"))?;
    let name = if filmstrip {
        "filmstrip_image"
    } else {
        "image"
    };
    let column = entity
        .fields
        .get(name)
        .filter(|field| matches!(field.data_type, FieldType::Image(_)))
        .and_then(|field| field.storage.scalar_column())
        .ok_or_else(|| fault("Thumbnail field is unavailable"))?;
    let exists: bool = transaction.query_row(
        &format!(
            "SELECT EXISTS(SELECT 1 FROM {} e WHERE e.id = ?1 \
             AND NOT EXISTS (SELECT 1 FROM _fake_sg_retired_entities r WHERE r.entity_type = ?2 AND r.entity_id = e.id))",
            schema::quote(entity_type)
        ),
        (id, entity_type),
        |row| row.get(0),
    )?;
    if !exists {
        return Err(fault("Thumbnail owner does not exist or is retired"));
    }
    Ok((entity, column))
}

/// Share a thumbnail atomically, retaining filmstrip bytes and the original thumbnail ID.
pub(super) fn share_thumbnail(
    schema: &Schema,
    path: &Path,
    source: (String, i64),
    targets: Vec<(String, i64)>,
    filmstrip: bool,
    claim: Option<&Claim>,
) -> Result<Option<i64>, ReadError> {
    let mut database = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    database.busy_timeout(Duration::from_secs(5))?;
    let transaction = database.transaction_with_behavior(TransactionBehavior::Immediate)?;
    crate::schema_clone::records::ensure_connection_constraints(schema, &transaction)?;
    initialize_actor(schema, &transaction, claim)?;
    let (_, source_column) = thumbnail_owner(schema, &transaction, &source.0, source.1, filmstrip)?;
    let source_url: Option<String> = transaction.query_row(
        &format!(
            "SELECT {} FROM {} WHERE id = ?1",
            schema::quote(source_column),
            schema::quote(&source.0)
        ),
        [source.1],
        |row| row.get(0),
    )?;
    for (entity_type, id) in &targets {
        thumbnail_owner(schema, &transaction, entity_type, *id, filmstrip)?;
    }
    let mut film = None;
    let thumbnail_id = if source_url.is_none() {
        None
    } else if filmstrip {
        if source_url.as_deref()
            != Some(super::upload::stored_thumbnail_url(0, &source.0, source.1, true).as_str())
        {
            return Err(fault("Source filmstrip bytes are unavailable"));
        }
        let stored: bool = transaction.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = '_fake_sg_thumbnails')",
            [],
            |row| row.get(0),
        )?;
        if !stored {
            return Err(fault("Source filmstrip bytes are unavailable"));
        }
        transaction.execute_batch(
            "CREATE TABLE IF NOT EXISTS _fake_sg_shared_filmstrip_origins (
                thumbnail_id INTEGER PRIMARY KEY, source_thumbnail_id INTEGER NOT NULL
            )",
        )?;
        let value: Option<(i64, String, Vec<u8>)> = transaction
            .query_row(
                "SELECT COALESCE(o.source_thumbnail_id, t.id), t.content_type, t.contents \
                 FROM _fake_sg_thumbnails t LEFT JOIN _fake_sg_shared_filmstrip_origins o ON o.thumbnail_id = t.id \
                 WHERE t.entity_type = ?1 AND t.entity_id = ?2 AND t.filmstrip = 1 ORDER BY t.id DESC LIMIT 1",
                (&source.0, source.1),
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?;
        let (id, content_type, bytes) =
            value.ok_or_else(|| fault("Source filmstrip bytes are unavailable"))?;
        film = Some((content_type, bytes));
        Some(id)
    } else {
        let url = source_url
            .as_deref()
            .ok_or_else(|| fault("Source thumbnail is unavailable"))?;
        let id = url
            .split('?')
            .next()
            .and_then(|url| url.rsplit('/').next())
            .and_then(|id| id.parse::<i64>().ok())
            .filter(|id| *id > 0)
            .ok_or_else(|| fault("Source thumbnail ID is unavailable"))?;
        Some(id)
    };
    for (entity_type, id) in &targets {
        let (entity, column) = thumbnail_owner(schema, &transaction, entity_type, *id, filmstrip)?;
        let target_url = if let Some((content_type, bytes)) = &film {
            transaction.execute(
                "INSERT INTO _fake_sg_thumbnails (entity_type, entity_id, filmstrip, content_type, contents) VALUES (?1, ?2, 1, ?3, ?4)",
                (entity_type, id, content_type, bytes),
            )?;
            let stored_id = transaction.last_insert_rowid();
            transaction.execute(
                "INSERT INTO _fake_sg_shared_filmstrip_origins (thumbnail_id, source_thumbnail_id) VALUES (?1, ?2)",
                (stored_id, thumbnail_id),
            )?;
            Some(super::upload::stored_thumbnail_url(
                stored_id,
                entity_type,
                *id,
                true,
            ))
        } else {
            source_url.clone()
        };
        transaction.execute(
            &format!(
                "UPDATE {} SET {} = ?1 WHERE id = ?2",
                schema::quote(entity_type),
                schema::quote(column)
            ),
            (&target_url, id),
        )?;
        touch_updated_at(entity, &transaction, entity_type, *id)?;
    }
    transaction.commit()?;
    Ok(thumbnail_id)
}

/// Find or create the active, case-insensitive tags named in an upload form.
fn upload_tags(
    schema: &Schema,
    transaction: &Transaction<'_>,
    tag_list: &str,
) -> Result<Vec<Value>, ReadError> {
    let tag = schema
        .entities
        .get("Tag")
        .ok_or_else(|| fault("Tag schema is unavailable"))?;
    let name_column = tag
        .fields
        .get("name")
        .and_then(|field| field.storage.scalar_column())
        .ok_or_else(|| fault("Tag name storage is unavailable"))?;
    let mut ids = std::collections::BTreeSet::new();
    let mut links = Vec::new();
    let mut names = Vec::<&str>::new();
    for name in tag_list
        .split(',')
        .map(str::trim)
        .filter(|name| !name.is_empty())
    {
        if let Some(previous) = names
            .iter_mut()
            .find(|previous| previous.eq_ignore_ascii_case(name))
        {
            *previous = name;
        } else {
            names.push(name);
        }
    }
    for name in names {
        let existing: Option<i64> = transaction.query_row(
            &format!(
                "SELECT t.id FROM \"Tag\" t WHERE t.{} = ?1 COLLATE NOCASE \
                 AND NOT EXISTS (SELECT 1 FROM _fake_sg_retired_entities r WHERE r.entity_type = 'Tag' AND r.entity_id = t.id) ORDER BY t.id LIMIT 1",
                schema::quote(name_column)
            ),
            [name],
            |row| row.get(0),
        ).optional()?;
        let id = if let Some(id) = existing {
            id
        } else {
            let result = create(
                schema,
                transaction,
                &json!({
                    "type": "Tag", "fields": [{"field_name": "name", "value": name}]
                }),
                false,
            )?;
            result
                .get("id")
                .and_then(Value::as_i64)
                .ok_or_else(|| fault("Created Tag has no ID"))?
        };
        if ids.insert(id) {
            links.push(json!({"type": "Tag", "id": id}));
        }
    }
    Ok(links)
}

/// Snapshot allocated IDs before rolling back entity changes inside the outer write lock.
fn sequence_values(transaction: &Transaction<'_>) -> Result<Vec<(String, i64)>, ReadError> {
    let exists: bool = transaction.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = '_fake_sg_id_sequences')",
        [],
        |row| row.get(0),
    )?;
    if !exists {
        return Ok(Vec::new());
    }
    let mut statement =
        transaction.prepare("SELECT entity_type, last_id FROM _fake_sg_id_sequences")?;
    Ok(statement
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<Result<Vec<_>, _>>()?)
}

/// Reject assigning one of this server's uploaded files through a URL mutation.
fn reject_uploaded_urls(
    schema: &Schema,
    transaction: &Transaction<'_>,
    params: &Value,
    origin: Option<&str>,
) -> Result<(), ReadError> {
    let Some(entity) = params
        .get("type")
        .and_then(Value::as_str)
        .and_then(|name| schema.entities.get(name))
    else {
        return Ok(());
    };
    let Some(fields) = params.get("fields").and_then(Value::as_array) else {
        return Ok(());
    };
    let Some(origin) = origin.and_then(|origin| reqwest::Url::parse(origin).ok()) else {
        return Ok(());
    };
    for entry in fields {
        let Some(field) = entry
            .get("field_name")
            .and_then(Value::as_str)
            .and_then(|name| entity.fields.get(name))
        else {
            continue;
        };
        if !matches!(field.data_type, FieldType::Url(_)) {
            continue;
        }
        let Some(value) = entry.get("value") else {
            continue;
        };
        let Some(url) = value
            .get("url")
            .and_then(Value::as_str)
            .and_then(|url| reqwest::Url::parse(url).ok())
        else {
            continue;
        };
        if url.scheme() != origin.scheme()
            || url.host() != origin.host()
            || url.port_or_known_default() != origin.port_or_known_default()
        {
            continue;
        }
        let Some(id) = url
            .path()
            .strip_prefix("/file_serve/attachment/")
            .and_then(|path| path.split('/').next())
            .and_then(|id| id.parse::<i64>().ok())
        else {
            continue;
        };
        let has_uploads: bool = transaction.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = '_fake_sg_uploads')",
            [],
            |row| row.get(0),
        )?;
        if has_uploads
            && transaction.query_row(
                "SELECT EXISTS(SELECT 1 FROM _fake_sg_uploads WHERE attachment_id = ?1)",
                [id],
                |row| row.get::<_, bool>(0),
            )?
        {
            return Err(fault(format!(
                "API update() url hash string 'url' can't refer to an uploaded file:\n{}",
                super::read::ruby_value(value)
            )));
        }
    }
    Ok(())
}

/// Apply a single mutation within its caller's transaction.
fn mutate(
    schema: &Schema,
    transaction: &Transaction<'_>,
    method: &str,
    params: &Value,
    origin: Option<&str>,
) -> Result<Value, ReadError> {
    if matches!(method, "create" | "update") {
        reject_uploaded_urls(schema, transaction, params, origin)?;
    }
    let result = match method {
        "delete" | "revive" => retire(schema, transaction, method, params),
        "update" => update(schema, transaction, params, false, true),
        "create" => create(schema, transaction, params, true),
        "batch" => batch(schema, transaction, params, origin),
        _ => Err(fault(format!("Mutation {method:?} is not implemented"))),
    };
    match result {
        Err(ReadError::Internal(error)) if error.downcast_ref::<rusqlite::Error>().is_some_and(|error| {
            matches!(error, rusqlite::Error::SqliteFailure(_, Some(message)) if message == "_fake_sg_duplicate_connection")
        }) => {
            let name = params.get("type").and_then(Value::as_str).unwrap_or("");
            let message = match method {
                "create" => format!("API create() CRUD ERROR #6: Create failed for [{name}]: Validation failed: There is already a connection between the entities."),
                "revive" => format!(
                    "API revive() CRUD ERROR #10: Revive failed for [{name} with id={}]: Can't unretire the entity because a field has a non-unique value for a unique index: {}",
                    params.get("id").and_then(Value::as_i64).unwrap_or_default(),
                    connection_unique_index_name(name),
                ),
                _ => format!("API {method}() failed for [{name}]: There is already a connection between the entities."),
            };
            Err(fault(message))
        }
        other => other,
    }
}

/// Execute ordered batch requests in the shared transaction or roll them all back.
fn batch(
    schema: &Schema,
    transaction: &Transaction<'_>,
    params: &Value,
    origin: Option<&str>,
) -> Result<Value, ReadError> {
    let calls = params.as_array().ok_or_else(|| {
        fault(format!(
            "API batch() invalid/missing array method argument:\n{}",
            super::read::ruby_value(params)
        ))
    })?;
    let mut results = Vec::with_capacity(calls.len());
    for (index, call) in calls.iter().enumerate() {
        let method = call
            .get("request_type")
            .and_then(Value::as_str)
            .filter(|method| matches!(*method, "create" | "update" | "delete"))
            .ok_or_else(|| fault("Invalid batch request type"))?;
        // Faults echo each request without its batch-only request type.
        let mut request = call.clone();
        if let Some(object) = request.as_object_mut() {
            object.shift_remove("request_type");
        }
        match mutate(schema, transaction, method, &request, origin) {
            Ok(result) => results.push(result),
            Err(ReadError::Fault(message)) => {
                return Err(fault(format!(
                    "API batch() request with index {index} failed.  All requests rolled back.\n{message}"
                )));
            }
            Err(error) => return Err(error),
        }
    }
    Ok(Value::Array(results))
}

/// Create a record and project the requested fields before committing its transaction.
fn create(
    schema: &Schema,
    transaction: &Transaction<'_>,
    params: &Value,
    check_permissions: bool,
) -> Result<Value, ReadError> {
    create_with_schedule_mode(
        schema,
        transaction,
        params,
        super::schedule::RecalculateMode::DueDate,
        check_permissions,
    )
}

/// Create a record using the specified Task recalculation mode for new workday rules.
fn create_with_schedule_mode(
    schema: &Schema,
    transaction: &Transaction<'_>,
    params: &Value,
    schedule_mode: super::schedule::RecalculateMode,
    check_permissions: bool,
) -> Result<Value, ReadError> {
    let prefs = SitePreferences::load(transaction);
    let (translated, tag_list) = translate_tag_list(schema, transaction, params, &prefs)?;
    let params = &translated;
    let (name, entity) = request_entity(schema, &prefs, "create", params)?;
    let has_fields = params.get("fields").is_some();
    let fields = match params.get("fields") {
        None => &[][..],
        Some(Value::Array(fields)) if !fields.is_empty() => fields.as_slice(),
        Some(_) => {
            return Err(fault(format!(
                "API create() invalid/missing array 'fields':\n{}",
                super::read::ruby_value(params)
            )));
        }
    };
    validate_fields(schema, "create", name, entity, fields)?;
    if name == "Note"
        && fields.iter().any(|entry| {
            entry.get("field_name").and_then(Value::as_str) == Some("client_note")
                && entry.get("value") == Some(&Value::Bool(true))
        })
    {
        return Err(fault(
            "API create() Client Notes can not be created through the API",
        ));
    }
    let requested = match params.get("return_fields") {
        None => &[][..],
        Some(Value::Array(fields)) if !fields.is_empty() => fields.as_slice(),
        Some(_) => {
            return Err(fault(format!(
                "API create() invalid/missing array 'return_fields':\n{}",
                super::read::ruby_value(params)
            )));
        }
    };
    let mut return_fields = Vec::new();
    for value in requested {
        return_fields.push(
            value
                .as_str()
                .ok_or_else(|| fault("Invalid return field"))?
                .to_owned(),
        );
    }
    let mut supplied = std::collections::BTreeSet::new();
    for entry in fields {
        let field = entry
            .get("field_name")
            .and_then(Value::as_str)
            .ok_or_else(|| fault("Mutation field name must be a string"))?;
        if !supplied.insert(field) {
            return Err(fault("Duplicate mutation field"));
        }
        // The source reports translated `tag_list` writes as `tag_list`, not `tags`.
        let field = if tag_list && field == "tags" {
            "tag_list"
        } else {
            field
        };
        if !return_fields.iter().any(|existing| existing == field) {
            return_fields.push(field.to_owned());
        }
    }
    if name == "Department" && !supplied.contains("name") {
        return Err(fault(
            "API create() CRUD ERROR #6: Create failed for [Department]: Cannot set identifier field to empty. (Department)",
        ));
    }
    if requires_project(name)
        && !(name == "Task"
            && fields.iter().any(|entry| {
                entry.get("field_name").and_then(Value::as_str) == Some("task_template")
                    && entry.get("value").is_some_and(|value| !value.is_null())
            }))
        && !fields.iter().any(|entry| {
            entry.get("field_name").and_then(Value::as_str) == Some("project")
                && entry.get("value").is_some_and(|value| !value.is_null())
        })
    {
        let rendered = if !has_fields {
            "nil".to_owned()
        } else {
            let rendered = super::read::ruby_value(&Value::Array(fields.to_vec()));
            if rendered.chars().count() > 79 {
                format!(
                    "[{}]",
                    fields
                        .iter()
                        .map(super::read::ruby_value)
                        .collect::<Vec<_>>()
                        .join(",\n ")
                )
            } else {
                rendered
            }
        };
        return Err(fault(format!(
            "API create() missing 'project' attribute:\n{rendered}"
        )));
    }
    if check_permissions
        && let Some(permissions) = super::permissions::ReadPermissions::load(schema, transaction)?
    {
        let toolkit_event = name == "EventLogEntry"
            && fields.iter().any(|entry| {
                entry.get("field_name").and_then(Value::as_str) == Some("event_type")
                    && entry
                        .get("value")
                        .and_then(Value::as_str)
                        .is_some_and(|value| value.starts_with("Toolkit_"))
            });
        permissions.check_create(name, toolkit_event)?;
        if requires_project(name)
            && let Some(project_id) = fields.iter().find_map(|entry| {
                (entry.get("field_name").and_then(Value::as_str) == Some("project"))
                    .then(|| entry.get("value"))
                    .flatten()
                    .filter(|value| value.get("type").and_then(Value::as_str) == Some("Project"))
                    .and_then(|value| value.get("id").and_then(Value::as_i64))
            })
        {
            permissions.check_create_project(schema, transaction, project_id)?;
        }
    }
    let mut defaults = Vec::new();
    for (field_name, field) in &entity.fields {
        let Some(official) = field.official_schema() else {
            continue;
        };
        let editable = official
            .get("editable")
            .and_then(|value| value.get("value"))
            .and_then(Value::as_bool)
            == Some(true);
        let default = official
            .get("properties")
            .and_then(|value| value.get("default_value"))
            .and_then(|value| value.get("value"))
            .filter(|value| !value.is_null());
        let mandatory = official
            .get("mandatory")
            .and_then(|value| value.get("value"))
            .and_then(Value::as_bool)
            == Some(true);
        if editable
            && mandatory
            && default.is_none()
            && !supplied.contains(field_name.as_str())
            && generated_identifier(name).map(|(identifier, _)| identifier)
                != Some(field_name.as_str())
            && !(name == "HumanUser" && field_name == "name")
            && !(name == "Note" && field_name == "subject")
            && !(name == "Reply" && field_name == "content")
        {
            return Err(fault(format!(
                "Required field {name}.{field_name} is missing"
            )));
        }
        if !supplied.contains(field_name.as_str())
            && let Some(column) = field.storage.scalar_column()
        {
            if editable && let Some(value) = default {
                defaults.push((column, scalar_value(&field.data_type, value)?));
            } else if default.is_none() && matches!(field.data_type, FieldType::Checkbox(_)) {
                defaults.push((column, SqlValue::Integer(0)));
            }
        }
    }
    let table = schema::quote(name);
    let id = next_id(transaction, name)?;
    if let Some((identifier, label)) = generated_identifier(name)
        && !supplied.contains(identifier)
        && let Some(field) = entity.fields.get(identifier)
        && let Some(column) = field.storage.scalar_column()
        && !defaults.iter().any(|(existing, _)| *existing == column)
    {
        let value = SqlValue::Text(format!("New {label} {id}"));
        defaults.push((column, value.clone()));
        if name != "Department"
            && let Some(display) = entity
                .fields
                .get("cached_display_name")
                .and_then(|field| field.storage.scalar_column())
        {
            defaults.push((display, value));
        }
    }
    if name == "Task"
        && !supplied.contains("milestone")
        && let Some(column) = entity
            .fields
            .get("milestone")
            .and_then(|field| field.storage.scalar_column())
        && !defaults.iter().any(|(existing, _)| *existing == column)
    {
        defaults.push((column, SqlValue::Integer(0)));
    }
    if name == "Note"
        && let Some(column) = entity
            .fields
            .get("cached_display_name")
            .and_then(|field| field.storage.scalar_column())
        && !defaults.iter().any(|(existing, _)| *existing == column)
    {
        defaults.push((column, SqlValue::Text(String::new())));
    }
    if name == "Task"
        && !supplied.contains("color")
        && let Some(field) = entity.fields.get("color")
        && matches!(field.data_type, FieldType::Color(_))
        && let Some(column) = field.storage.scalar_column()
        && !defaults.iter().any(|(existing, _)| *existing == column)
    {
        defaults.push((column, SqlValue::Text("pipeline_step".to_owned())));
    }
    if name == "TaskDependency"
        && !supplied.contains("dependency_type")
        && let Some(column) = entity
            .fields
            .get("dependency_type")
            .and_then(|field| field.storage.scalar_column())
        && !defaults.iter().any(|(existing, _)| *existing == column)
    {
        defaults.push((
            column,
            SqlValue::Text(super::dependency::DEFAULT_TYPE.to_owned()),
        ));
    }
    if name == "TimeLog"
        && !supplied.contains("date")
        && let Some(field) = entity.fields.get("date")
        && matches!(field.data_type, FieldType::Date(_))
        && let Some(column) = field.storage.scalar_column()
        && !defaults.iter().any(|(existing, _)| *existing == column)
    {
        let today: String = transaction.query_row("SELECT date('now')", [], |row| row.get(0))?;
        defaults.push((column, SqlValue::Text(today)));
    }
    // A TimeLog without a description is described, and displayed, as a new log.
    if name == "TimeLog" && !supplied.contains("description") {
        for field_name in ["description", "cached_display_name"] {
            if let Some(column) = entity
                .fields
                .get(field_name)
                .and_then(|field| field.storage.scalar_column())
                && !defaults.iter().any(|(existing, _)| *existing == column)
            {
                defaults.push((column, SqlValue::Text("New Time Log".to_owned())));
            }
        }
    }
    if name == "Booking"
        && let Some(column) = entity
            .fields
            .get("cached_display_name")
            .and_then(|field| field.storage.scalar_column())
        && !defaults.iter().any(|(existing, _)| *existing == column)
    {
        defaults.push((column, SqlValue::Text(format!("Booking {id}"))));
    }
    if name == "ApiUser"
        && !supplied.contains("generate_event_log_entries")
        && let Some(column) = entity
            .fields
            .get("generate_event_log_entries")
            .and_then(|field| field.storage.scalar_column())
    {
        if let Some((_, existing)) = defaults.iter_mut().find(|(col, _)| *col == column) {
            *existing = SqlValue::Integer(1);
        } else {
            defaults.push((column, SqlValue::Integer(1)));
        }
    }
    if matches!(name, "HumanUser" | "ApiUser")
        && !supplied.contains("permission_rule_set")
        && let Some(role_id) = if name == "HumanUser" {
            prefs.user_default_permission_rule_set_id()
        } else {
            prefs.script_default_permission_rule_set_id()
        }
        && let Some((type_column, id_column)) = entity
            .fields
            .get("permission_rule_set")
            .and_then(|field| field.storage.entity_columns())
        && schema.entities.contains_key("PermissionRuleSet")
        && !defaults.iter().any(|(existing, _)| *existing == id_column)
    {
        let role_exists: bool = transaction.query_row(
            "SELECT EXISTS(SELECT 1 FROM \"PermissionRuleSet\" WHERE id = ?1) \
             AND NOT EXISTS(SELECT 1 FROM _fake_sg_retired_entities WHERE entity_type = 'PermissionRuleSet' AND entity_id = ?1)",
            [role_id],
            |row| row.get(0),
        )?;
        if role_exists {
            defaults.push((type_column, SqlValue::Text("PermissionRuleSet".to_owned())));
            defaults.push((id_column, SqlValue::Integer(role_id)));
        }
    }
    if matches!(name, "Note" | "Reply")
        && !supplied.contains("publish_status")
        && let Some(column) = entity
            .fields
            .get("publish_status")
            .and_then(|field| field.storage.scalar_column())
        && !defaults.iter().any(|(existing, _)| *existing == column)
    {
        defaults.push((column, SqlValue::Text("published".to_owned())));
    }
    if name == "Note"
        && let Some(column) = entity
            .fields
            .get("reply_content")
            .and_then(|field| field.storage.scalar_column())
        && !defaults.iter().any(|(existing, _)| *existing == column)
    {
        defaults.push((column, SqlValue::Text(NOTE_REPLY_CONTENT.to_owned())));
    }
    if name == "WorkDayRule" {
        if let Some(column) = entity
            .fields
            .get("cached_display_name")
            .and_then(|field| field.storage.scalar_column())
            && !defaults.iter().any(|(existing, _)| *existing == column)
        {
            defaults.push((column, SqlValue::Text("Work Day Rule".to_owned())));
        }
        for field_name in ["day_of_week", "working", "precedence"] {
            if !supplied.contains(field_name)
                && let Some(column) = entity
                    .fields
                    .get(field_name)
                    .and_then(|field| field.storage.scalar_column())
                && !defaults.iter().any(|(existing, _)| *existing == column)
            {
                defaults.push((column, SqlValue::Integer(0)));
            }
        }
    }
    if let Some((kind, actor_id)) = current_actor(transaction)? {
        for field_name in ["created_by", "updated_by", "user"] {
            if field_name == "user"
                && !matches!(name, "Version" | "Note" | "Reply")
                && !(name == "TimeLog" && kind == "HumanUser")
            {
                continue;
            }
            if supplied.contains(field_name) {
                continue;
            }
            let Some(field) = entity.fields.get(field_name) else {
                continue;
            };
            let FieldType::Entity(metadata) = &field.data_type else {
                continue;
            };
            if metadata
                .allowed_types()?
                .is_some_and(|types| !types.contains(&kind.as_str()))
            {
                continue;
            }
            if let Some((type_column, id_column)) = field.storage.entity_columns() {
                defaults.push((type_column, SqlValue::Text(kind.clone())));
                defaults.push((id_column, SqlValue::Integer(actor_id)));
            }
        }
    }
    let timestamp: String =
        transaction.query_row("SELECT strftime('%Y-%m-%dT%H:%M:%SZ', 'now')", [], |row| {
            row.get(0)
        })?;
    for field_name in ["created_at", "updated_at"] {
        if !supplied.contains(field_name)
            && let Some(field) = entity.fields.get(field_name)
            && matches!(field.data_type, FieldType::DateTime(_))
            && let Some(column) = field.storage.scalar_column()
            && !defaults.iter().any(|(existing, _)| *existing == column)
        {
            defaults.push((column, SqlValue::Text(timestamp.clone())));
        }
    }
    if !supplied.contains("uuid")
        && let Some(field) = entity.fields.get("uuid")
        && matches!(field.data_type, FieldType::Uuid(_))
        && let Some(column) = field.storage.scalar_column()
        && !defaults.iter().any(|(existing, _)| *existing == column)
    {
        defaults.push((column, SqlValue::Text(generated_uuid(name, id))));
    }
    let mut columns = vec!["id".to_owned()];
    let mut values = vec![SqlValue::Integer(id)];
    for (column, value) in defaults {
        columns.push(schema::quote(column));
        values.push(value);
    }
    transaction.execute(
        &format!(
            "INSERT INTO {table} ({}) VALUES ({})",
            columns.join(", "),
            vec!["?"; columns.len()].join(", ")
        ),
        params_from_iter(&values),
    )?;
    super::user_state::mark_created(transaction, name, id)?;
    if name == "Note"
        && let Some((kind, actor_id)) = current_actor(transaction)?
        && kind == "HumanUser"
    {
        super::follow::add_follow(transaction, actor_id, "Note", id)?;
    }
    let initial_project_id = fields.iter().find_map(|entry| {
        if entry.get("field_name").and_then(Value::as_str) == Some("project") {
            entry
                .get("value")
                .and_then(Value::as_object)
                .and_then(|obj| obj.get("id"))
                .and_then(Value::as_i64)
        } else {
            None
        }
    });
    let new_entity_event =
        super::event_log::log_entity_new(schema, transaction, name, id, initial_project_id)?;
    update(
        schema,
        transaction,
        &json!({"type":name, "id":id, "fields":fields}),
        true,
        check_permissions,
    )
    .map_err(|error| match error {
        ReadError::Fault(message) => {
            if let Some(detail) = message.strip_prefix("API update() CRUD ERROR #5: ") {
                fault(format!(
                    "API create() CRUD ERROR #6: Invalid field value, update failed [5 - {detail}]"
                ))
            } else {
                ReadError::Fault(message)
            }
        }
        other => other,
    })?;
    if matches!(name, "Note" | "Reply")
        && let Some(event_id) = new_entity_event
    {
        super::event_log::record_deferred_entity_activity(schema, transaction, event_id)?;
    }
    super::activity::record_entity_links_after_create(schema, transaction, name, id)?;
    // The source records the caller as the updater even when a create supplies one.
    if supplied.contains("updated_by")
        && let Some((kind, actor_id)) = current_actor(transaction)?
        && let Some((type_column, id_column)) = entity
            .fields
            .get("updated_by")
            .and_then(|field| field.storage.entity_columns())
    {
        transaction.execute(
            &format!(
                "UPDATE {table} SET {} = ?1, {} = ?2 WHERE id = ?3",
                schema::quote(type_column),
                schema::quote(id_column)
            ),
            (kind, actor_id, id),
        )?;
    }
    validate_connection_links(schema, transaction, name, id)?;
    if name == "Booking" {
        validate_booking_create(entity, transaction, id)?;
        if prefs.bookings_link_people_to_projects() {
            let new_pair = booking_user_project(entity, transaction, id)?;
            sync_booking_user_project(schema, transaction, None, new_pair)?;
        }
    }
    if name == "WorkDayRule" {
        recalculate_rule_tasks_with_mode(schema, transaction, id, true, schedule_mode)?;
    }
    let result = project(
        schema,
        transaction,
        name,
        id,
        return_fields.clone(),
        false,
        if check_permissions {
            super::read::VisibilityMode::CreateResult
        } else {
            super::read::VisibilityMode::Internal
        },
    )?;
    // The source lists the new ID first, then requested and supplied fields, then the type.
    let mut ordered = serde_json::Map::new();
    ordered.insert("id".to_owned(), json!(id));
    for field_name in return_fields
        .iter()
        .filter(|name| !matches!(name.as_str(), "id" | "type"))
    {
        if let Some(value) = result.get(field_name.as_str()) {
            ordered.insert(field_name.clone(), value.clone());
        }
    }
    ordered.insert("type".to_owned(), json!(name));
    Ok(Value::Object(ordered))
}

/// Generate a stable UUID for records and entity references.
pub(super) fn generated_uuid(entity_type: &str, id: i64) -> String {
    let digest = Sha256::digest(format!("fake-sg:{entity_type}:{id}").as_bytes());
    let mut bytes = [0; 16];
    bytes.copy_from_slice(&digest[..16]);
    bytes[6] = (bytes[6] & 0x0f) | 0x50;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    format!(
        "{:08x}-{:04x}-{:04x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        u32::from_be_bytes(bytes[0..4].try_into().expect("fixed UUID byte range")),
        u16::from_be_bytes(bytes[4..6].try_into().expect("fixed UUID byte range")),
        u16::from_be_bytes(bytes[6..8].try_into().expect("fixed UUID byte range")),
        bytes[8],
        bytes[9],
        bytes[10],
        bytes[11],
        bytes[12],
        bytes[13],
        bytes[14],
        bytes[15]
    )
}

/// Update affected task schedules and timestamps after a workday rule changes.
fn recalculate_rule_tasks(
    schema: &Schema,
    transaction: &Transaction<'_>,
    rule_id: i64,
    active: bool,
) -> Result<(), ReadError> {
    recalculate_rule_tasks_with_mode(
        schema,
        transaction,
        rule_id,
        active,
        super::schedule::RecalculateMode::DueDate,
    )
}

/// Update affected task schedules and timestamps using the requested recalculation mode.
fn recalculate_rule_tasks_with_mode(
    schema: &Schema,
    transaction: &Transaction<'_>,
    rule_id: i64,
    active: bool,
    mode: super::schedule::RecalculateMode,
) -> Result<(), ReadError> {
    let task = schema
        .entities
        .get("Task")
        .ok_or_else(|| fault("Task schema is unavailable"))?;
    for task_id in
        super::schedule::recalculate_rule_with_mode(schema, transaction, rule_id, active, mode)?
    {
        touch_updated_at(task, transaction, "Task", task_id)?;
        super::dependency::cascade(schema, transaction, task_id)?;
    }
    Ok(())
}

/// Normalize source-compatible HumanUser names before comparing or storing them.
fn human_user_names(
    entity: &schema::Entity,
    transaction: &Transaction<'_>,
    id: i64,
    fields: &[Value],
    creating: bool,
) -> Result<Option<Vec<(&'static str, SqlValue)>>, ReadError> {
    let input = |name| -> Result<Option<&Value>, ReadError> {
        fields
            .iter()
            .find(|entry| entry.get("field_name").and_then(Value::as_str) == Some(name))
            .map(|entry| {
                entry
                    .get("value")
                    .ok_or_else(|| fault("Mutation field value is missing"))
            })
            .transpose()
    };
    let provided_name = input("name")?;
    let provided_first = input("firstname")?;
    let provided_last = input("lastname")?;
    if !creating && provided_name.is_none() && provided_first.is_none() && provided_last.is_none() {
        return Ok(None);
    }
    let method = if creating { "create" } else { "update" };
    for (name, value) in [
        ("name", provided_name),
        ("firstname", provided_first),
        ("lastname", provided_last),
    ] {
        if let Some(value) = value {
            let field = entity
                .fields
                .get(name)
                .ok_or_else(|| fault(format!("HumanUser.{name} is unavailable")))?;
            validate_scalar_input(method, "HumanUser", name, &field.data_type, value)?;
        }
    }
    let column = |name: &str| {
        entity
            .fields
            .get(name)
            .and_then(|field| field.storage.scalar_column())
            .map(schema::quote)
            .ok_or_else(|| fault(format!("HumanUser.{name} storage is unavailable")))
    };
    let (existing_first, existing_last): (Option<String>, Option<String>) = transaction.query_row(
        &format!(
            "SELECT {}, {} FROM {} WHERE id = ?1",
            column("firstname")?,
            column("lastname")?,
            schema::quote("HumanUser")
        ),
        [id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    let normalized = |value: &Value| {
        value.as_str().and_then(normalized_text).map(|value| {
            value
                .chars()
                .map(|character| {
                    if character.is_alphabetic()
                        || unicode_general_category::get_general_category(character)
                            == unicode_general_category::GeneralCategory::DecimalNumber
                        || matches!(character, ' ' | '.' | '\'' | '@' | '-')
                    {
                        character
                    } else {
                        '-'
                    }
                })
                .collect::<String>()
        })
    };
    let (name, first, last) = if let Some(value) = provided_name {
        let Some(name) = normalized(value) else {
            return Err(fault(if creating {
                "API create() CRUD ERROR #6: Create failed for [HumanUser]: undefined method 'split' for nil".to_owned()
            } else {
                "API update() CRUD ERROR #5: Update failed for [HumanUser.name]: undefined method 'split' for nil".to_owned()
            }));
        };
        let parts: Vec<_> = name.split_whitespace().collect();
        let (first, last) = if parts.len() == 1 {
            (Some(parts[0].to_owned()), None)
        } else {
            (
                Some(parts[..parts.len() - 1].join(" ")),
                Some(parts[parts.len() - 1].to_owned()),
            )
        };
        (name, first, last)
    } else {
        let first = match provided_first {
            Some(value) => normalized(value),
            None if creating => Some("New".to_owned()),
            None => existing_first,
        };
        let last = match provided_last {
            Some(value) => normalized(value),
            None if creating => {
                let mut random = [0_u8; 5];
                getrandom::fill(&mut random)
                    .map_err(|error| ReadError::Internal(Box::new(error)))?;
                let suffix: String = random.iter().map(|byte| format!("{byte:02x}")).collect();
                Some(format!("User {suffix}"))
            }
            None => existing_last,
        };
        let name = match (&first, &last) {
            (Some(first), Some(last)) => format!("{first} {last}"),
            (Some(first), None) => first.clone(),
            (None, Some(last)) => last.clone(),
            (None, None) => format!("Anonymous User #{id}"),
        };
        (name, first, last)
    };
    let mut result = vec![
        ("name", SqlValue::Text(name.clone())),
        ("firstname", first.map_or(SqlValue::Null, SqlValue::Text)),
        ("lastname", last.map_or(SqlValue::Null, SqlValue::Text)),
    ];
    if entity
        .fields
        .get("cached_display_name")
        .and_then(|field| field.storage.scalar_column())
        .is_some()
    {
        result.push(("cached_display_name", SqlValue::Text(name)));
    }
    Ok(Some(result))
}

/// Update supported scalar and single-entity fields and return their stored values.
fn update(
    schema: &Schema,
    transaction: &Transaction<'_>,
    params: &Value,
    creating: bool,
    check_permissions: bool,
) -> Result<Value, ReadError> {
    update_with(
        schema,
        transaction,
        params,
        creating,
        false,
        check_permissions,
    )
}

/// Move a Task to the start date its dependencies give it, without pinning it.
///
/// This uses the ordinary update so split, milestone, duration, and timestamp
/// rules apply, and so the Task's own dependent Tasks follow it.
pub(super) fn reschedule_task(
    schema: &Schema,
    transaction: &Transaction<'_>,
    id: i64,
    start: &str,
) -> Result<(), ReadError> {
    update_with(
        schema,
        transaction,
        &json!({"type": "Task", "id": id, "fields": [{"field_name": "start_date", "value": start}]}),
        false,
        true,
        false,
    )
    .map(|_| ())
}

/// Apply a create or update; `scheduled` marks moves made by Task dependencies.
fn update_with(
    schema: &Schema,
    transaction: &Transaction<'_>,
    params: &Value,
    creating: bool,
    scheduled: bool,
    check_permissions: bool,
) -> Result<Value, ReadError> {
    let method = if creating { "create" } else { "update" };
    let prefs = SitePreferences::load(transaction);
    // A create already translated `tag_list` before handing its fields here.
    let (translated, tag_list) = if creating {
        (params.clone(), false)
    } else {
        translate_tag_list(schema, transaction, params, &prefs)?
    };
    let params = &translated;
    let (name, entity) = request_entity(schema, &prefs, method, params)?;
    let id = request_id(method, params)?;
    let fields = params
        .get("fields")
        .and_then(Value::as_array)
        .filter(|fields| creating || !fields.is_empty())
        .ok_or_else(|| {
            fault(format!(
                "API {method}() invalid/missing array 'fields':\n{}",
                super::read::ruby_value(params)
            ))
        })?;
    if !creating {
        validate_fields(schema, method, name, entity, fields)?;
    }
    let exists: bool = transaction.query_row(
        &format!(
            "SELECT EXISTS(SELECT 1 FROM {} WHERE id = ?1)",
            schema::quote(name)
        ),
        [id],
        |row| row.get(0),
    )?;
    if !exists {
        return Err(fault(format!(
            "API update() CRUD ERROR #3: Entity of type [{name}] with id={id} does not exist."
        )));
    }
    let permissions = if check_permissions && !scheduled {
        super::permissions::ReadPermissions::load(schema, transaction)?
    } else {
        None
    };
    if !creating && let Some(permissions) = &permissions {
        permissions.check_update(schema, transaction, name, id, fields)?;
    }
    if !creating && name == "SavedFilter" && is_retired(transaction, name, id)? {
        return Err(fault(
            "API update() CRUD ERROR #18: Entity can not be accessed by this user.",
        ));
    }
    let human_names = if name == "HumanUser" {
        human_user_names(entity, transaction, id, fields, creating)?
    } else {
        None
    };
    let contract_before = if name == "Contract" {
        Some(contract_values(entity, transaction, id)?)
    } else {
        None
    };
    let booking_before_pair = if name == "Booking" && !creating {
        booking_user_project(entity, transaction, id)?
    } else {
        None
    };
    let owner_project_id = if prefs.enable_projects_checks_on_entity_field_updates() {
        effective_project_id(entity, transaction, name, id, fields)?
    } else {
        None
    };
    let booking_dates = if name == "Booking"
        && !creating
        && fields.iter().any(|entry| {
            matches!(
                entry.get("field_name").and_then(Value::as_str),
                Some("start_date" | "end_date")
            )
        }) {
        Some(booking_date_values(entity, transaction, id)?)
    } else {
        None
    };
    let smart_cut = if name == "Shot"
        && (creating
            || fields.iter().any(|entry| {
                entry
                    .get("field_name")
                    .and_then(Value::as_str)
                    .is_some_and(super::smart_cut::is_cut_field)
            })) {
        super::smart_cut::snapshot(entity, transaction, id)?
    } else {
        None
    };
    let task_schedule = if name == "Task" {
        super::schedule::snapshot(entity, transaction, id, fields)?
    } else {
        None
    };
    let has_field = |wanted: &str| {
        fields
            .iter()
            .any(|entry| entry.get("field_name").and_then(Value::as_str) == Some(wanted))
    };
    // Dependency rules compare a Task's schedule and dependents before and after the write.
    let dates_before = if name == "Task" {
        super::dependency::task_dates(entity, transaction, id)?
    } else {
        None
    };
    let downstream_before = if name == "Task" && has_field("downstream_tasks") {
        super::dependency::downstream_ids(schema, transaction, id, false)?
    } else {
        Vec::new()
    };
    let split_before = name == "Task"
        && match entity
            .fields
            .get("splits")
            .and_then(|field| field.storage.scalar_column())
        {
            Some(column) => transaction.query_row(
                &format!(
                    "SELECT {} IS NOT NULL FROM \"Task\" WHERE id = ?1",
                    schema::quote(column)
                ),
                [id],
                |row| row.get::<_, bool>(0),
            )?,
            None => false,
        };
    let dependency_task_before = if name == "TaskDependency" && !creating {
        super::dependency::dependency_task(schema, transaction, id)?
    } else {
        None
    };
    let split_overrides_schedule = name == "Task"
        && fields.iter().any(|entry| {
            entry.get("field_name").and_then(Value::as_str) == Some("splits")
                && entry.get("value").is_some_and(|value| !value.is_null())
        });
    let event_snapshot =
        super::event_log::capture_before(schema, transaction, entity, name, id, fields, creating)?;
    let mut assignments = Vec::new();
    let mut changed_columns = Vec::new();
    let mut values = Vec::new();
    let mut return_fields = Vec::new();
    let mut changed = false;
    let mut recalculate_assignees = false;
    let mut script_key_digest = None;
    let mut playlist_lock = if name == "Playlist" && !creating {
        playlist_lock_state(entity, transaction, id)?
    } else {
        None
    };
    for entry in fields {
        if !creating
            && let Some(permissions) = &permissions
            && permissions.has_update_condition(name, entry)?
        {
            transaction.execute_batch("SAVEPOINT _fake_sg_update_condition")?;
            if !assignments.is_empty() {
                let mut pending = values.clone();
                pending.push(SqlValue::Integer(id));
                transaction.execute(
                    &format!(
                        "UPDATE {} SET {} WHERE id = ?",
                        schema::quote(name),
                        assignments.join(", ")
                    ),
                    params_from_iter(&pending),
                )?;
            }
            let result = permissions.check_update_condition(schema, transaction, name, id, entry);
            transaction.execute_batch(
                "ROLLBACK TO _fake_sg_update_condition; RELEASE _fake_sg_update_condition",
            )?;
            result?;
        }
        let field_name = entry
            .get("field_name")
            .and_then(Value::as_str)
            .ok_or_else(|| fault("Mutation field name must be a string"))?;
        let value = entry
            .get("value")
            .ok_or_else(|| fault("Mutation field value is missing"))?;
        if !creating && requires_project(name) && field_name == "project" && value.is_null() {
            return Err(fault(format!(
                "API update() CRUD ERROR #31: Update failed for [{name}.project]. Project entities must belong to a project."
            )));
        }
        if (name != "Task"
            && generated_identifier(name).is_some_and(|(identifier, _)| identifier == field_name)
            || name == "Department" && field_name == "name")
            && (value.is_null()
                || value
                    .as_str()
                    .is_some_and(|text| normalized_text(text).is_none()))
        {
            let (method, code) = if creating {
                ("create", 6)
            } else {
                ("update", 5)
            };
            return Err(fault(format!(
                "API {method}() CRUD ERROR #{code}: {} failed for [{name}{}]: Cannot set identifier field to empty. ({name})",
                if creating { "Create" } else { "Update" },
                if creating {
                    String::new()
                } else {
                    format!(".{field_name}")
                },
            )));
        }
        let field = entity.fields.get(field_name).ok_or_else(|| {
            fault(format!(
                "API {method}() {name}.{field_name} doesn't exist:\n{}",
                super::read::ruby_value(entry)
            ))
        })?;
        if creating
            && name == "WorkDayRule"
            && matches!(field_name, "day_of_week" | "precedence")
            && value.is_null()
        {
            return Err(fault(format!("WorkDayRule.{field_name} cannot be null")));
        }
        if name == "TaskDependency" && field_name == "dependency_type" {
            super::dependency::validate_type(creating, value)?;
        }
        // A locked Playlist only accepts lock changes and per-user fields, in field order.
        if let Some((locked, code)) = playlist_lock.as_mut() {
            if field_name == "locked" {
                *locked = value.as_bool().unwrap_or(false);
            } else if *locked && super::user_state::kind(name, field_name).is_none() {
                return Err(fault(format!(
                    "API update() CRUD ERROR #105: The Playlist {code} is locked, so it can not be changed."
                )));
            }
        }
        if name == "Task" && field_name == "splits" {
            return_fields.push(field_name.to_owned());
            continue;
        }
        if let Some(kind) = super::user_state::kind(name, field_name) {
            let flagged = match kind {
                super::user_state::Kind::ReadState => {
                    if let Some(text) = value.as_str()
                        && !matches!(text, "read" | "unread")
                    {
                        return Err(invalid_choice(
                            creating,
                            name,
                            field_name,
                            &format!(
                                "'{text}' is not a valid list value. Valid list values: 'read', 'unread'."
                            ),
                        ));
                    }
                    Some(value.as_str() != Some("unread"))
                }
                super::user_state::Kind::Favorite => value.as_bool(),
                super::user_state::Kind::LastAccessed if value.is_null() => None,
                super::user_state::Kind::LastAccessed => {
                    return Err(illegal_link(name, field_name));
                }
            };
            if let Some(flagged) = flagged {
                super::user_state::set(transaction, name, id, field_name, flagged)?;
            }
            return_fields.push(field_name.to_owned());
            continue;
        }
        if name == "Note" && !creating && !matches!(field.data_type, FieldType::MultiEntity(_)) {
            // Saving a Note's own columns marks it read for the editor.
            super::user_state::set(transaction, name, id, "read_by_current_user", true)?;
        }
        if matches!(field.data_type, FieldType::MultiEntity(_)) {
            let old_task_assignees = if name == "Task" && field_name == "task_assignees" {
                if creating {
                    Some(std::collections::BTreeSet::new())
                } else {
                    Some(super::follow::linked_human_users(
                        schema,
                        transaction,
                        "Task",
                        id,
                        "task_assignees",
                    )?)
                }
            } else {
                None
            };
            let field_changed = update_multi(
                schema,
                transaction,
                name,
                id,
                field,
                entry,
                method,
                &prefs,
                owner_project_id,
                permissions.as_ref(),
            )?;
            changed |= field_changed;
            recalculate_assignees |= name == "Task" && field_name == "task_assignees";
            if let Some(old_users) = old_task_assignees {
                let new_users = super::follow::linked_human_users(
                    schema,
                    transaction,
                    "Task",
                    id,
                    "task_assignees",
                )?;
                for user_id in &new_users {
                    super::follow::add_follow(transaction, *user_id, "Task", id)?;
                }
                for user_id in old_users.difference(&new_users) {
                    super::follow::remove_follow(transaction, *user_id, "Task", id)?;
                }
            } else if name == "Note" && matches!(field_name, "addressings_to" | "addressings_cc") {
                for user_id in
                    super::follow::linked_human_users(schema, transaction, "Note", id, field_name)?
                {
                    super::follow::add_follow(transaction, user_id, "Note", id)?;
                }
            }
            if name == "Task"
                && matches!(field_name, "upstream_tasks" | "downstream_tasks")
                && field_changed
                && super::dependency::causes_loop(schema, transaction, id)?
            {
                return Err(fault(format!(
                    "API update() CRUD ERROR #5: Update failed for [Task.{field_name}]: {}",
                    super::dependency::LOOP
                )));
            }
        } else if matches!(field.data_type, FieldType::Entity(_)) {
            if creating
                && name == "Attachment"
                && field_name == "local_storage"
                && value.is_null()
                && fields.iter().any(|entry| {
                    entry.get("field_name").and_then(Value::as_str) == Some("this_file")
                        && entry
                            .get("value")
                            .and_then(Value::as_object)
                            .is_some_and(|object| object.contains_key("local_path"))
                })
            {
                return_fields.push(field_name.to_owned());
                continue;
            }
            let (kind_column, id_column) = field
                .storage
                .entity_columns()
                .ok_or_else(|| fault("Entity field has no stored reference"))?;
            let (kind, target_id) = if value.is_null() {
                (SqlValue::Null, SqlValue::Null)
            } else {
                let (kind, target_id) = entity_hash(schema, method, value)?;
                if let Some(detail) = link_type_error(method, name, field_name, field, kind, false)?
                {
                    return Err(fault(format!(
                        "API update() CRUD ERROR #5: Update failed for [{name}.{field_name}]: {detail}"
                    )));
                }
                if target_id <= 0 {
                    return Err(illegal_link(name, field_name));
                }
                let exists: bool = transaction.query_row(
                    &format!(
                        "SELECT EXISTS(SELECT 1 FROM {} WHERE id = ?1)",
                        schema::quote(kind)
                    ),
                    [target_id],
                    |row| row.get(0),
                )?;
                let retired: bool = transaction.query_row(
                    "SELECT EXISTS(SELECT 1 FROM _fake_sg_retired_entities WHERE entity_type = ?1 AND entity_id = ?2)",
                    (kind, target_id),
                    |row| row.get(0),
                )?;
                // Creation accepts a retired project, which then reads as empty.
                if !exists || retired && !(creating && field_name == "project") {
                    return Err(illegal_link(name, field_name));
                }
                if prefs.enable_projects_checks_on_entity_field_updates() {
                    validate_cross_project_link(
                        schema,
                        transaction,
                        name,
                        owner_project_id,
                        field_name,
                        kind,
                        target_id,
                    )?;
                }
                (
                    SqlValue::Text(kind.to_owned()),
                    SqlValue::Integer(target_id),
                )
            };
            assignments.extend([
                format!("{} = ?", schema::quote(kind_column)),
                format!("{} = ?", schema::quote(id_column)),
            ]);
            changed_columns.extend([schema::quote(kind_column), schema::quote(id_column)]);
            values.extend([kind, target_id]);
        } else {
            let column = field
                .storage
                .scalar_column()
                .ok_or_else(|| fault(format!("Updating {name}.{field_name} is not implemented")))?;
            validate_scalar_input(method, name, field_name, &field.data_type, value)?;
            validate_integer_storage_range(creating, name, field_name, &field.data_type, value)?;
            if name == "Status" && field_name == "code" {
                validate_status_code(entity, transaction, id, value)?;
            }
            validate_text_length_limit(creating, name, field_name, &field.data_type, value)?;
            // Display names are computed, so the source ignores supplied values.
            if field_name == "cached_display_name"
                || name == "Note" && field_name == "reply_content"
                || smart_cut.is_some() && super::smart_cut::is_smart_field(field_name)
            {
                return_fields.push(field_name.to_owned());
                continue;
            }
            if matches!(name, "Note" | "Reply") && field_name == "publish_status" {
                validate_publish_status(transaction, creating, name, column, id, value)?;
            }
            if !creating
                && name == "Booking"
                && matches!(field_name, "start_date" | "end_date")
                && value.is_null()
            {
                return Err(fault(format!(
                    "API update() CRUD ERROR #5: Update failed for [Booking.{field_name}]: Invalid properties for new Booking: {field_name} is required."
                )));
            }
            if human_names.is_some()
                && matches!(
                    field_name,
                    "name" | "firstname" | "lastname" | "cached_display_name"
                )
            {
                return_fields.push(field_name.to_owned());
                continue;
            }
            if let (FieldType::List(metadata), Some(text)) = (&field.data_type, value.as_str())
                && !text.chars().all(char::is_whitespace)
                && let Some(choices) = metadata.valid_values()?
                && !choices.contains(&text)
            {
                let choices = quoted_choices(&choices);
                return Err(invalid_choice(
                    creating,
                    name,
                    field_name,
                    &format!("'{text}' is not a valid list value. Valid list values: {choices}."),
                ));
            }
            if let (FieldType::StatusList(metadata), Some(text)) =
                (&field.data_type, value.as_str())
                && !text.chars().all(char::is_whitespace)
                && let Some(choices) = metadata.valid_values()?
            {
                let hidden = metadata.hidden_values()?.unwrap_or_default();
                if !choices.contains(&text) && !hidden.contains(&text) {
                    let choices = quoted_choices(&choices);
                    return Err(invalid_choice(
                        creating,
                        name,
                        field_name,
                        &format!("'{text}' is not a valid status. Valid statuses: {choices}."),
                    ));
                }
            }
            let sql_value = if matches!(field.data_type, FieldType::DateTime(_)) && !value.is_null()
            {
                datetime_value(transaction, name, field_name, value)?
            } else if matches!(field.data_type, FieldType::EntityType(_)) {
                entity_type_value(schema, method, name, field_name, value)?
            } else if matches!(field.data_type, FieldType::Url(_)) && !value.is_null() {
                let stored: Option<String> = transaction.query_row(
                    &format!(
                        "SELECT {} FROM {} WHERE id = ?1",
                        schema::quote(column),
                        schema::quote(name)
                    ),
                    [id],
                    |row| row.get(0),
                )?;
                let existing: Option<Value> = stored
                    .as_deref()
                    .map(serde_json::from_str)
                    .transpose()
                    .map_err(|_| fault(format!("Invalid stored URL for {field_name:?}")))?;
                if existing.as_ref().is_some_and(|value| !value.is_object()) {
                    return Err(fault(format!("Invalid stored URL for {field_name:?}")));
                }
                let local = value
                    .as_object()
                    .is_some_and(|object| object.contains_key("local_path"));
                let explicit_storage = if local && name == "Attachment" && field_name == "this_file"
                {
                    let supplied = fields.iter().find_map(|entry| {
                        (entry.get("field_name").and_then(Value::as_str) == Some("local_storage"))
                            .then(|| entry.get("value"))
                            .flatten()
                    });
                    match supplied {
                        None | Some(Value::Null) => None,
                        Some(storage) => {
                            if storage.get("type").and_then(Value::as_str) != Some("LocalStorage") {
                                return Err(illegal_link(name, "local_storage"));
                            }
                            Some(
                                storage
                                    .get("id")
                                    .and_then(Value::as_i64)
                                    .ok_or_else(|| illegal_link(name, "local_storage"))?,
                            )
                        }
                    }
                } else {
                    None
                };
                let normalized = if local {
                    super::url::local_value(schema, transaction, value, explicit_storage)?
                } else {
                    web_url_value(value, existing.as_ref())?
                };
                let SqlValue::Text(serialized) = normalized else {
                    return Err(fault("Invalid normalized web URL"));
                };
                let mut url: Value = serde_json::from_str(&serialized)
                    .map_err(|error| ReadError::Internal(Box::new(error)))?;
                let unchanged = !local && existing.as_ref() == Some(&url);
                if name == "Attachment" && field_name == "this_file" {
                    let object = url
                        .as_object_mut()
                        .ok_or_else(|| fault("Invalid normalized web URL"))?;
                    object.insert("type".to_owned(), json!("Attachment"));
                    object.insert("id".to_owned(), json!(id));
                    if local && explicit_storage.is_none() {
                        let (kind, storage_id) = entity
                            .fields
                            .get("local_storage")
                            .and_then(|field| field.storage.entity_columns())
                            .ok_or_else(|| {
                                fault("Attachment local storage field is unavailable")
                            })?;
                        let target_id = url
                            .get("local_storage")
                            .and_then(|storage| storage.get("id"))
                            .and_then(Value::as_i64)
                            .ok_or_else(|| fault("Local URL storage identity is unavailable"))?;
                        assignments.extend([
                            format!("{} = ?", schema::quote(kind)),
                            format!("{} = ?", schema::quote(storage_id)),
                        ]);
                        changed_columns.extend([schema::quote(kind), schema::quote(storage_id)]);
                        values.extend([
                            SqlValue::Text("LocalStorage".to_owned()),
                            SqlValue::Integer(target_id),
                        ]);
                    }
                } else if !unchanged {
                    let attachment_value = if local { value } else { &url };
                    create_url_attachment(schema, transaction, name, id, fields, attachment_value)?;
                    changed = true;
                }
                if unchanged {
                    SqlValue::Text(stored.ok_or_else(|| fault("Stored web URL is unavailable"))?)
                } else {
                    SqlValue::Text(url.to_string())
                }
            } else if matches!(field.data_type, FieldType::Serializable(_)) {
                serializable_value(name, field_name, value)?
            } else if matches!(field.data_type, FieldType::Color(_)) {
                color_value(method, name, field_name, value)?
            } else if matches!(field.data_type, FieldType::Jsonb(_)) {
                jsonb_value(creating, name, field_name, value)?
            } else if matches!(field.data_type, FieldType::Footage(_)) {
                footage_value(creating, name, field_name, value, prefs.frames_per_foot())?
            } else if matches!(field.data_type, FieldType::Password(_)) {
                let Some(password) = password_value(creating, name, field_name, value)? else {
                    return_fields.push(field_name.to_owned());
                    continue;
                };
                password
            } else if crate::credentials::is_script_key(name, field_name) {
                let Some((key, digest)) = script_key_value(creating, value)? else {
                    return_fields.push(field_name.to_owned());
                    continue;
                };
                script_key_digest = digest;
                key
            } else {
                scalar_value(&field.data_type, value)?
            };
            if let SqlValue::Real(number) = &sql_value
                && matches!(
                    field.data_type,
                    FieldType::Float(_) | FieldType::Currency(_)
                )
                && field
                    .data_type
                    .metadata()
                    .javascript_property("field_type")?
                    == Some(&json!("dynamic"))
            {
                let limit = if matches!(field.data_type, FieldType::Currency(_)) {
                    1e13
                } else {
                    1e9
                };
                if number.abs() >= limit {
                    return Err(fault(if creating {
                        format!(
                            "API create() CRUD ERROR #6: Create failed for [{name}]: PG::NumericValueOutOfRange: ERROR:  numeric field overflow\n"
                        )
                    } else {
                        format!(
                            "API update() CRUD ERROR #5: Update failed for [{name}.{field_name}]: Invalid statement."
                        )
                    }));
                }
            }
            if split_overrides_schedule
                && matches!(
                    field_name,
                    "start_date" | "due_date" | "duration" | "milestone"
                )
            {
                return_fields.push(field_name.to_owned());
                continue;
            }
            assignments.push(format!("{} = ?", schema::quote(column)));
            changed_columns.push(schema::quote(column));
            values.push(sql_value);
            if field_name == "image"
                && matches!(field.data_type, FieldType::Image(_))
                && value.is_null()
                && let Some(filmstrip) = entity.fields.get("filmstrip_image")
                && matches!(filmstrip.data_type, FieldType::Image(_))
                && let Some(column) = filmstrip.storage.scalar_column()
            {
                assignments.push(format!("{} = ?", schema::quote(column)));
                changed_columns.push(schema::quote(column));
                values.push(SqlValue::Null);
            }
            let display_source = match name {
                "Tag" | "Department" => Some("name"),
                "Reply" => Some("content"),
                "TimeLog" => Some("description"),
                "Attachment" => Some("display_name"),
                "LocalStorage" => Some("code"),
                "WorkDayRule" => Some("description"),
                _ => generated_identifier(name).map(|(field, _)| field),
            };
            if display_source == Some(field_name)
                && let Some(display) = entity
                    .fields
                    .get("cached_display_name")
                    .and_then(|field| field.storage.scalar_column())
            {
                assignments.push(format!("{} = ?", schema::quote(display)));
                changed_columns.push(schema::quote(display));
                let display_value = scalar_value(&field.data_type, value)?;
                values.push(match (name, display_value) {
                    ("Task", SqlValue::Null) => SqlValue::Text("-".to_owned()),
                    ("WorkDayRule", SqlValue::Null) => SqlValue::Text("Work Day Rule".to_owned()),
                    (_, value) => value,
                });
            }
        }
        return_fields.push(field_name.to_owned());
    }
    if name == "Note" {
        changed |= link_note_task_parents(schema, transaction, id, fields, method)?;
    }
    if let Some(names) = human_names {
        for (field_name, value) in names {
            if matches!(field_name, "firstname" | "lastname")
                && let SqlValue::Text(text) = &value
                && text.chars().count() > 40
            {
                let reported = if fields.iter().any(|entry| {
                    entry.get("field_name").and_then(Value::as_str) == Some(field_name)
                }) {
                    field_name
                } else {
                    "name"
                };
                return Err(varchar_length_fault(creating, name, reported, 40));
            }
            let column = entity
                .fields
                .get(field_name)
                .and_then(|field| field.storage.scalar_column())
                .ok_or_else(|| fault(format!("HumanUser.{field_name} storage is unavailable")))?;
            assignments.push(format!("{} = ?", schema::quote(column)));
            changed_columns.push(schema::quote(column));
            values.push(value);
        }
    }
    if !assignments.is_empty() {
        let comparison_values = values.clone();
        values.push(SqlValue::Integer(id));
        values.extend(comparison_values);
        changed |= transaction.execute(
            &format!(
                "UPDATE {} SET {} WHERE id = ? AND ({})",
                schema::quote(name),
                assignments.join(", "),
                changed_columns
                    .iter()
                    .map(|column| format!("{column} IS NOT ?"))
                    .collect::<Vec<_>>()
                    .join(" OR ")
            ),
            params_from_iter(&values),
        )? != 0;
    }
    if let Some(state) = smart_cut {
        super::smart_cut::apply(entity, transaction, id, fields, state)?;
    }
    if name == "Note" {
        update_note_display_name(entity, transaction, id)?;
    }
    if name == "Reply" {
        mark_reply_note_read(entity, transaction, id, creating)?;
    }
    if name == "Attachment" {
        fill_attachment_display_name(entity, transaction, id)?;
    }
    if let Some(before) = contract_before {
        validate_contract_write(entity, transaction, id, fields, &before, creating)?;
    }
    if let Some(before) = booking_dates {
        changed |= apply_booking_date_updates(entity, transaction, id, fields, before)?;
    }
    if matches!(name, "Tag" | "Project")
        && (creating
            || fields
                .iter()
                .any(|entry| entry.get("field_name").and_then(Value::as_str) == Some("name")))
    {
        validate_unique_name(
            entity,
            transaction,
            name,
            id,
            if creating { "create" } else { "update" },
        )?;
    }
    if name == "Task" {
        if !fields
            .iter()
            .any(|entry| entry.get("field_name").and_then(Value::as_str) == Some("splits"))
        {
            changed |= apply_milestone_schedule(entity, transaction, id, fields)?;
        }
        if let Some(schedule) = task_schedule {
            changed |= super::schedule::apply(
                schema,
                entity,
                transaction,
                id,
                fields,
                schedule,
                recalculate_assignees,
            )?;
        }
    }
    if let Some(snapshot) = event_snapshot {
        super::event_log::emit_after(schema, transaction, entity, name, id, snapshot, creating)?;
    }
    let mut task_pinned = false;
    if name == "Task" {
        task_pinned = apply_task_dependencies(
            schema,
            entity,
            transaction,
            id,
            fields,
            creating,
            scheduled,
            dates_before.as_ref(),
            &downstream_before,
        )?;
        changed |= task_pinned;
        if task_pinned {
            super::event_log::log_attribute_change(
                schema,
                transaction,
                "Task",
                id,
                "pinned",
                Some("checkbox"),
                json!(false),
                json!(true),
                creating,
            )?;
        }
    }
    if name == "TaskDependency" {
        apply_dependency_write(
            schema,
            transaction,
            id,
            fields,
            creating,
            dependency_task_before,
        )?;
    }
    if changed && !creating {
        touch_updated_at(entity, transaction, name, id)?;
    }
    let has_retirement: bool = transaction.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='_fake_sg_retired_entities')",
        [], |row| row.get(0),
    )?;
    let retired = has_retirement && transaction.query_row(
        "SELECT EXISTS(SELECT 1 FROM _fake_sg_retired_entities WHERE entity_type = ?1 AND entity_id = ?2)",
        (name, id), |row| row.get::<_, bool>(0),
    )?;
    if tag_list {
        for field_name in &mut return_fields {
            if field_name == "tags" {
                *field_name = "tag_list".to_owned();
            }
        }
    }
    let mut result = project(
        schema,
        transaction,
        name,
        id,
        return_fields,
        retired,
        if creating && !check_permissions {
            super::read::VisibilityMode::Internal
        } else if creating {
            super::read::VisibilityMode::CreateResult
        } else if scheduled {
            super::read::VisibilityMode::Read
        } else {
            super::read::VisibilityMode::UpdateResult
        },
    )?;
    // The source echoes a new script key's salted digest from an update.
    if let (Some(digest), Some(value)) = (
        script_key_digest,
        result.get_mut(crate::credentials::SCRIPT_KEY_FIELD),
    ) {
        *value = Value::String(digest);
    }
    // An update that pins a Task by moving it still echoes the requested pin state.
    if !creating
        && task_pinned
        && let (Some(value), Some(input)) = (
            result.get_mut("pinned"),
            fields.iter().find_map(|entry| {
                (entry.get("field_name").and_then(Value::as_str) == Some("pinned"))
                    .then(|| entry.get("value"))
                    .flatten()
            }),
        )
    {
        *value = input.clone();
    }
    if !creating && name == "Booking" && prefs.bookings_link_people_to_projects() {
        let booking_after_pair = booking_user_project(entity, transaction, id)?;
        if booking_before_pair != booking_after_pair {
            sync_booking_user_project(
                schema,
                transaction,
                booking_before_pair,
                booking_after_pair,
            )?;
        }
    }
    if !creating {
        for entry in fields {
            let Some(field_name) = entry.get("field_name").and_then(Value::as_str) else {
                continue;
            };
            // The source wraps a non-empty current display name and returns null otherwise.
            if field_name == "cached_display_name"
                && let Some(value) = result.get_mut(field_name)
            {
                *value = match value.take() {
                    Value::String(text) if !text.is_empty() => json!({"wrapped_string": text}),
                    _ => Value::Null,
                };
            }
            if let Some(value) = result.get_mut(field_name) {
                reorder_update_links(value);
            }
            // Cut fields echo the value each write set, before later writes moved it.
            if name == "Shot"
                && super::smart_cut::is_cut_field(field_name)
                && let (Some(value), Some(input)) = (result.get_mut(field_name), entry.get("value"))
            {
                *value = if input.is_null() && super::smart_cut::is_smart_field(field_name) {
                    json!(0)
                } else {
                    input.clone()
                };
            }
            if name == "Booking"
                && matches!(field_name, "start_date" | "end_date")
                && let (Some(value), Some(input)) = (result.get_mut(field_name), entry.get("value"))
            {
                *value = input.clone();
            }
            if entity
                .fields
                .get(field_name)
                .is_some_and(|field| matches!(field.data_type, FieldType::DateTime(_)))
                && let Some(value) = result.get_mut(field_name)
                && let Some(datetime) = value.as_str()
            {
                *value = Value::String(format!("{} {} UTC", &datetime[..10], &datetime[11..19]));
            }
        }
        if name == "Task" {
            order_task_schedule_fields(&mut result, fields, split_before);
        }
    }
    Ok(result)
}

/// Order a Task update result like Shotgun, which lists schedule fields last.
///
/// When `splits` is written, or the Task was already split, `splits` comes
/// first among them, followed by the other schedule fields in request order.
/// Otherwise they follow in the fixed order `milestone`, `start_date`,
/// `due_date`, `duration`.
fn order_task_schedule_fields(result: &mut Value, fields: &[Value], split_before: bool) {
    const SCHEDULE: [&str; 5] = ["milestone", "start_date", "due_date", "duration", "splits"];
    let Some(object) = result.as_object_mut() else {
        return;
    };
    let requested: Vec<&str> = fields
        .iter()
        .filter_map(|entry| entry.get("field_name").and_then(Value::as_str))
        .filter(|name| SCHEDULE.contains(name))
        .collect();
    let order: Vec<&str> = if split_before || requested.contains(&"splits") {
        std::iter::once("splits")
            .chain(requested.iter().copied().filter(|name| *name != "splits"))
            .collect()
    } else {
        SCHEDULE[..4]
            .iter()
            .copied()
            .filter(|name| requested.contains(name))
            .collect()
    };
    for name in order {
        if let Some(value) = object.shift_remove(name) {
            object.insert(name.to_owned(), value);
        }
    }
}

/// Apply Shotgun's dependency rules after a Task write and move its dependent Tasks.
///
/// A start date changed by hand pins a Task that has dependencies. A new Task
/// keeps a supplied start only when it differs from its dependency position,
/// and is pinned there. Unpinned Tasks follow their dependencies when those
/// change or when they are unpinned; Tasks that depend on this one follow it
/// whenever its schedule changes. `scheduled` marks a move made by these
/// rules, which never pins. Returns whether the Task was pinned.
#[allow(clippy::too_many_arguments)]
fn apply_task_dependencies(
    schema: &Schema,
    entity: &schema::Entity,
    transaction: &Transaction<'_>,
    id: i64,
    fields: &[Value],
    creating: bool,
    scheduled: bool,
    before: Option<&super::dependency::TaskDates>,
    downstream_before: &[i64],
) -> Result<bool, ReadError> {
    use super::dependency::{self, Snap};
    let Some(after) = dependency::task_dates(entity, transaction, id)? else {
        return Ok(false);
    };
    let has_field = |wanted: &str| {
        fields
            .iter()
            .any(|entry| entry.get("field_name").and_then(Value::as_str) == Some(wanted))
    };
    let start = fields.iter().find_map(|entry| {
        (entry.get("field_name").and_then(Value::as_str) == Some("start_date"))
            .then(|| entry.get("value"))
            .flatten()
    });
    let mut pinned = false;
    if !scheduled {
        pinned = if creating {
            start.is_some_and(|value| !value.is_null())
                && dependency::has_upstream(schema, transaction, id)?
                && dependency::target_start(schema, transaction, id)?
                    .is_some_and(|target| after.start.as_ref() != Some(&target))
        } else {
            start.is_some()
                && before.is_some_and(|before| before.start != after.start)
                && dependency::has_upstream(schema, transaction, id)?
        };
        if pinned {
            dependency::pin(entity, transaction, id)?;
        }
        let snap = if creating && start.is_none_or(Value::is_null) {
            Snap::Always
        } else if creating || has_field("upstream_tasks") || has_field("pinned") {
            Snap::Unpinned
        } else {
            Snap::No
        };
        if creating
            || [
                "start_date",
                "due_date",
                "duration",
                "splits",
                "milestone",
                "task_assignees",
                "upstream_tasks",
                "pinned",
            ]
            .iter()
            .any(|name| has_field(name))
        {
            dependency::refresh(schema, transaction, id, snap)?;
        }
    }
    let after = dependency::task_dates(entity, transaction, id)?
        .ok_or_else(|| fault("Task schedule storage is unavailable"))?;
    let moved = creating || before.is_some_and(|before| !before.same_schedule(&after));
    if moved || has_field("downstream_tasks") {
        let mut dependents: std::collections::BTreeSet<i64> =
            downstream_before.iter().copied().collect();
        dependents.extend(dependency::downstream_ids(schema, transaction, id, false)?);
        for dependent in dependents {
            dependency::refresh(schema, transaction, dependent, Snap::Unpinned)?;
        }
    }
    Ok(pinned)
}

/// Check a written `TaskDependency` for loops and move the Tasks it affects.
fn apply_dependency_write(
    schema: &Schema,
    transaction: &Transaction<'_>,
    id: i64,
    fields: &[Value],
    creating: bool,
    task_before: Option<i64>,
) -> Result<(), ReadError> {
    use super::dependency::{self, Snap};
    let task = dependency::dependency_task(schema, transaction, id)?;
    if creating {
        dependency::name_dependency(schema, transaction, id)?;
    }
    if let Some(task) = task
        && dependency::causes_loop(schema, transaction, task)?
    {
        return Err(fault(if creating {
            format!(
                "API create() CRUD ERROR #6: Create failed for [TaskDependency]: {}",
                dependency::LOOP
            )
        } else {
            let field = fields
                .iter()
                .filter_map(|entry| entry.get("field_name").and_then(Value::as_str))
                .find(|name| matches!(*name, "task" | "dependent_task"))
                .unwrap_or("dependent_task");
            format!(
                "API update() CRUD ERROR #5: Update failed for [TaskDependency.{field}]: {}",
                dependency::LOOP
            )
        }));
    }
    let relevant = creating
        || fields.iter().any(|entry| {
            matches!(
                entry.get("field_name").and_then(Value::as_str),
                Some("task" | "dependent_task" | "dependency_type" | "offset_days")
            )
        });
    if relevant {
        if let Some(task) = task {
            dependency::refresh(schema, transaction, task, Snap::Unpinned)?;
        }
        if let Some(previous) = task_before.filter(|previous| Some(*previous) != task) {
            dependency::refresh(schema, transaction, previous, Snap::Unpinned)?;
        }
    }
    Ok(())
}

/// Keep milestone dates synchronized and its duration zero without workday calculations.
pub(super) fn apply_milestone_schedule(
    entity: &schema::Entity,
    transaction: &Transaction<'_>,
    id: i64,
    fields: &[Value],
) -> Result<bool, ReadError> {
    let columns = ["milestone", "start_date", "due_date", "duration"].map(|name| {
        entity
            .fields
            .get(name)
            .and_then(|field| field.storage.scalar_column())
    });
    let [Some(milestone), Some(start), Some(due), Some(duration)] = columns else {
        return Ok(false);
    };
    let milestone = schema::quote(milestone);
    let start = schema::quote(start);
    let due = schema::quote(due);
    let duration = schema::quote(duration);
    let (enabled, old_start, old_due): (Option<bool>, Option<String>, Option<String>) = transaction
        .query_row(
            &format!("SELECT {milestone}, {start}, {due} FROM \"Task\" WHERE id = ?1"),
            [id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?;
    if enabled != Some(true) {
        return Ok(false);
    }
    let supplied = |name| {
        fields.iter().find_map(|field| {
            (field.get("field_name").and_then(Value::as_str) == Some(name))
                .then(|| field.get("value"))
                .flatten()
        })
    };
    let start_value = supplied("start_date");
    let due_value = supplied("due_date");
    if supplied("milestone") == Some(&Value::Bool(true))
        && let (Some(start), Some(due)) = (start_value, due_value)
        && start != due
    {
        return Err(fault(
            "Task.milestone set with non-matching start_date and due_date.",
        ));
    }
    let date = due_value
        .or(start_value)
        .map(|value| value.as_str().map(str::to_owned))
        .unwrap_or_else(|| old_due.or(old_start));
    let split_column = entity
        .fields
        .get("splits")
        .and_then(|field| field.storage.scalar_column());
    let (split_assignment, split_comparison) = split_column
        .map(|column| {
            let column = schema::quote(column);
            (
                format!(", {column} = NULL"),
                format!(" OR {column} IS NOT NULL"),
            )
        })
        .unwrap_or_default();
    Ok(transaction.execute(
        &format!(
            "UPDATE \"Task\" SET {start} = ?1, {due} = ?1, {duration} = 0{split_assignment} \
             WHERE id = ?2 AND ({start} IS NOT ?1 OR {due} IS NOT ?1 OR {duration} IS NOT 0{split_comparison})"
        ),
        rusqlite::params![date, id],
    )? != 0)
}

/// Match source scalar input classes and date-format errors before writing any values.
fn validate_scalar_input(
    method: &str,
    entity: &str,
    field: &str,
    kind: &FieldType,
    value: &Value,
) -> Result<(), ReadError> {
    scalar_class(method, entity, field, kind, value)?;
    if let Some(text) = value.as_str()
        && matches!(kind, FieldType::Date(_))
        && !super::read::valid_date(text)
    {
        return Err(fault(format!(
            "Invalid date format: {text}. Correct format is: 2011-01-21"
        )));
    }
    Ok(())
}

/// Ruby classes listed in faults for values a `serializable` field can't store.
const SERIALIZABLE_CLASSES: &str = "Hash,
 ActiveSupport::HashWithIndifferentAccess,
 ActionDispatch::Http::Parameters,
 ActionDispatch::Http::ParamsHashWithIndifferentAccess,
 Array,
 NilClass";

/// Ruby classes listed in faults for values a `jsonb` field can't store.
const JSONB_CLASSES: &str = "Hash,
 ActiveSupport::HashWithIndifferentAccess,
 ActionDispatch::Http::Parameters,
 ActionDispatch::Http::ParamsHashWithIndifferentAccess,
 Array,
 String,
 NilClass";

/// Reject scalar values whose JSON class the source does not accept for the field type.
fn scalar_class(
    method: &str,
    entity: &str,
    field: &str,
    kind: &FieldType,
    value: &Value,
) -> Result<(), ReadError> {
    // Passwords are the one scalar type that can't be cleared.
    if value.is_null() && !matches!(kind, FieldType::Password(_)) {
        return Ok(());
    }
    let expected = match kind {
        FieldType::Number(_) | FieldType::Percent(_) | FieldType::Timecode(_) => {
            (!json_integer(value)).then_some("Integer, NilClass")
        }
        FieldType::Password(_) => (!value.is_string()).then_some("String"),
        FieldType::Footage(_) => (!value.is_number() && !value.is_string())
            .then_some("Integer, NilClass, String, Float, BigDecimal"),
        FieldType::Jsonb(_) => {
            (!value.is_object() && !value.is_array() && !value.is_string()).then_some(JSONB_CLASSES)
        }
        FieldType::Serializable(_) => {
            (!value.is_object() && !value.is_array()).then_some(SERIALIZABLE_CLASSES)
        }
        FieldType::Duration(_) => (!value.is_number()).then_some("Integer, NilClass, Float"),
        FieldType::Float(_) | FieldType::Currency(_) => {
            (!value.is_f64()).then_some("BigDecimal, Float, NilClass")
        }
        FieldType::Text(_) | FieldType::List(_) | FieldType::StatusList(_) | FieldType::Date(_) => {
            (!value.is_string()).then_some("String, NilClass")
        }
        FieldType::DateTime(_) => {
            (!value.is_string()).then_some("XMLRPC::DateTime, String, NilClass")
        }
        _ => None,
    };
    if let Some(expected) = expected {
        return Err(fault(format!(
            "API {method}() {entity}.{field} expected [{expected}] data type(s) but got {}:\n{}",
            ruby_class(value),
            super::read::ruby_value(value)
        )));
    }
    Ok(())
}

/// Return whether Shotgun accepts writes to a field whose schema marks it
/// non-editable.
///
/// Shotgun's `schema_field_read` reports `editable: false` for these fields
/// (for example because UI editing or a site permission rule restricts them),
/// even though the API layer accepts writes to them instead of returning an
/// `is read only` fault.
fn writable_despite_schema_read_only(entity: &str, field: &str) -> bool {
    matches!(
        (entity, field),
        ("HumanUser", "oxygen_user_id" | "permission_rule_set")
            | ("ApiUser", "permission_rule_set")
            | ("TaskTemplate", "entity_type")
            | (
                "EventLogEntry",
                "attribute_name"
                    | "description"
                    | "entity"
                    | "event_type"
                    | "meta"
                    | "project"
                    | "user"
            )
    )
}

/// Validate `Status.code` on create against null, empty, and active/retired
/// case-insensitive uniqueness rules.
fn validate_status_code(
    entity: &schema::Entity,
    transaction: &Transaction<'_>,
    id: i64,
    value: &Value,
) -> Result<(), ReadError> {
    let Some(text) = value.as_str() else {
        return Err(fault(
            "API create() CRUD ERROR #6: Invalid field value, update failed [5 - Update failed for [Status.code]: undefined method 'downcase' for nil]",
        ));
    };
    let Some(normalized) = normalized_text(text) else {
        return Err(fault(
            "API create() CRUD ERROR #6: Create failed for [Status]: Cannot set identifier field to empty. (Status)",
        ));
    };
    let column = entity
        .fields
        .get("code")
        .and_then(|field| field.storage.scalar_column())
        .map(schema::quote)
        .ok_or_else(|| fault("Status.code storage is unavailable"))?;
    let mut statement = transaction.prepare(&format!(
        "SELECT {column} FROM \"Status\" WHERE id != ?1 AND {column} IS NOT NULL"
    ))?;
    let target = normalized.to_lowercase();
    let existing = statement.query_map([id], |row| row.get::<_, String>(0))?;
    for code in existing {
        if code?.to_lowercase() == target {
            return Err(fault(
                "API create() CRUD ERROR #6: Create failed for [Status]: Validation failed: The Short Code is already in use by an active or retired Status.",
            ));
        }
    }
    Ok(())
}

/// Length constraint on a text column observed on the source Shotgun server.
enum TextLengthLimit {
    /// ActiveRecord `validates_length_of` limit with its attribute label.
    Validation { max: usize, label: &'static str },
    /// PostgreSQL `character varying(max)` column limit.
    Varchar(usize),
}

/// Look up the source server's character length limit for a standard text field.
fn text_length_limit(entity: &str, field: &str) -> Option<TextLengthLimit> {
    match (entity, field) {
        ("Asset" | "Shot", "code") => Some(TextLengthLimit::Validation {
            max: 100,
            label: "Code",
        }),
        ("HumanUser", "login") => Some(TextLengthLimit::Validation {
            max: 80,
            label: "Login",
        }),
        ("Status", "code") => Some(TextLengthLimit::Varchar(6)),
        ("ApiUser" | "HumanUser", "firstname" | "lastname") => Some(TextLengthLimit::Varchar(40)),
        ("ApiUser", "email") => Some(TextLengthLimit::Varchar(60)),
        ("Project", "name") => Some(TextLengthLimit::Varchar(100)),
        ("HumanUser", "email") => Some(TextLengthLimit::Varchar(200)),
        ("Attachment", "original_fname")
        | ("ClientUser", "email" | "firstname" | "lastname" | "name")
        | (
            "Composition" | "Contract" | "Cut" | "CutItem" | "Department" | "Episode"
            | "FilesystemLocation" | "Group" | "Level" | "MocapSetup" | "MocapTake"
            | "MocapTakeRange" | "Performer" | "Playlist" | "Project" | "PublishedFile"
            | "RvLicense" | "Sequence" | "Software" | "TaskTemplate",
            "code",
        )
        | ("Icon", "html" | "image_map_key" | "name")
        | (
            "LocalStorage" | "PipelineConfiguration",
            "code" | "linux_path" | "mac_path" | "windows_path",
        )
        | ("Page", "folder")
        | ("PublishedFileType" | "Step", "code" | "short_name")
        | ("Status" | "Tag", "name")
        | ("Version", "code" | "frame_range") => Some(TextLengthLimit::Varchar(255)),
        _ => None,
    }
}

/// Build Shotgun's fault for a text value that exceeds a PostgreSQL `varchar` column.
fn varchar_length_fault(creating: bool, entity: &str, field: &str, max: usize) -> ReadError {
    if creating {
        fault(format!(
            "API create() CRUD ERROR #6: Create failed for [{entity}]: PG::StringDataRightTruncation: ERROR:  value too long for type character varying({max})\n"
        ))
    } else {
        fault(format!(
            "API update() CRUD ERROR #5: Update failed for [{entity}.{field}]: Value is too long."
        ))
    }
}

/// Enforce the source server's character length limits for standard text fields.
fn validate_text_length_limit(
    creating: bool,
    entity: &str,
    field: &str,
    kind: &FieldType,
    value: &Value,
) -> Result<(), ReadError> {
    if !matches!(kind, FieldType::Text(_)) {
        return Ok(());
    }
    let Some(text) = value.as_str() else {
        return Ok(());
    };
    let Some(limit) = text_length_limit(entity, field) else {
        return Ok(());
    };
    match limit {
        TextLengthLimit::Validation { max, label } if text.chars().count() > max => {
            if creating {
                Err(fault(format!(
                    "API create() CRUD ERROR #6: Create failed for [{entity}]: Validation failed: {label} is too long (maximum is {max} characters)"
                )))
            } else {
                Err(fault(format!(
                    "API update() CRUD ERROR #5: Update failed for [{entity}.{field}]: {label} is too long (maximum is {max} characters)"
                )))
            }
        }
        TextLengthLimit::Varchar(max) if text.chars().count() > max => {
            Err(varchar_length_fault(creating, entity, field, max))
        }
        _ => Ok(()),
    }
}

/// Enforce the source's signed 32-bit storage for integer-like scalar fields.
fn validate_integer_storage_range(
    creating: bool,
    entity: &str,
    field: &str,
    kind: &FieldType,
    value: &Value,
) -> Result<(), ReadError> {
    if value.is_null()
        || !matches!(
            kind,
            FieldType::Number(_)
                | FieldType::Percent(_)
                | FieldType::Duration(_)
                | FieldType::Timecode(_)
        )
    {
        return Ok(());
    }
    let exceeds_i64 = if json_integer(value) {
        value.to_string().parse::<i64>().is_err()
    } else {
        let number = value
            .as_f64()
            .ok_or_else(|| fault(format!("Invalid value for {} field", kind.as_str())))?
            .trunc();
        number < i64::MIN as f64 || number >= -(i64::MIN as f64)
    };
    if exceeds_i64 {
        return Err(integer_range_fault(creating, entity, field, true));
    }
    let number = value
        .as_f64()
        .ok_or_else(|| fault(format!("Invalid value for {} field", kind.as_str())))?
        .trunc();
    if number < f64::from(i32::MIN) || number > f64::from(i32::MAX) {
        return Err(integer_range_fault(creating, entity, field, false));
    }
    Ok(())
}

/// Build the source's fault for an integer that doesn't fit its 32-bit column.
///
/// Values outside the signed 64-bit range get Rails' bignum message; other
/// values get PostgreSQL's out-of-range error on create or a generic
/// statement error on update.
fn integer_range_fault(creating: bool, entity: &str, field: &str, exceeds_i64: bool) -> ReadError {
    if exceeds_i64 {
        let detail = "            Provided value outside of the range of a signed 64bit integer.\n";
        return fault(if creating {
            format!("API create() CRUD ERROR #6: Create failed for [{entity}]: {detail}")
        } else {
            format!(
                "API update() CRUD ERROR #5: Update failed for [{entity}.{field}]: {detail}\n            PostgreSQL will treat the column type in question as a numeric.\n            This may result in a slow sequential scan due to a comparison\n            being performed between an integer or bigint value and a numeric value.\n\n            To allow for this potentially unwanted behavior, set\n            ActiveRecord::Base.raise_int_wider_than_64bit to false.\n"
            )
        });
    }
    fault(if creating {
        format!(
            "API create() CRUD ERROR #6: Create failed for [{entity}]: PG::NumericValueOutOfRange: ERROR:  integer out of range\n"
        )
    } else {
        format!(
            "API update() CRUD ERROR #5: Update failed for [{entity}.{field}]: Invalid statement."
        )
    })
}

/// Convert a footage write value into a stored frame count.
///
/// Feet-and-frames text with too many frames gets the source's format fault,
/// and frame counts must fit the source's 32-bit column.
fn footage_value(
    creating: bool,
    entity: &str,
    field: &str,
    value: &Value,
    frames_per_foot: i64,
) -> Result<SqlValue, ReadError> {
    use super::footage::Frames;
    let fpf = if frames_per_foot > 0 {
        frames_per_foot
    } else {
        super::footage::FRAMES_PER_FOOT
    };
    match super::footage::parse_write_with(value, fpf) {
        Ok(Frames::Blank) => Ok(SqlValue::Null),
        Ok(Frames::Overflow) => Err(integer_range_fault(creating, entity, field, true)),
        Ok(Frames::Count(frames)) => i32::try_from(frames)
            .map(|frames| SqlValue::Integer(i64::from(frames)))
            .map_err(|_| integer_range_fault(creating, entity, field, false)),
        Err(_) => Err(invalid_choice(
            creating,
            entity,
            field,
            &format!(
                "'{}' is not a valid format.  Valid formats are: 10-05, 10-5, 10+05, 10+5, 10'5\", 10.3125, 165 with max frames of {fpf}.",
                value.as_str().unwrap_or_default()
            ),
        )),
    }
}

/// Validate a new password, returning `None` when an update leaves it unchanged.
///
/// Like the source, an empty password on update keeps the old one, while other
/// passwords must not be blank and must have 3 to 40 characters. Create faults
/// join the messages with commas and update faults with newlines. The password
/// is stored as a salted hash so authentication can check it later.
fn password_value(
    creating: bool,
    entity: &str,
    field: &str,
    value: &Value,
) -> Result<Option<SqlValue>, ReadError> {
    let text = value
        .as_str()
        .ok_or_else(|| fault("Password values must be strings"))?;
    if text.is_empty() && !creating {
        return Ok(None);
    }
    let length = text.chars().count();
    let mut problems = Vec::new();
    if text.chars().all(char::is_whitespace) {
        problems.push("Password can't be blank");
    }
    if length < 3 {
        problems.push("Password is too short (minimum is 3 characters)");
    }
    if length > 40 {
        problems.push("Password is too long (maximum is 40 characters)");
    }
    if problems.is_empty() {
        return Ok(Some(SqlValue::Text(hash_credential(text)?.stored)));
    }
    Err(fault(if creating {
        format!(
            "API create() CRUD ERROR #6: Create failed for [{entity}]: Validation failed: {}",
            problems.join(", ")
        )
    } else {
        format!(
            "API update() CRUD ERROR #5: Update failed for [{entity}.{field}]: {}",
            problems.join("\n")
        )
    }))
}

/// Salt and hash a password or script key, reporting random-number failures as internal.
fn hash_credential(secret: &str) -> Result<crate::credentials::HashedSecret, ReadError> {
    crate::credentials::hash_secret(secret).map_err(|error| ReadError::Internal(Box::new(error)))
}

/// Validate and hash a new `ApiUser.salted_password` script key.
///
/// Returns `None` when an update leaves the key unchanged, and otherwise the
/// stored hash plus the digest an update echoes. The source creates scripts
/// with an empty key (no API login) unless one is given, validates created
/// keys like passwords, and reports every invalid updated key as too long.
fn script_key_value(
    creating: bool,
    value: &Value,
) -> Result<Option<(SqlValue, Option<String>)>, ReadError> {
    let field = crate::credentials::SCRIPT_KEY_FIELD;
    let failed = |detail: &str| {
        fault(if creating {
            format!("API create() CRUD ERROR #6: Create failed for [ApiUser]: {detail}")
        } else {
            format!("API update() CRUD ERROR #5: Update failed for [ApiUser.{field}]: {detail}")
        })
    };
    let Some(text) = value.as_str() else {
        return Err(failed("no implicit conversion of nil into String"));
    };
    if text.is_empty() {
        return Ok(creating.then_some((SqlValue::Null, None)));
    }
    let length = text.chars().count();
    let mut problems = Vec::new();
    if text.chars().all(char::is_whitespace) {
        problems.push("Password can't be blank");
    }
    if length < 3 {
        problems.push("Password is too short (minimum is 3 characters)");
    }
    if length > 40 {
        problems.push("Password is too long (maximum is 40 characters)");
    }
    if !problems.is_empty() {
        return Err(if creating {
            failed(&format!("Validation failed: {}", problems.join(", ")))
        } else {
            failed("Password is too long (maximum is 40 characters)")
        });
    }
    let hashed = hash_credential(text)?;
    Ok(Some((
        SqlValue::Text(hashed.stored),
        (!creating).then_some(hashed.digest),
    )))
}

/// Store a `jsonb` value the way PostgreSQL normalizes it.
///
/// Object keys are sorted by length and then bytes, numbers are rewritten in
/// PostgreSQL's `numeric` form (`1e+20` becomes `100000000000000000000`), and
/// strings can't contain NUL characters.
fn jsonb_value(
    creating: bool,
    entity: &str,
    field: &str,
    value: &Value,
) -> Result<SqlValue, ReadError> {
    if value.is_null() {
        return Ok(SqlValue::Null);
    }
    let normalized = jsonb_normalize(value).ok_or_else(|| {
        let detail = "PG::UntranslatableCharacter: ERROR:  unsupported Unicode escape sequence\n";
        fault(if creating {
            format!("API create() CRUD ERROR #6: Create failed for [{entity}]: {detail}")
        } else {
            format!("API update() CRUD ERROR #5: Update failed for [{entity}.{field}]: {detail}")
        })
    })?;
    Ok(SqlValue::Text(normalized.to_string()))
}

/// Rebuild one JSON value in PostgreSQL `jsonb` order, or `None` if it contains NUL.
fn jsonb_normalize(value: &Value) -> Option<Value> {
    Some(match value {
        Value::String(text) if text.contains('\0') => return None,
        Value::Number(number) => {
            serde_json::from_str(&jsonb_number(&number.to_string())).unwrap_or(value.clone())
        }
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(jsonb_normalize)
                .collect::<Option<Vec<_>>>()?,
        ),
        Value::Object(object) => {
            let mut entries = object.iter().collect::<Vec<_>>();
            entries.sort_by(|(left, _), (right, _)| {
                left.len()
                    .cmp(&right.len())
                    .then_with(|| left.as_bytes().cmp(right.as_bytes()))
            });
            let mut normalized = serde_json::Map::new();
            for (key, item) in entries {
                if key.contains('\0') {
                    return None;
                }
                normalized.insert(key.clone(), jsonb_normalize(item)?);
            }
            Value::Object(normalized)
        }
        _ => value.clone(),
    })
}

/// Rewrite a JSON number literal in PostgreSQL's `numeric` output form.
///
/// The number keeps the decimal places written after the point minus the
/// exponent, so `1.0` stays `1.0` and `1.5e-07` becomes `0.00000015`.
fn jsonb_number(literal: &str) -> String {
    let (negative, unsigned) = match literal.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, literal),
    };
    let (mantissa, exponent) = match unsigned.split_once(['e', 'E']) {
        Some((mantissa, exponent)) => (mantissa, exponent.parse::<i64>().unwrap_or(0)),
        None => (unsigned, 0),
    };
    let (whole, fraction) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    let mut digits = format!("{whole}{fraction}");
    let shift = exponent - fraction.len() as i64;
    let scale = usize::try_from(-shift).unwrap_or(0);
    if shift > 0 {
        digits.push_str(&"0".repeat(usize::try_from(shift).unwrap_or(0)));
    }
    if digits.len() <= scale {
        digits.insert_str(0, &"0".repeat(scale + 1 - digits.len()));
    }
    let (integer, decimals) = digits.split_at(digits.len() - scale);
    let integer = integer.trim_start_matches('0');
    let integer = if integer.is_empty() { "0" } else { integer };
    let zero = integer == "0" && decimals.bytes().all(|byte| byte == b'0');
    let sign = if negative && !zero { "-" } else { "" };
    if scale == 0 {
        format!("{sign}{integer}")
    } else {
        format!("{sign}{integer}.{decimals}")
    }
}

/// Distinguish JSON integer tokens from floating-point tokens, including oversized integers.
pub(super) fn json_integer(value: &Value) -> bool {
    match value {
        Value::Number(number) => !number.to_string().contains(['.', 'e', 'E']),
        _ => false,
    }
}

/// Normalize source-compatible second-precision datetimes and offsets to UTC storage.
fn datetime_value(
    transaction: &Transaction<'_>,
    entity: &str,
    field: &str,
    value: &Value,
) -> Result<SqlValue, ReadError> {
    let text = value
        .as_str()
        .ok_or_else(|| fault(format!("Invalid datetime value for {entity}.{field}")))?;
    let invalid = || {
        fault(format!(
            "Invalid date time format: {text}. Correct format is 2011-01-21T13:26:09Z (UTC) or 2011-01-21T13:26:09-07:00 (UTC Offset)"
        ))
    };
    let bytes = text.as_bytes();
    if !matches!(bytes.len(), 20 | 25)
        || bytes[4] != b'-'
        || bytes[7] != b'-'
        || bytes[10] != b'T'
        || bytes[13] != b':'
        || bytes[16] != b':'
        || (bytes.len() == 20 && bytes[19] != b'Z')
        || (bytes.len() == 25 && (!matches!(bytes[19], b'+' | b'-') || bytes[22] != b':'))
        || !bytes.iter().enumerate().all(|(index, byte)| {
            matches!(index, 4 | 7 | 10 | 13 | 16 | 19 | 22) || byte.is_ascii_digit()
        })
    {
        return Err(invalid());
    }
    let number = |start, end| text[start..end].parse::<i64>().map_err(|_| invalid());
    let year = number(0, 4)?;
    let month = number(5, 7)?;
    let day = number(8, 10)?;
    let hour = number(11, 13)?;
    let minute = number(14, 16)?;
    let second = number(17, 19)?;
    let offset = if bytes.len() == 25 {
        let minutes = number(20, 22)? * 60 + number(23, 25)?;
        if minutes >= 24 * 60 {
            return Err(invalid());
        }
        if bytes[19] == b'+' { minutes } else { -minutes }
    } else {
        0
    };
    if !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || hour > 24
        || minute > 59
        || second > 60
        || (hour == 24 && (minute != 0 || second != 0))
    {
        return Err(invalid());
    }
    let normalized: Option<String> = transaction.query_row(
        "SELECT strftime('%Y-%m-%dT%H:%M:%SZ', ?1, ?2, ?3)",
        (
            format!("{year:04}-{month:02}-01 00:00:00"),
            format!("{} days", day - 1),
            format!(
                "{} seconds",
                hour * 3600 + minute * 60 + second - offset * 60
            ),
        ),
        |row| row.get(0),
    )?;
    let normalized = normalized.filter(|value| super::read::valid_datetime(value)).ok_or_else(|| {
        fault(format!("API update() CRUD ERROR #5: Update failed for [{entity}.{field}]: Invalid statement."))
    })?;
    Ok(SqlValue::Text(normalized))
}

/// Update an entity's modification time and attributed author when available.
fn touch_updated_at(
    entity: &schema::Entity,
    transaction: &Transaction<'_>,
    name: &str,
    id: i64,
) -> Result<(), ReadError> {
    if let Some(field) = entity.fields.get("updated_at")
        && matches!(field.data_type, FieldType::DateTime(_))
        && let Some(column) = field.storage.scalar_column()
    {
        transaction.execute(
            &format!(
                "UPDATE {} SET {} = strftime('%Y-%m-%dT%H:%M:%SZ', 'now') WHERE id = ?1",
                schema::quote(name),
                schema::quote(column)
            ),
            [id],
        )?;
    }
    if let Some(field) = entity.fields.get("updated_by")
        && let FieldType::Entity(metadata) = &field.data_type
        && let Some((type_column, id_column)) = field.storage.entity_columns()
        && let Some((kind, actor_id)) = current_actor(transaction)?
        && metadata
            .allowed_types()?
            .is_none_or(|types| types.contains(&kind.as_str()))
    {
        transaction.execute(
            &format!(
                "UPDATE {} SET {} = ?1, {} = ?2 WHERE id = ?3",
                schema::quote(name),
                schema::quote(type_column),
                schema::quote(id_column),
            ),
            (&kind, actor_id, id),
        )?;
    }
    Ok(())
}

/// Store a serializable value as JSON text, keeping its keys and numbers as sent.
///
/// The validation pass already rejected values that aren't hashes, arrays, or
/// `None`. `Project.tracking_settings` also rejects arrays when it reads them.
fn serializable_value(entity: &str, field: &str, value: &Value) -> Result<SqlValue, ReadError> {
    match value {
        Value::Null => Ok(SqlValue::Null),
        Value::Array(_) if (entity, field) == ("Project", "tracking_settings") => Err(fault(
            "API update() CRUD ERROR #5: Update failed for [Project.tracking_settings]: no implicit conversion of String into Integer",
        )),
        _ => Ok(SqlValue::Text(value.to_string())),
    }
}

/// Validate entity-type values against the source's JavaScript entity list, which
/// includes its Connection entities but not joins fake-sg generated, and list
/// them in the source's order when a value is invalid. Empty text clears the value.
fn entity_type_value(
    schema: &Schema,
    method: &str,
    entity: &str,
    field: &str,
    value: &Value,
) -> Result<SqlValue, ReadError> {
    if value.is_null() {
        return Ok(SqlValue::Null);
    }
    let name = value.as_str().ok_or_else(|| {
        fault(format!(
            "API {method}() {entity}.{field} expected [String, NilClass] data type(s) but got {}:\n{}",
            ruby_class(value),
            super::read::ruby_value(value)
        ))
    })?;
    if name.is_empty() {
        return Ok(SqlValue::Null);
    }
    if !schema.javascript_order.iter().any(|valid| valid == name) {
        let valid = schema
            .javascript_order
            .iter()
            .map(|valid| format!("'{valid}'"))
            .collect::<Vec<_>>()
            .join(", ");
        return Err(fault(format!(
            "API update() CRUD ERROR #5: Update failed for [{entity}.{field}]: '{name}' is not a valid entity type. Valid entity types: {valid}."
        )));
    }
    Ok(SqlValue::Text(name.to_owned()))
}

/// Describe a JSON value using the Ruby class names reported by the source API.
pub(super) fn ruby_class(value: &Value) -> &'static str {
    match value {
        Value::Null => "NilClass",
        Value::Bool(true) => "TrueClass",
        Value::Bool(false) => "FalseClass",
        Value::Number(_) if json_integer(value) => "Integer",
        Value::Number(_) => "Float",
        Value::String(_) => "String",
        Value::Array(_) => "Array",
        Value::Object(_) => "Hash",
    }
}

/// Validate observed color formats and preserve Task-specific normalization.
///
/// `Task.color` has its own named colors and messages. Every other color field
/// accepts only `r,g,b` text exactly as written, or `None`.
fn color_value(
    method: &str,
    entity: &str,
    field: &str,
    value: &Value,
) -> Result<SqlValue, ReadError> {
    let task = (entity, field) == ("Task", "color");
    if !task && value.is_null() {
        return Ok(SqlValue::Null);
    }
    let task_help = "Unsupported format for Task color field. The Task color can not be nil, the expected format is r,g,b where the values of r,g and b are in the range 0-255. The value of the color can also be set using the legacy color strings which are; Blue, Orange, Pink, Red, Green, Purple, Grey and Black. The value can also be set to the value pipeline_step to indicate that the Gantt bar should render using the color of the Task's Pipeline Step.";
    if value.is_null() {
        return Err(fault(format!(
            "API update() CRUD ERROR #5: Update failed for [Task.color]:  (task.rb) Value cannot be nil for Task.color.{task_help}"
        )));
    }
    let text = value.as_str().ok_or_else(|| {
        fault(format!(
            "API {method}() {entity}.{field} expected [String, NilClass] data type(s) but got {}:\n{}",
            ruby_class(value),
            super::read::ruby_value(value)
        ))
    })?;
    let input = if task { text.trim() } else { text };
    if task {
        let named = match input.to_ascii_lowercase().as_str() {
            "blue" => Some("2,149,216"),
            "orange" => Some("253,141,3"),
            "pink" => Some("254,125,179"),
            "red" => Some("253,1,0"),
            "green" => Some("29,215,46"),
            "purple" => Some("183,0,188"),
            "grey" => Some("129,129,129"),
            "black" => Some("45,45,45"),
            _ => None,
        };
        if let Some(named) = named {
            return Ok(SqlValue::Text(named.to_owned()));
        }
        if input == "pipeline_step" {
            return Ok(SqlValue::Text(input.to_owned()));
        }
    }
    let parts: Vec<_> = input.split(',').collect();
    let is_format = parts.len() == 3
        && parts
            .iter()
            .all(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()));
    let numbers: Option<Vec<u8>> = if is_format {
        parts.iter().map(|part| part.parse::<u8>().ok()).collect()
    } else {
        None
    };
    if let Some(numbers) = numbers {
        return Ok(SqlValue::Text(if task {
            numbers
                .iter()
                .map(u8::to_string)
                .collect::<Vec<_>>()
                .join(",")
        } else {
            text.to_owned()
        }));
    }
    if !task {
        let category = if is_format { "range in" } else { "format for" };
        return Err(fault(format!(
            "API {method}() invalid {category} color value:\n{}\nCorrect format is '127,127,127' with values from 0 to 255 inclusive.",
            super::read::ruby_value(value)
        )));
    }
    let problem = if parts.len() == 3 {
        if is_format {
            "At least one component value is out of range (must be between 0 and 255, inclusive)"
        } else {
            "At least one component value is not valid (must be between 0 and 255 inclusive)"
        }
    } else if parts.len() == 1 && !input.is_empty() {
        "Value is not a valid color token"
    } else {
        "The value is not a valid color expression"
    };
    Err(fault(format!(
        "API update() CRUD ERROR #5: Update failed for [Task.color]:  (task.rb) {problem}: [{input}]{task_help}"
    )))
}

/// Read the active `(entity_type, entity_id)` targets of a routed multi-entity field.
pub(super) fn read_multi_links(
    schema: &Schema,
    transaction: &Transaction<'_>,
    owner: &str,
    owner_id: i64,
    field_name: &str,
) -> Result<Option<Vec<(String, i64)>>, ReadError> {
    let Some(field) = schema
        .entities
        .get(owner)
        .and_then(|entity| entity.fields.get(field_name))
    else {
        return Ok(None);
    };
    if !matches!(field.data_type, FieldType::MultiEntity(_)) {
        return Ok(None);
    }
    let route = super::read::multi_route(schema, owner, field_name, field)?;
    let has_retirement: bool = transaction.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='_fake_sg_retired_entities')",
        [],
        |row| row.get(0),
    )?;
    let source_type = schema::quote(route.source_type);
    let source_id = schema::quote(route.source_id);
    let target_type = schema::quote(route.target_type);
    let target_id = schema::quote(route.target_id);
    let visibility = if has_retirement {
        super::read::connection_visibility(&route, "c")
    } else {
        String::new()
    };
    let active_connection = if has_retirement {
        " AND NOT EXISTS (SELECT 1 FROM _fake_sg_retired_entities r WHERE r.entity_type = ?3 AND r.entity_id = c.id)"
    } else {
        " AND ?3 IS NOT NULL"
    };
    let source = super::read::route_source(&route);
    let mut statement = transaction.prepare(&format!(
        "SELECT c.{target_type}, c.{target_id} FROM {source} c \
         WHERE c.{source_type} = ?1 AND c.{source_id} = ?2{active_connection}{visibility}"
    ))?;
    let rows = statement
        .query_map((owner, owner_id, route.join), |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(Some(rows))
}

/// Reconcile a routed multi-entity field without replacing unchanged Connection rows.
#[allow(clippy::too_many_arguments)]
fn update_multi(
    schema: &Schema,
    transaction: &Transaction<'_>,
    owner: &str,
    owner_id: i64,
    field: &schema::Field,
    entry: &Value,
    method: &str,
    prefs: &SitePreferences,
    owner_project_id: Option<i64>,
    permissions: Option<&super::permissions::ReadPermissions>,
) -> Result<bool, ReadError> {
    let field_name = entry
        .get("field_name")
        .and_then(Value::as_str)
        .ok_or_else(|| fault("Mutation field name must be a string"))?;
    if !matches!(field.data_type, FieldType::MultiEntity(_)) {
        return Err(fault("Not a multi-entity field"));
    }
    let mode = entry
        .get("multi_entity_update_mode")
        .map_or(Some("set"), Value::as_str)
        .filter(|mode| matches!(*mode, "set" | "add" | "remove"))
        .ok_or_else(|| {
            fault(format!(
                "API {method}() invalid/missing string 'multi_entity_update_mode':\n{}",
                super::read::ruby_value(entry)
            ))
        })?;
    let value = entry
        .get("value")
        .ok_or_else(|| fault("Mutation field value is missing"))?;
    let links = value.as_array().ok_or_else(|| {
        fault(format!(
            "API {method}() {owner}.{field_name} expected [Array] data type(s) but got {}:\n{}",
            ruby_class(value),
            super::read::ruby_value(value)
        ))
    })?;
    let has_retirement: bool = transaction.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='_fake_sg_retired_entities')",
        [],
        |row| row.get(0),
    )?;
    let visibility_clock = if permissions.is_some() && !links.is_empty() {
        Some(transaction.query_row("SELECT datetime('now')", [], |row| row.get::<_, String>(0))?)
    } else {
        None
    };
    let mut desired = std::collections::BTreeSet::new();
    for link in links {
        let (kind, id) = entity_hash(schema, method, link)?;
        if let Some(detail) = link_type_error(method, owner, field_name, field, kind, false)? {
            return Err(fault(format!(
                "API update() CRUD ERROR #5: Update failed for [{owner}.{field_name}]: {detail}"
            )));
        }
        if id <= 0 {
            return Err(illegal_link(owner, field_name));
        }
        let exists: bool = transaction.query_row(
            &format!(
                "SELECT EXISTS(SELECT 1 FROM {} WHERE id = ?1)",
                schema::quote(kind)
            ),
            [id],
            |row| row.get(0),
        )?;
        let retired = has_retirement && transaction.query_row(
            "SELECT EXISTS(SELECT 1 FROM _fake_sg_retired_entities WHERE entity_type = ?1 AND entity_id = ?2)",
            (kind, id),
            |row| row.get::<_, bool>(0),
        )?;
        if !exists || retired {
            return Err(illegal_link(owner, field_name));
        }
        if let (Some(permissions), Some(clock)) = (permissions, &visibility_clock)
            && !permissions.record_visible(schema, transaction, kind, id, clock, has_retirement)?
        {
            return Err(illegal_link(owner, field_name));
        }
        desired.insert((kind.to_owned(), id));
    }
    let route = super::read::multi_route(schema, owner, field_name, field)?;
    let table = schema::quote(route.join);
    if route.reverse_columns.is_none() {
        initialize_id_sequence(transaction, route.join)?;
    } else if desired.iter().any(|(kind, _)| kind != route.join) {
        return Err(illegal_link(owner, field_name));
    }
    let source_type = schema::quote(route.source_type);
    let source_id = schema::quote(route.source_id);
    let target_type = schema::quote(route.target_type);
    let target_id = schema::quote(route.target_id);
    let visibility = if has_retirement {
        super::read::connection_visibility(&route, "c")
    } else {
        String::new()
    };
    let active_connection = if has_retirement {
        " AND NOT EXISTS (SELECT 1 FROM _fake_sg_retired_entities r WHERE r.entity_type = ?3 AND r.entity_id = c.id)"
    } else {
        " AND ?3 IS NOT NULL"
    };
    let source = super::read::route_source(&route);
    let mut statement = transaction.prepare(&format!(
        "SELECT c.id, c.{target_type}, c.{target_id}, (1 {visibility}) FROM {source} c WHERE c.{source_type} = ?1 AND c.{source_id} = ?2{active_connection}"
    ))?;
    let rows = statement
        .query_map((owner, owner_id, route.join), |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, bool>(3)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    drop(statement);
    let mut existing = std::collections::BTreeMap::new();
    for (id, kind, target, visible) in rows {
        if existing.insert((kind, target), (id, visible)).is_some() {
            return Err(fault(format!(
                "Duplicate connection for {owner}.{field_name}"
            )));
        }
    }
    let mut changed = false;
    if mode != "add" {
        for (link, (id, visible)) in &existing {
            let remove = if mode == "set" {
                !desired.contains(link)
            } else {
                desired.contains(link)
            };
            if remove && *visible {
                if let Some((kind, target)) = route.reverse_columns {
                    transaction.execute(
                        &format!(
                            "UPDATE {table} SET {} = NULL, {} = NULL WHERE id = ?1",
                            schema::quote(kind),
                            schema::quote(target)
                        ),
                        [id],
                    )?;
                    touch_updated_at(&schema.entities[route.join], transaction, route.join, *id)?;
                } else {
                    if prefs.generate_events_on_join_model_deletion()
                        && is_api_entity(schema, route.join)
                    {
                        let conn_project = super::event_log::entity_project_id(
                            schema,
                            transaction,
                            owner,
                            owner_id,
                        )?;
                        super::event_log::log_join_model_deletion(
                            schema,
                            transaction,
                            route.join,
                            *id,
                            owner,
                            owner_id,
                            field_name,
                            &link.0,
                            link.1,
                            conn_project,
                        )?;
                    }
                    transaction.execute(&format!("DELETE FROM {table} WHERE id = ?1"), [id])?;
                }
                changed = true;
            }
        }
    }
    if mode != "remove" {
        let enforce_polymorphic = prefs.enforce_type_validation_polymorphic_multi_entities_fields();
        let check_projects = prefs.enable_projects_checks_on_entity_field_updates();
        for (kind, id) in &desired {
            if !existing.contains_key(&(kind.clone(), *id)) {
                if enforce_polymorphic
                    && let Some(detail) =
                        link_type_error(method, owner, field_name, field, kind, true)?
                {
                    return Err(fault(format!(
                        "API update() CRUD ERROR #5: Update failed for [{owner}.{field_name}]: {detail}"
                    )));
                }
                if check_projects {
                    validate_cross_project_link(
                        schema,
                        transaction,
                        owner,
                        owner_project_id,
                        field_name,
                        kind,
                        *id,
                    )?;
                }
            }
            if existing.contains_key(&(kind.clone(), *id)) {
                continue;
            }
            if owner == "Version"
                && kind == "Playlist"
                && let Some(playlist) = schema.entities.get("Playlist")
                && let Some((true, code)) = playlist_lock_state(playlist, transaction, *id)?
            {
                return Err(fault(format!(
                    "API {method}() CRUD ERROR #104: The Playlist {code} is locked, so no new Version can be connected to it."
                )));
            }
            if let Some((kind_column, id_column)) = route.reverse_columns {
                transaction.execute(
                    &format!(
                        "UPDATE {table} SET {} = ?1, {} = ?2 WHERE id = ?3",
                        schema::quote(kind_column),
                        schema::quote(id_column)
                    ),
                    (owner, owner_id, id),
                )?;
                touch_updated_at(&schema.entities[route.join], transaction, route.join, *id)?;
            } else {
                let connection_id = next_id(transaction, route.join)?;
                transaction.execute(
                    &format!("INSERT INTO {table} (id, {source_type}, {source_id}, {target_type}, {target_id}) VALUES (?1, ?2, ?3, ?4, ?5)"),
                    rusqlite::params![connection_id, owner, owner_id, kind, id],
                )?;
                if route.join == "TaskDependency" {
                    super::dependency::initialize_connection(schema, transaction, connection_id)?;
                }
                if (route.join.ends_with("Connection")
                    || matches!(route.join, "NoteLink" | "TaskDependency"))
                    && schema
                        .entities
                        .get(route.join)
                        .is_some_and(|entity| entity.javascript_schema.is_some())
                {
                    let conn_project =
                        super::event_log::entity_project_id(schema, transaction, owner, owner_id)?;
                    super::event_log::log_entity_new(
                        schema,
                        transaction,
                        route.join,
                        connection_id,
                        conn_project,
                    )?;
                }
            }
            changed = true;
        }
    }
    Ok(changed)
}

/// Read a mutation result on the same connection before publishing its transaction.
fn project(
    schema: &Schema,
    transaction: &Transaction<'_>,
    name: &str,
    id: i64,
    return_fields: Vec<String>,
    retired: bool,
    visibility: super::read::VisibilityMode,
) -> Result<Value, ReadError> {
    let read = json!({
        "type": name, "return_fields": return_fields,
        "filters": {"logical_operator":"and", "conditions":[{"path":"id", "relation":"is", "values":[id]}]},
        "return_only": if retired { "retired" } else { "active" },
        "include_archived_projects": true,
        "_fake_sg_include_drafts": true,
        "paging":{"entities_per_page":1,"current_page":1}
    });
    let result = super::read::read_in_transaction(schema, transaction, Some(&read), visibility)?;
    result
        .get("entities")
        .and_then(Value::as_array)
        .and_then(|rows| rows.first())
        .cloned()
        .ok_or_else(|| fault("Mutated entity could not be read"))
}

/// Trim source-style ASCII boundaries and treat Unicode whitespace-only text as null.
fn normalized_text(value: &str) -> Option<&str> {
    let value =
        value.trim_matches(|character: char| character == '\0' || character.is_ascii_whitespace());
    (!value.chars().all(char::is_whitespace)).then_some(value)
}

/// Match source create and update fault envelopes for an invalid list or status value.
fn invalid_choice(creating: bool, name: &str, field_name: &str, detail: &str) -> ReadError {
    let message = format!("Update failed for [{name}.{field_name}]: {detail}");
    if creating {
        fault(format!(
            "API create() CRUD ERROR #6: Invalid field value, update failed [5 - {message}]"
        ))
    } else {
        fault(format!("API update() CRUD ERROR #5: {message}"))
    }
}

/// Validate a supported scalar value before storing it in SQLite.
fn scalar_value(kind: &FieldType, value: &Value) -> Result<SqlValue, ReadError> {
    if value.is_null() {
        return Ok(SqlValue::Null);
    }
    match kind {
        FieldType::Checkbox(_) => value
            .as_bool()
            .map(|value| SqlValue::Integer(i64::from(value))),
        FieldType::Number(_) => value.as_i64().map(SqlValue::Integer),
        FieldType::Duration(_) => value
            .as_i64()
            .or_else(|| {
                value
                    .as_f64()
                    .filter(|number| {
                        number.is_finite()
                            && *number >= i64::MIN as f64
                            && *number < -(i64::MIN as f64)
                    })
                    .map(|number| number as i64)
            })
            .map(SqlValue::Integer),
        FieldType::Float(_) | FieldType::Currency(_) => {
            if let Value::Number(number) = value {
                return Ok(SqlValue::Real(super::decimal::round(
                    number,
                    kind.as_str(),
                )?));
            }
            None
        }
        FieldType::Percent(_) => value
            .as_f64()
            .filter(|value| value.is_finite())
            .map(SqlValue::Real),
        FieldType::Text(_) => value.as_str().map(|value| {
            normalized_text(value).map_or(SqlValue::Null, |value| SqlValue::Text(value.to_owned()))
        }),
        FieldType::List(_) | FieldType::StatusList(_) => value.as_str().map(|value| {
            if value.chars().all(char::is_whitespace) {
                SqlValue::Null
            } else {
                SqlValue::Text(value.to_owned())
            }
        }),
        FieldType::EntityType(_) => value.as_str().map(|value| SqlValue::Text(value.to_owned())),
        FieldType::Date(_) => value
            .as_str()
            .filter(|value| super::read::valid_date(value))
            .map(|value| SqlValue::Text(value.to_owned())),
        FieldType::DateTime(_) => value
            .as_str()
            .filter(|value| super::read::valid_datetime(value))
            .map(|value| SqlValue::Text(value.to_owned())),
        FieldType::Timecode(_) => value.as_i64().map(SqlValue::Integer),
        FieldType::Url(_) => return web_url_value(value, None),
        _ => {
            return Err(fault(format!(
                "Updating {} fields is not implemented",
                kind.as_str()
            )));
        }
    }
    .ok_or_else(|| fault(format!("Invalid value for {} field", kind.as_str())))
}

/// Create the Attachment associated with a URL and link it to its owner.
fn create_url_attachment(
    schema: &Schema,
    transaction: &Transaction<'_>,
    owner: &str,
    owner_id: i64,
    fields: &[Value],
    url: &Value,
) -> Result<(), ReadError> {
    let project = attachment_project(schema, transaction, owner, owner_id, fields)?;
    let mut attachment_fields = vec![
        json!({"field_name": "this_file", "value": url}),
        json!({
            "field_name": "attachment_links",
            "value": [{"type": owner, "id": owner_id}],
        }),
    ];
    if let Some(project) = project {
        attachment_fields.push(json!({"field_name": "project", "value": project}));
    }
    create(
        schema,
        transaction,
        &json!({"type": "Attachment", "fields": attachment_fields}),
        true,
    )?;
    Ok(())
}

/// Resolve the owning project used for an Attachment created for an entity.
fn attachment_project(
    schema: &Schema,
    transaction: &Transaction<'_>,
    owner: &str,
    owner_id: i64,
    fields: &[Value],
) -> Result<Option<Value>, ReadError> {
    let owner_entity = schema
        .entities
        .get(owner)
        .ok_or_else(|| fault("URL owner schema is unavailable"))?;
    let project = if owner == "Project" {
        Some(json!({"type": "Project", "id": owner_id}))
    } else if let Some(value) = fields.iter().find_map(|field| {
        (field.get("field_name").and_then(Value::as_str) == Some("project"))
            .then(|| field.get("value"))
            .flatten()
    }) {
        (!value.is_null()).then(|| value.clone())
    } else if let Some((kind, id)) = owner_entity
        .fields
        .get("project")
        .and_then(|field| field.storage.entity_columns())
    {
        let link: (Option<String>, Option<i64>) = transaction.query_row(
            &format!(
                "SELECT {}, {} FROM {} WHERE id = ?1",
                schema::quote(kind),
                schema::quote(id),
                schema::quote(owner),
            ),
            [owner_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        match link {
            (None, None) => None,
            (Some(kind), Some(id)) => Some(json!({"type": kind, "id": id})),
            _ => return Err(fault("Invalid URL owner project reference")),
        }
    } else {
        None
    };
    Ok(project)
}

/// Normalize a web URL to the object returned by Shotgun, rejecting unsupported uploads.
fn web_url_value(value: &Value, existing: Option<&Value>) -> Result<SqlValue, ReadError> {
    let object = value
        .as_object()
        .ok_or_else(|| fault("URL mutations require a URL object or null"))?;
    for key in object.keys() {
        if !matches!(
            key.as_str(),
            "url"
                | "name"
                | "content_type"
                | "link_type"
                | "id"
                | "type"
                | "storage"
                | "relative_path"
                | "local_path_linux"
                | "local_path_mac"
                | "local_path_windows"
        ) {
            return Err(fault(format!(
                "API update() unrecognized {key:?} key:\n{}",
                super::read::ruby_value(value)
            )));
        }
    }
    let url = object
        .get("url")
        .and_then(Value::as_str)
        .filter(|url| {
            !url.chars().any(char::is_whitespace)
                && url.contains("://")
                && reqwest::Url::parse(url)
                    .ok()
                    .is_some_and(|url| url.host_str().is_some())
        })
        .ok_or_else(|| {
            fault(format!(
                "API update() invalid/missing url hash string 'url':\n{}",
                super::read::ruby_value(value)
            ))
        })?;
    let optional_string = |key: &str| -> Result<Option<&str>, ReadError> {
        match object.get(key) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(value)) => Ok(Some(value)),
            _ => Err(fault(format!(
                "API update() invalid/missing url hash string '{key}':\n{}",
                super::read::ruby_value(value)
            ))),
        }
    };
    let existing = existing.filter(|existing| {
        existing.get("link_type").and_then(Value::as_str) == Some("web")
            && existing.get("url").and_then(Value::as_str) == Some(url)
    });
    let name = match optional_string("name")? {
        Some("") => url,
        Some(name) => name,
        None => existing
            .and_then(|value| value.get("name"))
            .and_then(Value::as_str)
            .unwrap_or(url),
    };
    let content_type = match optional_string("content_type")? {
        Some("") => None,
        Some(value) => Some(value),
        None => existing
            .and_then(|value| value.get("content_type"))
            .and_then(Value::as_str),
    };
    Ok(SqlValue::Text(
        json!({
            "url": url, "name": name, "content_type": content_type, "link_type": "web"
        })
        .to_string(),
    ))
}

/// Retire or revive an existing record without destroying its stored values.
fn retire(
    schema: &Schema,
    transaction: &Transaction<'_>,
    method: &str,
    params: &Value,
) -> Result<Value, ReadError> {
    let prefs = SitePreferences::load(transaction);
    let (name, entity) = request_entity(schema, &prefs, method, params)?;
    let id = request_id(method, params)?;
    let exists: Option<i64> = transaction
        .query_row(
            &format!("SELECT id FROM {} WHERE id = ?1", schema::quote(name)),
            [id],
            |row| row.get(0),
        )
        .optional()?;
    if exists.is_none() {
        return Err(fault(format!(
            "API {method}() CRUD ERROR #3: Entity of type [{name}] with id={id} does not exist."
        )));
    }
    if let Some(permissions) = super::permissions::ReadPermissions::load(schema, transaction)? {
        permissions.check_retire(schema, transaction, name, id, method)?;
    }
    if entity
        .javascript_schema
        .as_ref()
        .and_then(|value| value.get("retireable"))
        .and_then(Value::as_bool)
        == Some(false)
    {
        if name == "EventLogEntry" {
            let verb = if method == "delete" {
                "deleted"
            } else {
                "revived"
            };
            return Err(fault(format!(
                "API {method}() CRUD ERROR #4: Entity of type EventLogEntry can not be {verb} by this user. Rule: Admin -- PermissionRule 271: DENY retire_entity FOR entity_type => EventLogEntry"
            )));
        }
        if method == "revive" {
            return Ok(json!(false));
        }
        return Err(fault(format!(
            "API delete() CRUD ERROR #10: Delete failed for [{name} with id={id}]: Entity type {name} doesn't respond to retirement"
        )));
    }
    transaction.execute_batch(
        "CREATE TABLE IF NOT EXISTS _fake_sg_retired_entities (
            entity_type TEXT NOT NULL, entity_id INTEGER NOT NULL,
            PRIMARY KEY (entity_type, entity_id)
        );
        CREATE TABLE IF NOT EXISTS _fake_sg_retirement_times (
            entity_type TEXT NOT NULL, entity_id INTEGER NOT NULL, retired_at INTEGER NOT NULL,
            PRIMARY KEY (entity_type, entity_id)
        )",
    )?;
    let retired_at: Option<i64> = transaction
        .query_row(
            "SELECT retired_at FROM _fake_sg_retirement_times WHERE entity_type = ?1 AND entity_id = ?2",
            (name, id),
            |row| row.get(0),
        )
        .optional()?;
    // Retired saved filters are hidden from their owner, so deleting one again is refused.
    if method == "delete" && name == "SavedFilter" && is_retired(transaction, name, id)? {
        return Err(fault(
            "API delete() CRUD ERROR #181: Entity can not be accessed by this user.",
        ));
    }
    let changed = if method == "delete" {
        transaction.execute(
            "INSERT OR IGNORE INTO _fake_sg_retired_entities (entity_type, entity_id) VALUES (?1, ?2)",
            (name, id),
        )?
    } else {
        transaction.execute(
            "DELETE FROM _fake_sg_retired_entities WHERE entity_type = ?1 AND entity_id = ?2",
            (name, id),
        )?
    };
    if changed != 0 {
        if method == "delete" && name == "Reply" {
            validate_reply_deletion(schema, entity, transaction, id)?;
        }
        if method == "revive" && name == "Contract" {
            validate_contract_revival(entity, transaction, id)?;
        }
        if method == "revive" && matches!(name, "Tag" | "Project") {
            validate_unique_name(entity, transaction, name, id, "revive")?;
        }
        if method == "revive" && matches!(name, "HumanUser" | "PublishedFileType") {
            validate_revival_uniqueness(entity, transaction, name, id)?;
        }
        if method == "delete" {
            record_retirement_time(transaction, name, id)?;
        }
        touch_updated_at(entity, transaction, name, id)?;
        let previous_utc = retired_at.map(super::event_log::format_retirement_utc);
        let retirement_utc = if method == "delete" {
            Some(
                transaction
                    .query_row(
                        "SELECT retired_at FROM _fake_sg_retirement_times WHERE entity_type = ?1 AND entity_id = ?2",
                        (name, id),
                        |row| row.get::<_, i64>(0),
                    )
                    .optional()?
                    .map(super::event_log::format_retirement_utc)
                    .unwrap_or_else(super::event_log::now_retirement_utc),
            )
        } else {
            None
        };
        transaction.execute_batch(
            "CREATE TABLE IF NOT EXISTS _fake_sg_automatic_retirements (
                entity_type TEXT NOT NULL, entity_id INTEGER NOT NULL,
                cause_type TEXT NOT NULL, cause_id INTEGER NOT NULL,
                PRIMARY KEY (entity_type, entity_id)
            )",
        )?;
        if method == "revive" {
            transaction.execute(
                "DELETE FROM _fake_sg_automatic_retirements WHERE entity_type = ?1 AND entity_id = ?2",
                (name, id),
            )?;
        }
        if name == "Project" {
            retire_entity_connections(schema, transaction, name, id, method == "delete")?;
            super::event_log::log_retirement_date_change(
                schema,
                transaction,
                name,
                id,
                previous_utc.as_deref().filter(|_| method == "revive"),
                retirement_utc.as_deref(),
            )?;
        }
        super::follow::on_retire_or_revive(transaction, name, id, method == "delete")?;
        if name == "Project" {
            retire_project_entities(schema, transaction, id, method == "delete", retired_at)?;
        } else {
            cascade_dependents(schema, transaction, name, id, method == "delete")?;
        }
        if name == "Task" {
            // Tasks that depended on this one follow their remaining dependencies.
            for dependent in super::dependency::downstream_ids(schema, transaction, id, true)? {
                super::dependency::refresh(
                    schema,
                    transaction,
                    dependent,
                    super::dependency::Snap::Unpinned,
                )?;
            }
            if method == "revive" {
                super::dependency::refresh(
                    schema,
                    transaction,
                    id,
                    super::dependency::Snap::Unpinned,
                )?;
            }
        } else if name == "TaskDependency" {
            if let Some(task) = super::dependency::dependency_task(schema, transaction, id)? {
                if method == "revive" && super::dependency::causes_loop(schema, transaction, task)?
                {
                    return Err(fault(format!(
                        "API revive() CRUD ERROR #10: Revive failed for [TaskDependency with id={id}]: {}",
                        super::dependency::LOOP
                    )));
                }
                super::dependency::refresh(
                    schema,
                    transaction,
                    task,
                    super::dependency::Snap::Unpinned,
                )?;
            }
        } else if name == "HumanUser" {
            let tasks = super::schedule::recalculate_user(schema, transaction, id)?;
            if let Some(task) = schema.entities.get("Task") {
                for task_id in tasks {
                    touch_updated_at(task, transaction, "Task", task_id)?;
                    super::dependency::cascade(schema, transaction, task_id)?;
                }
            }
        } else if name == "WorkDayRule" {
            recalculate_rule_tasks(schema, transaction, id, method == "revive")?;
        }
        if method == "revive" {
            transaction.execute(
                "DELETE FROM _fake_sg_retirement_times WHERE entity_type = ?1 AND entity_id = ?2",
                (name, id),
            )?;
            if name == "Project" {
                super::event_log::log_revival_event(schema, transaction, name, id)?;
            } else {
                super::event_log::log_entity_revival(
                    schema,
                    transaction,
                    name,
                    id,
                    previous_utc.as_deref(),
                )?;
            }
        } else {
            let ret_utc = retirement_utc.unwrap_or_else(super::event_log::now_retirement_utc);
            if name == "Project" {
                super::event_log::log_retirement_event(schema, transaction, name, id, &ret_utc)?;
            } else {
                super::event_log::log_entity_retirement(schema, transaction, name, id, &ret_utc)?;
            }
        }
    }
    Ok(json!(changed != 0))
}

/// Reject deleting a Reply when its linked parent is absent or retired.
fn validate_reply_deletion(
    schema: &Schema,
    entity: &schema::Entity,
    transaction: &Transaction<'_>,
    id: i64,
) -> Result<(), ReadError> {
    let (type_column, id_column) = entity
        .fields
        .get("entity")
        .and_then(|field| field.storage.entity_columns())
        .ok_or_else(|| fault("Reply.entity storage is unavailable"))?;
    let (parent_type, parent_id): (Option<String>, Option<i64>) = transaction.query_row(
        &format!(
            "SELECT {}, {} FROM {} WHERE id = ?1",
            schema::quote(type_column),
            schema::quote(id_column),
            schema::quote("Reply")
        ),
        [id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    let active = if let (Some(kind), Some(parent_id)) = (parent_type, parent_id) {
        if schema.entities.contains_key(&kind) {
            transaction.query_row(
                &format!(
                    "SELECT EXISTS(SELECT 1 FROM {} WHERE id = ?1) AND NOT EXISTS \
                     (SELECT 1 FROM _fake_sg_retired_entities WHERE entity_type = ?2 AND entity_id = ?1)",
                    schema::quote(&kind)
                ),
                (parent_id, kind),
                |row| row.get::<_, bool>(0),
            )?
        } else {
            false
        }
    } else {
        false
    };
    if !active {
        return Err(fault(format!(
            "API delete() CRUD ERROR #10: Delete failed for [Reply with id={id}]: undefined method 'reflect_on_association' for class NilClass"
        )));
    }
    Ok(())
}

/// Reject duplicate active Project names and case-insensitive Tag names.
fn validate_unique_name(
    entity: &schema::Entity,
    transaction: &Transaction<'_>,
    kind: &str,
    id: i64,
    method: &str,
) -> Result<(), ReadError> {
    let column = entity
        .fields
        .get("name")
        .and_then(|field| field.storage.scalar_column())
        .map(schema::quote)
        .ok_or_else(|| fault(format!("{kind} name storage is unavailable")))?;
    let retired: bool = transaction.query_row(
        "SELECT EXISTS(SELECT 1 FROM _fake_sg_retired_entities WHERE entity_type = ?1 AND entity_id = ?2)",
        (kind, id),
        |row| row.get(0),
    )?;
    if retired {
        return Ok(());
    }
    let name: Option<String> = transaction.query_row(
        &format!("SELECT {column} FROM {} WHERE id = ?1", schema::quote(kind)),
        [id],
        |row| row.get(0),
    )?;
    let name = name.ok_or_else(|| fault(format!("{kind} name is missing")))?;
    let mut statement = transaction.prepare(&format!(
        "SELECT t.{column} FROM {} t WHERE t.id != ?1 AND t.{column} IS NOT NULL AND NOT EXISTS \
         (SELECT 1 FROM _fake_sg_retired_entities r WHERE r.entity_type = ?2 AND r.entity_id = t.id)",
        schema::quote(kind)
    ))?;
    let names = statement.query_map((id, kind), |row| row.get::<_, String>(0))?;
    for existing in names {
        let existing = existing?;
        if if kind == "Tag" {
            existing.to_lowercase() == name.to_lowercase()
        } else {
            existing == name
        } {
            return Err(fault(match (kind, method) {
                (_, "create") => format!(
                    "API create() CRUD ERROR #61: Create failed for [{kind}]: The value for the {kind} Name field is required to be unique. <br> "
                ),
                (_, "update") => format!(
                    "API update() CRUD ERROR #51: Update failed for [{kind}.name]: The value for the {kind} Name field is required to be unique. <br> "
                ),
                ("Tag", "revive") => format!(
                    "API revive() CRUD ERROR #10: Revive failed for [Tag with id={id}]: PG::InFailedSqlTransaction: ERROR:  current transaction is aborted, commands ignored until end of transaction block\n: SELECT \"display_columns\".* FROM \"display_columns\"  WHERE \"display_columns\".\"retirement_date\" IS NULL AND \"display_columns\".\"entity_type\" = 'Tag'"
                ),
                ("Project", "revive") => format!(
                    "API revive() CRUD ERROR #10: Revive failed for [Project with id={id}]: Can't revive the Project because the column 'Project Name' (name) has a non-unique value '{name}'."
                ),
                _ => return Err(fault("Invalid unique-name operation")),
            }));
        }
    }
    Ok(())
}

/// Translate legacy `tag_list` write fields into `tags` Tag entity links when
/// `enable_tag_list_translation` is enabled.
///
/// Like the source, this runs before anything else checks the request, on
/// every entity type: `tag_list` accepts a string or array of strings
/// (faulting before any Tag is made otherwise), finds active Tags by name
/// case-insensitively or creates them, and becomes a `tags` entry of
/// `{type, id, name}` links that later faults echo. Tags are made on the
/// caller's behalf, so Tag create, field, and visibility rules don't apply.
/// Returns the rewritten request and whether a `tag_list` entry was rewritten,
/// so the result can report `tag_list` instead of `tags`.
fn translate_tag_list(
    schema: &Schema,
    transaction: &Transaction<'_>,
    params: &Value,
    prefs: &SitePreferences,
) -> Result<(Value, bool), ReadError> {
    let mut params = params.clone();
    if !prefs.enable_tag_list_translation() {
        return Ok((params, false));
    }
    let Some(fields) = params.get_mut("fields").and_then(Value::as_array_mut) else {
        return Ok((params, false));
    };
    let mut rewritten_any = false;
    for entry in fields {
        if entry.get("field_name").and_then(Value::as_str) != Some("tag_list") {
            continue;
        }
        let Some(entry) = entry.as_object_mut() else {
            continue;
        };
        let value = entry
            .get("value")
            .ok_or_else(|| fault("Mutation field value is missing"))?;
        let list_fault =
            || fault("Uncaught exception! Name List must be a string or array of strings");
        let names: Vec<String> = match value {
            Value::Null => Vec::new(),
            Value::String(text) => text
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .collect(),
            Value::Array(items) => {
                let mut out = Vec::with_capacity(items.len());
                for item in items {
                    let trimmed = item.as_str().ok_or_else(list_fault)?.trim();
                    if !trimmed.is_empty() {
                        out.push(trimmed.to_owned());
                    }
                }
                out
            }
            _ => return Err(list_fault()),
        };
        let mut tag_refs = Vec::with_capacity(names.len());
        if let Some(tag_entity) = schema.entities.get("Tag")
            && let Some(name_col) = tag_entity
                .fields
                .get("name")
                .and_then(|field| field.storage.scalar_column())
        {
            for tag_name in names {
                let existing: Option<(i64, Option<String>)> = transaction
                    .query_row(
                        &format!(
                            "SELECT id, {name} FROM \"Tag\" WHERE lower({name}) = lower(?1) \
                             AND NOT EXISTS(SELECT 1 FROM _fake_sg_retired_entities WHERE entity_type = 'Tag' AND entity_id = id) \
                             ORDER BY id LIMIT 1",
                            name = schema::quote(name_col)
                        ),
                        [&tag_name],
                        |row| Ok((row.get(0)?, row.get(1)?)),
                    )
                    .optional()?;
                let (tag_id, stored_name) = match existing {
                    Some((id, stored)) => (id, stored.unwrap_or_else(|| tag_name.clone())),
                    None => {
                        let created = create(
                            schema,
                            transaction,
                            &json!({
                                "type": "Tag",
                                "fields": [{"field_name": "name", "value": tag_name}],
                                "return_fields": ["id"]
                            }),
                            false,
                        )?;
                        let id = created
                            .get("id")
                            .and_then(Value::as_i64)
                            .ok_or_else(|| fault("Failed to create Tag for tag_list"))?;
                        (id, tag_name)
                    }
                };
                tag_refs.push(json!({"type": "Tag", "id": tag_id, "name": stored_name}));
            }
        }
        entry.insert("field_name".to_owned(), json!("tags"));
        entry.insert("value".to_owned(), Value::Array(tag_refs));
        rewritten_any = true;
    }
    Ok((params, rewritten_any))
}

/// Make the Tags a standalone create or update names in `tag_list`, so they
/// outlive a fault in the rest of the request as they do on the source.
///
/// The request itself translates `tag_list` again later and finds these Tags.
/// Translation faults are left for that later pass to report, and roll back
/// anything this pass made. Returns whether the request had a `tag_list` that
/// this pass translated without faulting.
fn keep_tag_list_tags(
    schema: &Schema,
    transaction: &Transaction<'_>,
    method: &str,
    params: &Value,
) -> Result<bool, ReadError> {
    if !matches!(method, "create" | "update") {
        return Ok(false);
    }
    transaction.execute_batch("SAVEPOINT fake_sg_tag_list")?;
    let prefs = SitePreferences::load(transaction);
    match translate_tag_list(schema, transaction, params, &prefs) {
        Ok((_, translated)) => {
            transaction.execute_batch("RELEASE fake_sg_tag_list")?;
            Ok(translated)
        }
        Err(ReadError::Fault(_)) => {
            transaction.execute_batch("ROLLBACK TO fake_sg_tag_list; RELEASE fake_sg_tag_list")?;
            Ok(false)
        }
        Err(error) => Err(error),
    }
}

/// Resolve the effective `project` ID of the record being created or updated,
/// checking the incoming `fields` first and falling back to the stored column.
fn effective_project_id(
    entity: &schema::Entity,
    transaction: &Transaction<'_>,
    owner: &str,
    owner_id: i64,
    fields: &[Value],
) -> Result<Option<i64>, ReadError> {
    if let Some(entry) = fields
        .iter()
        .rev()
        .find(|entry| entry.get("field_name").and_then(Value::as_str) == Some("project"))
    {
        return Ok(entry
            .get("value")
            .and_then(Value::as_object)
            .and_then(|obj| obj.get("id"))
            .and_then(Value::as_i64));
    }
    let Some((_, id_column)) = entity
        .fields
        .get("project")
        .and_then(|field| field.storage.entity_columns())
    else {
        return Ok(None);
    };
    let project_id: Option<i64> = transaction
        .query_row(
            &format!(
                "SELECT {} FROM {} WHERE id = ?1",
                schema::quote(id_column),
                schema::quote(owner)
            ),
            [owner_id],
            |row| row.get(0),
        )
        .optional()?
        .flatten();
    Ok(project_id)
}

/// Reject linking a record from another project when
/// `enable_projects_checks_on_entity_field_updates` is enabled.
fn validate_cross_project_link(
    schema: &Schema,
    transaction: &Transaction<'_>,
    owner: &str,
    owner_project_id: Option<i64>,
    field_name: &str,
    target_kind: &str,
    target_id: i64,
) -> Result<(), ReadError> {
    if field_name == "project" {
        return Ok(());
    }
    let Some(owner_project) = owner_project_id else {
        return Ok(());
    };
    let Some(target_entity) = schema.entities.get(target_kind) else {
        return Ok(());
    };
    let Some((_, id_column)) = target_entity
        .fields
        .get("project")
        .and_then(|field| field.storage.entity_columns())
    else {
        return Ok(());
    };
    let target_project: Option<i64> = transaction
        .query_row(
            &format!(
                "SELECT {} FROM {} WHERE id = ?1",
                schema::quote(id_column),
                schema::quote(target_kind)
            ),
            [target_id],
            |row| row.get(0),
        )
        .optional()?
        .flatten();
    if let Some(target_project) = target_project
        && target_project != owner_project
    {
        return Err(illegal_link(owner, field_name));
    }
    Ok(())
}

/// Read a `Booking` record's `(HumanUser id, Project id)` pair if both are set.
fn booking_user_project(
    entity: &schema::Entity,
    transaction: &Transaction<'_>,
    id: i64,
) -> Result<Option<(i64, i64)>, ReadError> {
    let Some((user_type_col, user_id_col)) = entity
        .fields
        .get("user")
        .and_then(|field| field.storage.entity_columns())
    else {
        return Ok(None);
    };
    let Some((proj_type_col, proj_id_col)) = entity
        .fields
        .get("project")
        .and_then(|field| field.storage.entity_columns())
    else {
        return Ok(None);
    };
    let pair: Option<(i64, i64)> = transaction
        .query_row(
            &format!(
                "SELECT {}, {}, {}, {} FROM \"Booking\" WHERE id = ?1",
                schema::quote(user_type_col),
                schema::quote(user_id_col),
                schema::quote(proj_type_col),
                schema::quote(proj_id_col),
            ),
            [id],
            |row| {
                let ut: Option<String> = row.get(0)?;
                let uid: Option<i64> = row.get(1)?;
                let pt: Option<String> = row.get(2)?;
                let pid: Option<i64> = row.get(3)?;
                Ok(match (ut.as_deref(), uid, pt.as_deref(), pid) {
                    (Some("HumanUser"), Some(uid), Some("Project"), Some(pid)) => Some((uid, pid)),
                    _ => None,
                })
            },
        )
        .optional()?
        .flatten();
    Ok(pair)
}

/// Synchronize `HumanUser.projects` when a `Booking` is created or its user/project
/// changes while `bookings_link_people_to_projects` is enabled.
fn sync_booking_user_project(
    schema: &Schema,
    transaction: &Transaction<'_>,
    old_pair: Option<(i64, i64)>,
    new_pair: Option<(i64, i64)>,
) -> Result<(), ReadError> {
    let Some(human_user) = schema.entities.get("HumanUser") else {
        return Ok(());
    };
    let Some(projects_field) = human_user.fields.get("projects") else {
        return Ok(());
    };
    if super::read::multi_route(schema, "HumanUser", "projects", projects_field).is_err() {
        return Ok(());
    }
    let default_prefs = SitePreferences::default();
    if let Some((user_id, project_id)) = new_pair {
        let entry = json!({
            "field_name": "projects",
            "value": [{"type": "Project", "id": project_id}],
            "multi_entity_update_mode": "add",
        });
        let _ = update_multi(
            schema,
            transaction,
            "HumanUser",
            user_id,
            projects_field,
            &entry,
            "update",
            &default_prefs,
            None,
            None,
        )?;
    }
    if let Some((old_user_id, old_project_id)) = old_pair
        && old_pair != new_pair
        && let Some(booking_entity) = schema.entities.get("Booking")
        && let Some((_, user_id_col)) = booking_entity
            .fields
            .get("user")
            .and_then(|field| field.storage.entity_columns())
        && let Some((_, proj_id_col)) = booking_entity
            .fields
            .get("project")
            .and_then(|field| field.storage.entity_columns())
    {
        let other_bookings: bool = transaction.query_row(
            &format!(
                "SELECT EXISTS(SELECT 1 FROM \"Booking\" b WHERE b.{} = ?1 AND b.{} = ?2 \
                 AND NOT EXISTS(SELECT 1 FROM _fake_sg_retired_entities r WHERE r.entity_type = 'Booking' AND r.entity_id = b.id))",
                schema::quote(user_id_col),
                schema::quote(proj_id_col),
            ),
            (old_user_id, old_project_id),
            |row| row.get(0),
        )?;
        if !other_bookings {
            let entry = json!({
                "field_name": "projects",
                "value": [{"type": "Project", "id": old_project_id}],
                "multi_entity_update_mode": "remove",
            });
            let _ = update_multi(
                schema,
                transaction,
                "HumanUser",
                old_user_id,
                projects_field,
                &entry,
                "update",
                &default_prefs,
                None,
                None,
            )?;
        }
    }
    Ok(())
}

/// Read Booking date columns and their current values for ordered update handling.
fn booking_date_values(
    entity: &schema::Entity,
    transaction: &Transaction<'_>,
    id: i64,
) -> Result<(Option<String>, Option<String>), ReadError> {
    let column = |name: &str| {
        entity
            .fields
            .get(name)
            .and_then(|field| field.storage.scalar_column())
            .map(schema::quote)
            .ok_or_else(|| fault(format!("Booking {name} storage is unavailable")))
    };
    Ok(transaction.query_row(
        &format!(
            "SELECT {}, {} FROM {} WHERE id = ?1",
            column("start_date")?,
            column("end_date")?,
            schema::quote("Booking")
        ),
        [id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?)
}

/// Apply Booking date changes in input order, adjusting the opposite bound when needed.
fn apply_booking_date_updates(
    entity: &schema::Entity,
    transaction: &Transaction<'_>,
    id: i64,
    fields: &[Value],
    mut dates: (Option<String>, Option<String>),
) -> Result<bool, ReadError> {
    for entry in fields {
        let name = entry.get("field_name").and_then(Value::as_str);
        if !matches!(name, Some("start_date" | "end_date")) {
            continue;
        }
        let date = entry
            .get("value")
            .and_then(Value::as_str)
            .ok_or_else(|| fault("Booking date update is invalid"))?
            .to_owned();
        if name == Some("start_date") {
            if dates.1.as_ref().is_some_and(|end| date > *end) {
                dates.1 = Some(date.clone());
            }
            dates.0 = Some(date);
        } else {
            if dates.0.as_ref().is_some_and(|start| date < *start) {
                dates.0 = Some(date.clone());
            }
            dates.1 = Some(date);
        }
    }
    let column = |name: &str| {
        entity
            .fields
            .get(name)
            .and_then(|field| field.storage.scalar_column())
            .map(schema::quote)
            .ok_or_else(|| fault(format!("Booking {name} storage is unavailable")))
    };
    let start = column("start_date")?;
    let end = column("end_date")?;
    Ok(transaction.execute(
        &format!(
            "UPDATE {} SET {start} = ?1, {end} = ?2 WHERE id = ?3 AND ({start} IS NOT ?1 OR {end} IS NOT ?2)",
            schema::quote("Booking")
        ),
        rusqlite::params![dates.0, dates.1, id],
    )? != 0)
}

/// Validate a new Booking's vacation/project combination and inclusive date range.
fn validate_booking_create(
    entity: &schema::Entity,
    transaction: &Transaction<'_>,
    id: i64,
) -> Result<(), ReadError> {
    let scalar_column = |name: &str| {
        entity
            .fields
            .get(name)
            .and_then(|field| field.storage.scalar_column())
            .map(schema::quote)
            .ok_or_else(|| fault(format!("Booking {name} storage is unavailable")))
    };
    let project_id_column = entity
        .fields
        .get("project")
        .and_then(|field| field.storage.entity_columns())
        .map(|(_, id_column)| schema::quote(id_column))
        .ok_or_else(|| fault("Booking project storage is unavailable"))?;
    let (project_id, vacation, start, end): (Option<i64>, bool, Option<String>, Option<String>) =
        transaction.query_row(
            &format!(
                "SELECT {}, {}, {}, {} FROM {} WHERE id = ?1",
                project_id_column,
                scalar_column("vacation")?,
                scalar_column("start_date")?,
                scalar_column("end_date")?,
                schema::quote("Booking")
            ),
            [id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )?;
    if vacation && project_id.is_some() {
        return Err(fault(
            "API create() Invalid booking: a vacation booking may not have a project",
        ));
    }
    if !vacation && project_id.is_none() {
        return Err(fault(
            "API create() Invalid booking: a non-vacation booking must have a project",
        ));
    }
    let message = match (start, end) {
        (None, _) => Some("start_date is required"),
        (_, None) => Some("end_date is required"),
        (Some(start), Some(end)) if start > end => Some("start_date must be before end_date"),
        _ => None,
    };
    if let Some(message) = message {
        return Err(fault(format!(
            "API create() CRUD ERROR #6: Create failed for [Booking]: Invalid properties for new Booking: {message}."
        )));
    }
    Ok(())
}

/// Stored values needed to validate a Contract's owner and date range.
#[derive(PartialEq, Eq)]
struct ContractValues {
    owner: Option<(String, i64)>,
    start: Option<String>,
    end: Option<String>,
}

/// Read the underlying Contract values, including links hidden by retirement.
fn contract_values(
    entity: &schema::Entity,
    transaction: &Transaction<'_>,
    id: i64,
) -> Result<ContractValues, ReadError> {
    let (type_column, id_column) = entity
        .fields
        .get("user")
        .and_then(|field| field.storage.entity_columns())
        .ok_or_else(|| fault("Contract user storage is unavailable"))?;
    let column = |field: &str| {
        entity
            .fields
            .get(field)
            .and_then(|field| field.storage.scalar_column())
            .map(schema::quote)
            .ok_or_else(|| fault(format!("Contract {field} storage is unavailable")))
    };
    let (kind, owner_id, start, end): (
        Option<String>,
        Option<i64>,
        Option<String>,
        Option<String>,
    ) = transaction.query_row(
        &format!(
            "SELECT {}, {}, {}, {} FROM {} WHERE id = ?1",
            schema::quote(type_column),
            schema::quote(id_column),
            column("start_date")?,
            column("end_date")?,
            schema::quote("Contract")
        ),
        [id],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
    )?;
    let owner = match (kind, owner_id) {
        (Some(kind), Some(id)) => Some((kind, id)),
        (None, None) => None,
        _ => return Err(fault("Contract user reference is incomplete")),
    };
    Ok(ContractValues { owner, start, end })
}

/// Check the source's inclusive date ranges and active-user overlap constraints.
fn contract_validation_error(
    entity: &schema::Entity,
    transaction: &Transaction<'_>,
    id: i64,
    values: &ContractValues,
) -> Result<Option<&'static str>, ReadError> {
    if values.owner.is_some() && values.start.is_none() && values.end.is_none() {
        return Ok(Some(
            "Either a Start Date or End Date is required in order to create a contract.",
        ));
    }
    if values
        .start
        .as_ref()
        .zip(values.end.as_ref())
        .is_some_and(|(start, end)| start > end)
    {
        return Ok(Some("Start date must be before End date."));
    }
    let Some((kind, owner_id)) = &values.owner else {
        return Ok(None);
    };
    let (type_column, id_column) = entity.fields["user"]
        .storage
        .entity_columns()
        .ok_or_else(|| fault("Contract user storage is unavailable"))?;
    let start_column = entity.fields["start_date"]
        .storage
        .scalar_column()
        .ok_or_else(|| fault("Contract start_date storage is unavailable"))?;
    let end_column = entity.fields["end_date"]
        .storage
        .scalar_column()
        .ok_or_else(|| fault("Contract end_date storage is unavailable"))?;
    let overlap: bool = transaction.query_row(
        &format!(
            "SELECT EXISTS(SELECT 1 FROM {} c
             WHERE c.id != ?1 AND c.{} = ?2 AND c.{} = ?3
             AND (?4 IS NULL OR c.{} IS NULL OR c.{} <= ?4)
             AND (?5 IS NULL OR c.{} IS NULL OR c.{} >= ?5)
             AND NOT EXISTS (SELECT 1 FROM _fake_sg_retired_entities r
                 WHERE r.entity_type = 'Contract' AND r.entity_id = c.id))",
            schema::quote("Contract"),
            schema::quote(type_column),
            schema::quote(id_column),
            schema::quote(start_column),
            schema::quote(start_column),
            schema::quote(end_column),
            schema::quote(end_column),
        ),
        rusqlite::params![id, kind, owner_id, values.end, values.start],
        |row| row.get(0),
    )?;
    Ok(overlap.then_some("User has another contract with overlapping dates."))
}

/// Validate a Contract write atomically and return the source-style fault.
fn validate_contract_write(
    entity: &schema::Entity,
    transaction: &Transaction<'_>,
    id: i64,
    fields: &[Value],
    before: &ContractValues,
    creating: bool,
) -> Result<(), ReadError> {
    let after = contract_values(entity, transaction, id)?;
    let Some(message) = contract_validation_error(entity, transaction, id, &after)? else {
        return Ok(());
    };
    if creating {
        return Err(fault(format!(
            "API create() CRUD ERROR #6: Create failed for [Contract]: Validation failed: {message}"
        )));
    }
    let field = fields
        .iter()
        .rev()
        .filter_map(|entry| entry.get("field_name").and_then(Value::as_str))
        .find(|name| match *name {
            "user" => before.owner != after.owner,
            "start_date" => before.start != after.start,
            "end_date" => before.end != after.end,
            _ => false,
        })
        .or_else(|| {
            fields
                .last()
                .and_then(|entry| entry.get("field_name"))
                .and_then(Value::as_str)
        })
        .ok_or_else(|| fault("Contract validation failed without an updated field"))?;
    Err(fault(format!(
        "API update() CRUD ERROR #5: Update failed for [Contract.{field}]: {message}"
    )))
}

/// Match the source's Contract revival checks before restoring dependent records.
fn validate_contract_revival(
    entity: &schema::Entity,
    transaction: &Transaction<'_>,
    id: i64,
) -> Result<(), ReadError> {
    let values = contract_values(entity, transaction, id)?;
    let message = if let Some((kind, owner_id)) = &values.owner {
        let retired: bool = transaction.query_row(
            "SELECT EXISTS(SELECT 1 FROM _fake_sg_retired_entities WHERE entity_type = ?1 AND entity_id = ?2)",
            (kind, owner_id),
            |row| row.get(0),
        )?;
        if !retired {
            if let Some(message) = contract_validation_error(entity, transaction, id, &values)? {
                message
            } else {
                return Ok(());
            }
        } else {
            "Revive the user from the trash prior to reviving the contract."
        }
    } else {
        "undefined method 'retired?' for nil"
    };
    Err(fault(format!(
        "API revive() CRUD ERROR #10: Revive failed for [Contract with id={id}]: {message}"
    )))
}

/// Record the whole-second retirement time used to match project revival behavior.
fn record_retirement_time(
    transaction: &Transaction<'_>,
    kind: &str,
    id: i64,
) -> Result<(), ReadError> {
    transaction.execute(
        "INSERT INTO _fake_sg_retirement_times (entity_type, entity_id, retired_at)
         VALUES (?1, ?2, CAST(strftime('%s', 'now') AS INTEGER))
         ON CONFLICT(entity_type, entity_id) DO UPDATE SET retired_at = excluded.retired_at",
        (kind, id),
    )?;
    Ok(())
}

/// Mark a record retired and record when, without retirement side effects.
///
/// Used for records the web pages retire directly, such as `PermissionRuleSet`.
pub(super) fn mark_retired(
    transaction: &Transaction<'_>,
    kind: &str,
    id: i64,
) -> Result<(), ReadError> {
    transaction.execute_batch(
        "CREATE TABLE IF NOT EXISTS _fake_sg_retired_entities (
            entity_type TEXT NOT NULL, entity_id INTEGER NOT NULL,
            PRIMARY KEY (entity_type, entity_id)
        );
        CREATE TABLE IF NOT EXISTS _fake_sg_retirement_times (
            entity_type TEXT NOT NULL, entity_id INTEGER NOT NULL, retired_at INTEGER NOT NULL,
            PRIMARY KEY (entity_type, entity_id)
        )",
    )?;
    transaction.execute(
        "INSERT OR IGNORE INTO _fake_sg_retired_entities (entity_type, entity_id) VALUES (?1, ?2)",
        (kind, id),
    )?;
    record_retirement_time(transaction, kind, id)
}

/// Retire observed project-owned entities and restore them when the project is revived.
fn retire_project_entities(
    schema: &Schema,
    transaction: &Transaction<'_>,
    project_id: i64,
    deleting: bool,
    project_retired_at: Option<i64>,
) -> Result<(), ReadError> {
    for kind in [
        "Asset",
        "Note",
        "Shot",
        "Version",
        "Sequence",
        "PublishedFile",
        "Playlist",
        "Task",
        "TimeLog",
        "Episode",
        "Composition",
        "Cut",
        "CutItem",
        "Level",
        "MocapPass",
        "MocapSetup",
        "MocapTake",
        "MocapTakeRange",
        "Performer",
        "Routine",
        "WorkDayRule",
        "Booking",
        "Attachment",
        "FilesystemLocation",
        "PipelineConfiguration",
        "Page",
    ] {
        let Some(entity) = schema.entities.get(kind) else {
            continue;
        };
        let Some((type_column, id_column)) = entity
            .fields
            .get("project")
            .and_then(|field| field.storage.entity_columns())
        else {
            continue;
        };
        let mut statement = transaction.prepare(&format!(
            "SELECT id FROM {} WHERE {} = 'Project' AND {} = ?1 ORDER BY id",
            schema::quote(kind),
            schema::quote(type_column),
            schema::quote(id_column),
        ))?;
        let ids = statement
            .query_map([project_id], |row| row.get::<_, i64>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        drop(statement);
        for id in ids {
            let in_retirement_window = if let Some(time) = project_retired_at {
                transaction.query_row(
                    "SELECT EXISTS(SELECT 1 FROM _fake_sg_retirement_times WHERE entity_type = ?1 AND entity_id = ?2 AND retired_at = ?3)",
                    (kind, id, time),
                    |row| row.get::<_, bool>(0),
                )?
            } else {
                false
            };
            let restored = if deleting {
                if !mark_automatic_retirement(schema, transaction, kind, id, "Project", project_id)?
                {
                    continue;
                }
                None
            } else if in_retirement_window {
                transaction.execute(
                    "DELETE FROM _fake_sg_automatic_retirements WHERE entity_type = ?1 AND entity_id = ?2",
                    (kind, id),
                )?;
                let restored = transaction.execute(
                    "DELETE FROM _fake_sg_retired_entities WHERE entity_type = ?1 AND entity_id = ?2",
                    (kind, id),
                )? != 0;
                if restored {
                    transaction.execute(
                        "DELETE FROM _fake_sg_retirement_times WHERE entity_type = ?1 AND entity_id = ?2",
                        (kind, id),
                    )?;
                    Some(RestoredAutomaticRetirement {
                        previous_retirement_utc: project_retired_at
                            .map(super::event_log::format_retirement_utc),
                    })
                } else {
                    None
                }
            } else {
                restore_automatic_retirement(transaction, kind, id, Some(("Project", project_id)))?
            };
            if !deleting && restored.is_none() {
                continue;
            }
            touch_updated_at(entity, transaction, kind, id)?;
            cascade_dependents(schema, transaction, kind, id, deleting)?;
            log_automatic_retirement_event(
                schema,
                transaction,
                kind,
                id,
                deleting,
                restored.as_ref(),
                !deleting,
                Some(("Project", project_id)),
            )?;
        }
    }
    Ok(())
}

/// Retire or restore a user's Contracts and their dependent Notes.
fn retire_user_contracts(
    schema: &Schema,
    transaction: &Transaction<'_>,
    user_id: i64,
    deleting: bool,
) -> Result<(), ReadError> {
    let Some(contract) = schema.entities.get("Contract") else {
        return Ok(());
    };
    let Some((type_column, id_column)) = contract
        .fields
        .get("user")
        .and_then(|field| field.storage.entity_columns())
    else {
        return Ok(());
    };
    let mut statement = transaction.prepare(&format!(
        "SELECT id FROM {} WHERE {} = 'HumanUser' AND {} = ?1 ORDER BY id",
        schema::quote("Contract"),
        schema::quote(type_column),
        schema::quote(id_column),
    ))?;
    let ids = statement
        .query_map([user_id], |row| row.get::<_, i64>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    drop(statement);
    for id in ids {
        let restored = if deleting {
            let changed = mark_automatic_retirement(
                schema,
                transaction,
                "Contract",
                id,
                "HumanUser",
                user_id,
            )?;
            if !changed {
                continue;
            }
            None
        } else {
            restore_automatic_retirement(transaction, "Contract", id, Some(("HumanUser", user_id)))?
        };
        if !deleting && restored.is_none() {
            continue;
        }
        if !deleting {
            validate_contract_revival(contract, transaction, id)?;
        }
        touch_updated_at(contract, transaction, "Contract", id)?;
        retire_dependents(schema, transaction, "Contract", id, deleting)?;
        log_automatic_retirement_event(
            schema,
            transaction,
            "Contract",
            id,
            deleting,
            restored.as_ref(),
            false,
            Some(("HumanUser", user_id)),
        )?;
    }
    Ok(())
}

/// Identify source-observed entity types that retire Notes with no remaining links.
fn has_note_retirement_cascade(kind: &str) -> bool {
    matches!(
        kind,
        "Asset"
            | "Shot"
            | "Version"
            | "Department"
            | "Group"
            | "HumanUser"
            | "Tag"
            | "TimeLog"
            | "Attachment"
            | "FilesystemLocation"
            | "PipelineConfiguration"
            | "TaskTemplate"
            | "Booking"
            | "Contract"
            | "Sequence"
            | "Episode"
            | "Playlist"
            | "PublishedFile"
            | "Composition"
            | "Level"
            | "Cut"
            | "CutItem"
            | "MocapPass"
            | "MocapSetup"
            | "MocapTake"
            | "MocapTakeRange"
            | "Routine"
            | "Performer"
    )
}

/// Retire or restore a record's dependents in the order observed on Shotgun.
fn cascade_dependents(
    schema: &Schema,
    transaction: &Transaction<'_>,
    kind: &str,
    id: i64,
    deleting: bool,
) -> Result<(), ReadError> {
    match kind {
        "Note" => {
            retire_note_replies(schema, transaction, id, deleting)?;
            retire_note_links(
                schema,
                transaction,
                "Note",
                id,
                Some(("Note", id)),
                deleting,
            )?;
        }
        "Task" => {
            retire_task_dependencies(schema, transaction, id, deleting)?;
            retire_entity_connections(schema, transaction, kind, id, deleting)?;
        }
        "TaskTemplate" => {
            if has_note_retirement_cascade(kind) {
                retire_dependents(schema, transaction, kind, id, deleting)?;
            }
            retire_task_template_tasks(schema, transaction, id, deleting)?;
            retire_entity_connections(schema, transaction, kind, id, deleting)?;
        }
        "HumanUser" => {
            retire_user_contracts(schema, transaction, id, deleting)?;
            if has_note_retirement_cascade(kind) {
                retire_dependents(schema, transaction, kind, id, deleting)?;
            }
        }
        _ if has_note_retirement_cascade(kind) => {
            retire_dependents(schema, transaction, kind, id, deleting)?;
        }
        _ => retire_entity_connections(schema, transaction, kind, id, deleting)?,
    }
    Ok(())
}

/// Retire or restore one automatic child and log it after its dependents.
#[allow(clippy::too_many_arguments)]
fn retire_dependent_record(
    schema: &Schema,
    transaction: &Transaction<'_>,
    kind: &str,
    id: i64,
    parent: &str,
    parent_id: i64,
    deleting: bool,
    revival_event: bool,
) -> Result<bool, ReadError> {
    let restored = if deleting {
        if !mark_automatic_retirement(schema, transaction, kind, id, parent, parent_id)? {
            return Ok(false);
        }
        None
    } else {
        let restored =
            restore_automatic_retirement(transaction, kind, id, Some((parent, parent_id)))?;
        if restored.is_none() {
            return Ok(false);
        }
        restored
    };
    if let Some(entity) = schema.entities.get(kind) {
        touch_updated_at(entity, transaction, kind, id)?;
    }
    cascade_dependents(schema, transaction, kind, id, deleting)?;
    log_automatic_retirement_event(
        schema,
        transaction,
        kind,
        id,
        deleting,
        restored.as_ref(),
        revival_event,
        Some((parent, parent_id)),
    )?;
    Ok(true)
}

/// Reconcile observed parent retirement effects without reviving manually retired rows.
fn retire_dependents(
    schema: &Schema,
    transaction: &Transaction<'_>,
    parent: &str,
    parent_id: i64,
    deleting: bool,
) -> Result<(), ReadError> {
    retire_note_links(schema, transaction, parent, parent_id, None, deleting)?;
    if matches!(
        parent,
        "Asset"
            | "Shot"
            | "Version"
            | "Department"
            | "Group"
            | "HumanUser"
            | "Tag"
            | "Booking"
            | "Contract"
            | "TimeLog"
            | "Attachment"
            | "FilesystemLocation"
            | "PipelineConfiguration"
            | "Sequence"
            | "Episode"
            | "Playlist"
            | "PublishedFile"
            | "Composition"
            | "Level"
            | "Cut"
            | "CutItem"
            | "MocapPass"
            | "MocapSetup"
            | "MocapTake"
            | "MocapTakeRange"
            | "Routine"
            | "Performer"
    ) {
        let version_excluded = matches!(
            parent,
            "Playlist"
                | "Composition"
                | "Cut"
                | "CutItem"
                | "Version"
                | "Department"
                | "Group"
                | "HumanUser"
                | "Tag"
                | "Booking"
                | "TimeLog"
                | "Attachment"
        );
        if !version_excluded
            && let Some(entity) = schema.entities.get("Version")
            && let Some((type_column, id_column)) = entity
                .fields
                .get("entity")
                .and_then(|field| field.storage.entity_columns())
        {
            let mut statement = transaction.prepare(&format!(
                "SELECT id FROM {} WHERE {} = ?1 AND {} = ?2 ORDER BY id",
                schema::quote("Version"),
                schema::quote(type_column),
                schema::quote(id_column),
            ))?;
            let ids = statement
                .query_map((parent, parent_id), |row| row.get::<_, i64>(0))?
                .collect::<Result<Vec<_>, _>>()?;
            drop(statement);
            for id in ids {
                retire_dependent_record(
                    schema,
                    transaction,
                    "Version",
                    id,
                    parent,
                    parent_id,
                    deleting,
                    false,
                )?;
            }
        }
        retire_entity_connections(schema, transaction, parent, parent_id, deleting)?;
        if let Some(entity) = schema.entities.get("Task")
            && let Some((type_column, id_column)) = entity
                .fields
                .get("entity")
                .and_then(|field| field.storage.entity_columns())
        {
            let mut statement = transaction.prepare(&format!(
                "SELECT id FROM {} WHERE {} = ?1 AND {} = ?2 ORDER BY id",
                schema::quote("Task"),
                schema::quote(type_column),
                schema::quote(id_column),
            ))?;
            let ids = statement
                .query_map((parent, parent_id), |row| row.get::<_, i64>(0))?
                .collect::<Result<Vec<_>, _>>()?;
            drop(statement);
            for id in ids {
                retire_dependent_record(
                    schema,
                    transaction,
                    "Task",
                    id,
                    parent,
                    parent_id,
                    deleting,
                    false,
                )?;
            }
        }
    }
    Ok(())
}

/// Retire or restore NoteLink rows owned by a Note or linked to an entity.
fn retire_note_links(
    schema: &Schema,
    transaction: &Transaction<'_>,
    parent: &str,
    parent_id: i64,
    owner_note: Option<(&str, i64)>,
    deleting: bool,
) -> Result<(), ReadError> {
    let Some(note) = schema.entities.get("Note") else {
        return Ok(());
    };
    let Some(field) = note.fields.get("note_links") else {
        return Ok(());
    };
    let FieldType::MultiEntity(metadata) = &field.data_type else {
        return Err(fault("Note.note_links is not a multi-entity field"));
    };
    if metadata.inferred_connection()?.is_none() {
        return Ok(());
    }
    let route = super::read::multi_route(schema, "Note", "note_links", field)?;
    let source = super::read::route_source(&route);
    let source_type = schema::quote(route.source_type);
    let source_id = schema::quote(route.source_id);
    let target_type = schema::quote(route.target_type);
    let target_id = schema::quote(route.target_id);
    let (query, parameters) = if let Some((owner_type, owner_id)) = owner_note {
        (
            format!(
                "SELECT c.id, c.{source_id} FROM {source} c WHERE c.{source_type} = ?1 AND c.{source_id} = ?2 ORDER BY c.id"
            ),
            (owner_type, owner_id),
        )
    } else {
        (
            format!(
                "SELECT c.id, c.{source_id} FROM {source} c WHERE c.{source_type} = 'Note' AND c.{target_type} = ?1 AND c.{target_id} = ?2 ORDER BY c.id"
            ),
            (parent, parent_id),
        )
    };
    let mut statement = transaction.prepare(&query)?;
    let rows = if owner_note.is_some() {
        statement
            .query_map(parameters, |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?))
            })?
            .collect::<Result<Vec<_>, _>>()?
    } else {
        statement
            .query_map((parameters.0, parameters.1), |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?))
            })?
            .collect::<Result<Vec<_>, _>>()?
    };
    drop(statement);

    for (link_id, note_id) in rows {
        let restored = if deleting {
            if !mark_automatic_retirement(
                schema,
                transaction,
                route.join,
                link_id,
                parent,
                parent_id,
            )? {
                continue;
            }
            None
        } else {
            let restored = restore_automatic_retirement(
                transaction,
                route.join,
                link_id,
                Some((parent, parent_id)),
            )?;
            if restored.is_none() {
                continue;
            }
            restored
        };
        if let Some(entity) = schema.entities.get(route.join) {
            touch_updated_at(entity, transaction, route.join, link_id)?;
        }
        let cause = Some((parent, parent_id));
        let update_note = owner_note.is_none();
        let after_change = || {
            if update_note {
                reconcile_linked_note(schema, transaction, note_id, parent, parent_id, deleting)?;
            }
            Ok(())
        };
        let retirement_utc = transaction
            .query_row(
                "SELECT retired_at FROM _fake_sg_retirement_times WHERE entity_type = ?1 AND entity_id = ?2",
                (route.join, link_id),
                |row| row.get::<_, i64>(0),
            )
            .optional()?
            .map(super::event_log::format_retirement_utc)
            .unwrap_or_else(super::event_log::now_retirement_utc);
        super::event_log::log_cascade_connection_change(
            schema,
            transaction,
            route.join,
            link_id,
            deleting,
            &retirement_utc,
            restored
                .as_ref()
                .and_then(|state| state.previous_retirement_utc.as_deref()),
            cause,
            after_change,
        )?;
    }
    Ok(())
}

/// Retire a Note when its last active NoteLink disappears, or restore it when a link returns.
fn reconcile_linked_note(
    schema: &Schema,
    transaction: &Transaction<'_>,
    note_id: i64,
    parent: &str,
    parent_id: i64,
    deleting: bool,
) -> Result<(), ReadError> {
    let Some(note) = schema.entities.get("Note") else {
        return Ok(());
    };
    let Some(field) = note.fields.get("note_links") else {
        return Ok(());
    };
    let FieldType::MultiEntity(metadata) = &field.data_type else {
        return Err(fault("Note.note_links is not a multi-entity field"));
    };
    let Some(_) = metadata.inferred_connection()? else {
        return Ok(());
    };
    let route = super::read::multi_route(schema, "Note", "note_links", field)?;
    let source = super::read::route_source(&route);
    let source_type = schema::quote(route.source_type);
    let source_id = schema::quote(route.source_id);
    let target_type = schema::quote(route.target_type);
    let target_id = schema::quote(route.target_id);
    let active_link: bool = transaction.query_row(
        &format!(
            "SELECT EXISTS(SELECT 1 FROM {source} c WHERE c.{source_type} = 'Note' AND c.{source_id} = ?1
             AND NOT EXISTS (SELECT 1 FROM _fake_sg_retired_entities r WHERE
               (c.{target_type} <> 'Task' AND r.entity_type = c.{target_type} AND r.entity_id = c.{target_id})
               OR (r.entity_type = ?2 AND r.entity_id = c.id)))"
        ),
        (note_id, route.join),
        |row| row.get(0),
    )?;
    let (changed, restored) = if deleting && !active_link {
        (
            mark_automatic_retirement(schema, transaction, "Note", note_id, parent, parent_id)?,
            None,
        )
    } else if !deleting && active_link {
        let restored = restore_automatic_retirement(transaction, "Note", note_id, None)?;
        (restored.is_some(), restored)
    } else {
        (false, None)
    };
    if !changed {
        return Ok(());
    }
    touch_updated_at(note, transaction, "Note", note_id)?;
    cascade_dependents(schema, transaction, "Note", note_id, deleting)?;
    log_automatic_retirement_event(
        schema,
        transaction,
        "Note",
        note_id,
        deleting,
        restored.as_ref(),
        !deleting,
        Some((parent, parent_id)),
    )
}

/// Retire or restore replies whose parent Note changed state.
fn retire_note_replies(
    schema: &Schema,
    transaction: &Transaction<'_>,
    note_id: i64,
    deleting: bool,
) -> Result<(), ReadError> {
    let Some(reply) = schema.entities.get("Reply") else {
        return Ok(());
    };
    let Some((type_column, id_column)) = reply
        .fields
        .get("entity")
        .and_then(|field| field.storage.entity_columns())
    else {
        return Ok(());
    };
    let mut statement = transaction.prepare(&format!(
        "SELECT id FROM {} WHERE {} = 'Note' AND {} = ?1 ORDER BY id",
        schema::quote("Reply"),
        schema::quote(type_column),
        schema::quote(id_column),
    ))?;
    let ids = statement
        .query_map([note_id], |row| row.get::<_, i64>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    drop(statement);
    for id in ids {
        let restored = if deleting {
            if !mark_automatic_retirement(schema, transaction, "Reply", id, "Note", note_id)? {
                continue;
            }
            None
        } else {
            restore_automatic_retirement(transaction, "Reply", id, Some(("Note", note_id)))?
        };
        if !deleting && restored.is_none() {
            continue;
        }
        touch_updated_at(reply, transaction, "Reply", id)?;
        log_automatic_retirement_event(
            schema,
            transaction,
            "Reply",
            id,
            deleting,
            restored.as_ref(),
            false,
            Some(("Note", note_id)),
        )?;
    }
    Ok(())
}

/// Record an automatic retirement only when the dependent was previously active.
fn mark_automatic_retirement(
    _schema: &Schema,
    transaction: &Transaction<'_>,
    kind: &str,
    id: i64,
    parent: &str,
    parent_id: i64,
) -> Result<bool, ReadError> {
    let inserted = transaction.execute(
        "INSERT OR IGNORE INTO _fake_sg_retired_entities VALUES (?1, ?2)",
        (kind, id),
    )?;
    if inserted != 0 {
        record_retirement_time(transaction, kind, id)?;
        transaction.execute(
            "UPDATE _fake_sg_retirement_times SET retired_at = (
                SELECT retired_at FROM _fake_sg_retirement_times WHERE entity_type = ?3 AND entity_id = ?4
             ) WHERE entity_type = ?1 AND entity_id = ?2
             AND EXISTS (SELECT 1 FROM _fake_sg_retirement_times WHERE entity_type = ?3 AND entity_id = ?4)",
            (kind, id, parent, parent_id),
        )?;
        transaction.execute(
            "INSERT INTO _fake_sg_automatic_retirements VALUES (?1, ?2, ?3, ?4)",
            (kind, id, parent, parent_id),
        )?;
    }
    Ok(inserted != 0)
}

/// Keep the retirement timestamp needed to log a later cascade revival.
struct RestoredAutomaticRetirement {
    previous_retirement_utc: Option<String>,
}

/// Restore a dependent only if it was automatically retired by the relevant cause.
///
/// Return the previous retirement time so the caller can log after its children.
fn restore_automatic_retirement(
    transaction: &Transaction<'_>,
    kind: &str,
    id: i64,
    cause: Option<(&str, i64)>,
) -> Result<Option<RestoredAutomaticRetirement>, ReadError> {
    let (parent, parent_id) = cause.map_or((None, None), |(kind, id)| (Some(kind), Some(id)));
    let prev_utc = transaction
        .query_row(
            "SELECT retired_at FROM _fake_sg_retirement_times WHERE entity_type = ?1 AND entity_id = ?2",
            (kind, id),
            |row| row.get::<_, i64>(0),
        )
        .optional()?
        .map(super::event_log::format_retirement_utc);
    let marker = transaction.execute(
        "DELETE FROM _fake_sg_automatic_retirements WHERE entity_type = ?1 AND entity_id = ?2
         AND (?3 IS NULL OR (cause_type = ?3 AND cause_id = ?4))",
        (kind, id, parent, parent_id),
    )?;
    if marker != 0 {
        transaction.execute(
            "DELETE FROM _fake_sg_retired_entities WHERE entity_type = ?1 AND entity_id = ?2",
            (kind, id),
        )?;
        transaction.execute(
            "DELETE FROM _fake_sg_retirement_times WHERE entity_type = ?1 AND entity_id = ?2",
            (kind, id),
        )?;
        return Ok(Some(RestoredAutomaticRetirement {
            previous_retirement_utc: prev_utc,
        }));
    }
    Ok(None)
}

/// Emit events for an automatic retirement after its dependents have changed.
#[allow(clippy::too_many_arguments)]
fn log_automatic_retirement_event(
    schema: &Schema,
    transaction: &Transaction<'_>,
    kind: &str,
    id: i64,
    deleting: bool,
    restored: Option<&RestoredAutomaticRetirement>,
    revival_event: bool,
    cause: Option<(&str, i64)>,
) -> Result<(), ReadError> {
    let is_connection =
        kind.ends_with("Connection") || matches!(kind, "NoteLink" | "TaskDependency");
    if is_connection {
        if schema
            .entities
            .get(kind)
            .is_some_and(|entity| entity.javascript_schema.is_some())
        {
            let retirement_utc = transaction
                .query_row(
                    "SELECT retired_at FROM _fake_sg_retirement_times WHERE entity_type = ?1 AND entity_id = ?2",
                    (kind, id),
                    |row| row.get::<_, i64>(0),
                )
                .optional()?
                .map(super::event_log::format_retirement_utc)
                .unwrap_or_else(super::event_log::now_retirement_utc);
            super::event_log::log_cascade_connection_change(
                schema,
                transaction,
                kind,
                id,
                deleting,
                &retirement_utc,
                restored.and_then(|state| state.previous_retirement_utc.as_deref()),
                cause,
                || Ok(()),
            )?;
        }
        return Ok(());
    }

    if deleting {
        let retirement_utc = transaction
            .query_row(
                "SELECT retired_at FROM _fake_sg_retirement_times WHERE entity_type = ?1 AND entity_id = ?2",
                (kind, id),
                |row| row.get::<_, i64>(0),
            )
            .optional()?
            .map(super::event_log::format_retirement_utc)
            .unwrap_or_else(super::event_log::now_retirement_utc);
        super::event_log::log_entity_retirement(schema, transaction, kind, id, &retirement_utc)?;
    } else if let Some(state) = restored {
        super::event_log::log_retirement_date_change(
            schema,
            transaction,
            kind,
            id,
            state.previous_retirement_utc.as_deref(),
            None,
        )?;
        if revival_event {
            super::event_log::log_revival_event(schema, transaction, kind, id)?;
        }
    }
    Ok(())
}

/// Derive Shotgun's PostgreSQL unique index name for a connection entity.
fn connection_unique_index_name(name: &str) -> String {
    if name == "TaskDependency" {
        return "sgcu_task_dependencies".to_owned();
    }
    let stem = name.strip_suffix("Connection").unwrap_or(name);
    let mut snake = String::with_capacity(stem.len() + 8);
    for ch in stem.chars() {
        if ch == '_' {
            if !snake.ends_with('_') {
                snake.push('_');
            }
        } else if ch.is_ascii_uppercase() {
            if !snake.is_empty() && !snake.ends_with('_') {
                snake.push('_');
            }
            snake.push(ch.to_ascii_lowercase());
        } else {
            snake.push(ch.to_ascii_lowercase());
        }
    }
    let snake = snake.trim_matches('_');
    format!("sgcu_{snake}_conn")
}

/// Reject reviving HumanUser or PublishedFileType records that conflict with active unique fields.
fn validate_revival_uniqueness(
    entity: &schema::Entity,
    transaction: &Transaction<'_>,
    kind: &str,
    id: i64,
) -> Result<(), ReadError> {
    let (field_name, case_insensitive) = match kind {
        "HumanUser" => ("login", true),
        "PublishedFileType" => ("code", false),
        _ => return Ok(()),
    };
    let Some(column) = entity
        .fields
        .get(field_name)
        .and_then(|field| field.storage.scalar_column())
        .map(schema::quote)
    else {
        return Ok(());
    };
    let value: Option<String> = transaction.query_row(
        &format!("SELECT {column} FROM {} WHERE id = ?1", schema::quote(kind)),
        [id],
        |row| row.get(0),
    )?;
    let Some(value) = value.filter(|text| !text.is_empty()) else {
        return Ok(());
    };
    let mut statement = transaction.prepare(&format!(
        "SELECT t.{column} FROM {} t WHERE t.id != ?1 AND t.{column} IS NOT NULL AND NOT EXISTS \
         (SELECT 1 FROM _fake_sg_retired_entities r WHERE r.entity_type = ?2 AND r.entity_id = t.id)",
        schema::quote(kind)
    ))?;
    let existing_values = statement.query_map((id, kind), |row| row.get::<_, String>(0))?;
    for existing in existing_values {
        let existing = existing?;
        let conflicts = if case_insensitive {
            existing.to_lowercase() == value.to_lowercase()
        } else {
            existing == value
        };
        if conflicts {
            return Err(fault(match kind {
                "HumanUser" => format!(
                    "API revive() CRUD ERROR #10: Revive failed for [HumanUser with id={id}]: Can't revive the Person because the column 'Login' (login) has a non-unique value '{value}'."
                ),
                "PublishedFileType" => format!(
                    "API revive() CRUD ERROR #10: Revive failed for [PublishedFileType with id={id}]: PG::InFailedSqlTransaction: ERROR:  current transaction is aborted, commands ignored until end of transaction block\n: SELECT \"display_columns\".* FROM \"display_columns\"  WHERE \"display_columns\".\"retirement_date\" IS NULL AND \"display_columns\".\"entity_type\" = 'PublishedFileType'"
                ),
                _ => unreachable!(),
            }));
        }
    }
    Ok(())
}

/// Retire or restore TaskDependency records linked to either side of a Task.
fn retire_task_dependencies(
    schema: &Schema,
    transaction: &Transaction<'_>,
    task_id: i64,
    deleting: bool,
) -> Result<(), ReadError> {
    let Some(dep) = schema.entities.get("TaskDependency") else {
        return Ok(());
    };
    let mut clauses = Vec::new();
    for field_name in ["task", "dependent_task"] {
        if let Some((type_column, id_column)) = dep
            .fields
            .get(field_name)
            .and_then(|field| field.storage.entity_columns())
        {
            clauses.push(format!(
                "({} = 'Task' AND {} = ?1)",
                schema::quote(type_column),
                schema::quote(id_column),
            ));
        }
    }
    if clauses.is_empty() {
        return Ok(());
    }
    let mut statement = transaction.prepare(&format!(
        "SELECT id FROM {} WHERE {} ORDER BY id",
        schema::quote("TaskDependency"),
        clauses.join(" OR "),
    ))?;
    let ids = statement
        .query_map([task_id], |row| row.get::<_, i64>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    drop(statement);
    for id in ids {
        let restored = if deleting {
            if !mark_automatic_retirement(
                schema,
                transaction,
                "TaskDependency",
                id,
                "Task",
                task_id,
            )? {
                continue;
            }
            None
        } else {
            restore_automatic_retirement(
                transaction,
                "TaskDependency",
                id,
                Some(("Task", task_id)),
            )?
        };
        if !deleting && restored.is_none() {
            continue;
        }
        touch_updated_at(dep, transaction, "TaskDependency", id)?;
        log_automatic_retirement_event(
            schema,
            transaction,
            "TaskDependency",
            id,
            deleting,
            restored.as_ref(),
            false,
            Some(("Task", task_id)),
        )?;
    }
    Ok(())
}

/// Retire or restore Tasks belonging to a TaskTemplate via its task_template field.
fn retire_task_template_tasks(
    schema: &Schema,
    transaction: &Transaction<'_>,
    template_id: i64,
    deleting: bool,
) -> Result<(), ReadError> {
    let Some(task) = schema.entities.get("Task") else {
        return Ok(());
    };
    let Some((type_column, id_column)) = task
        .fields
        .get("task_template")
        .and_then(|field| field.storage.entity_columns())
    else {
        return Ok(());
    };
    let mut statement = transaction.prepare(&format!(
        "SELECT id FROM {} WHERE {} = 'TaskTemplate' AND {} = ?1 ORDER BY id",
        schema::quote("Task"),
        schema::quote(type_column),
        schema::quote(id_column),
    ))?;
    let ids = statement
        .query_map([template_id], |row| row.get::<_, i64>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    drop(statement);
    for id in ids {
        let restored = if deleting {
            if !mark_automatic_retirement(
                schema,
                transaction,
                "Task",
                id,
                "TaskTemplate",
                template_id,
            )? {
                continue;
            }
            None
        } else {
            restore_automatic_retirement(
                transaction,
                "Task",
                id,
                Some(("TaskTemplate", template_id)),
            )?
        };
        if !deleting && restored.is_none() {
            continue;
        }
        touch_updated_at(task, transaction, "Task", id)?;
        retire_task_dependencies(schema, transaction, id, deleting)?;
        retire_entity_connections(schema, transaction, "Task", id, deleting)?;
        log_automatic_retirement_event(
            schema,
            transaction,
            "Task",
            id,
            deleting,
            restored.as_ref(),
            false,
            Some(("TaskTemplate", template_id)),
        )?;
    }
    Ok(())
}

/// Retire or restore Connection records referencing a retired or revived endpoint.
fn retire_entity_connections(
    schema: &Schema,
    transaction: &Transaction<'_>,
    parent: &str,
    parent_id: i64,
    deleting: bool,
) -> Result<(), ReadError> {
    if parent.ends_with("Connection")
        || matches!(parent, "TaskDependency" | "PublishedFileDependency")
    {
        return Ok(());
    }
    for (conn_name, conn_entity) in &schema.entities {
        if conn_entity.official_schema.is_none()
            || !conn_name.ends_with("Connection")
            || matches!(
                conn_name.as_str(),
                "CutVersionConnection" | "ApiUserProjectConnection"
            )
        {
            continue;
        }
        let mut clauses = Vec::new();
        for (field_name, field) in &conn_entity.fields {
            if matches!(field_name.as_str(), "created_by" | "updated_by") {
                continue;
            }
            let FieldType::Entity(metadata) = &field.data_type else {
                continue;
            };
            if let Some(allowed) = metadata.allowed_types()?
                && !allowed.contains(&parent)
            {
                continue;
            }
            if let Some((type_column, id_column)) = field.storage.entity_columns() {
                clauses.push(format!(
                    "({} = ?1 AND {} = ?2)",
                    schema::quote(type_column),
                    schema::quote(id_column),
                ));
            }
        }
        if clauses.is_empty() {
            continue;
        }
        let mut statement = transaction.prepare(&format!(
            "SELECT id FROM {} WHERE {} ORDER BY id",
            schema::quote(conn_name),
            clauses.join(" OR "),
        ))?;
        let ids = statement
            .query_map((parent, parent_id), |row| row.get::<_, i64>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        drop(statement);
        for id in ids {
            let restored = if deleting {
                if !mark_automatic_retirement(
                    schema,
                    transaction,
                    conn_name,
                    id,
                    parent,
                    parent_id,
                )? {
                    continue;
                }
                None
            } else {
                restore_automatic_retirement(transaction, conn_name, id, Some((parent, parent_id)))?
            };
            if !deleting && restored.is_none() {
                continue;
            }
            touch_updated_at(conn_entity, transaction, conn_name, id)?;
            log_automatic_retirement_event(
                schema,
                transaction,
                conn_name,
                id,
                deleting,
                restored.as_ref(),
                false,
                Some((parent, parent_id)),
            )?;
        }
    }
    Ok(())
}
