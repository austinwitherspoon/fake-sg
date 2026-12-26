//! Work out the read states an update causes for its caller.
//!
//! New text on a Note makes it unread and then read again for its writer, and a
//! request can set a record's read state itself. Shotgun goes through both in
//! the request's order and logs them before everything else the update changes.

use rusqlite::{OptionalExtension, Transaction};
use serde_json::{Value, json};

use super::{log_note_reread, normalized_text};
use crate::schema::{self, Entity, Schema};
use crate::shotgun_api::{
    event_log::{self, Change},
    read::ReadError,
    user_state::{self, Kind},
};

/// Tell whether an update gives a record's text field a value it doesn't have yet.
///
/// Returns false when the request leaves the field alone. Values that aren't
/// text count as new, because the update refuses them later.
pub(super) fn changes_text(
    entity: &Entity,
    transaction: &Transaction<'_>,
    name: &str,
    id: i64,
    entry: &Value,
    field: &str,
) -> Result<bool, ReadError> {
    if entry.get("field_name").and_then(Value::as_str) != Some(field) {
        return Ok(false);
    }
    let Some(column) = entity
        .fields
        .get(field)
        .and_then(|field| field.storage.scalar_column())
    else {
        return Ok(false);
    };
    let text = match entry.get("value") {
        Some(Value::String(text)) => normalized_text(text),
        Some(Value::Null) => None,
        _ => return Ok(true),
    };
    let stored: Option<String> = transaction
        .query_row(
            &format!(
                "SELECT {} FROM {} WHERE id = ?1",
                schema::quote(column),
                schema::quote(name)
            ),
            [id],
            |row| row.get(0),
        )
        .optional()?
        .flatten();
    Ok(stored.as_deref() != text)
}

/// Store and log an update's read states, returning the field changes to log later.
///
/// Marking a record read is logged even when it already was, while marking an
/// unread one unread is not. Scripts have no read states to set.
pub(super) fn apply_read_states(
    schema: &Schema,
    transaction: &Transaction<'_>,
    entity: &Entity,
    name: &str,
    id: i64,
    fields: &[Value],
) -> Result<Vec<Change>, ReadError> {
    let Some(field) = user_state::read_state_field(name) else {
        return Ok(Vec::new());
    };
    let script = user_state::is_script(transaction)?;
    let mut changes = Vec::new();
    for entry in fields {
        if name == "Note" && changes_text(entity, transaction, name, id, entry, "content")? {
            log_note_reread(schema, transaction, id)?;
            user_state::set(transaction, name, id, field, true)?;
            continue;
        }
        let requested = entry.get("field_name").and_then(Value::as_str);
        if script
            || requested != Some(field)
            || user_state::kind(name, field) != Some(Kind::ReadState)
        {
            continue;
        }
        let was_read = user_state::is_set(transaction, name, id, field)?;
        let read = entry.get("value").and_then(Value::as_str) != Some("unread");
        let state = |read| if read { "read" } else { "unread" };
        if read || was_read {
            let project = event_log::entity_project_id(schema, transaction, name, id)?;
            event_log::log_reading(schema, transaction, name, id, field, state(read), project)?;
        }
        user_state::set(transaction, name, id, field, read)?;
        // A caller without a user record has no state that could change.
        let is_read = user_state::is_set(transaction, name, id, field)?;
        if is_read != was_read {
            changes.push(Change {
                cause: field,
                field,
                old: json!(state(was_read)),
                new: json!(state(is_read)),
                renamed: None,
            });
        }
    }
    Ok(changes)
}
