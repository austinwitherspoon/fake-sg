//! Store per-caller flags behind Shotgun's `*_current_user` fields.
//!
//! Some fields answer for whoever is asking: whether a Note, Version, or
//! Playlist has been read or viewed (and when), whether a Project, Playlist, or
//! Page is a favorite, and when a Project was last accessed. Their values are
//! kept per user in `_fake_sg_user_flags`, and every connection exposes the
//! calling user's flags through a temporary view so reads and filters can
//! compute these fields. A record's author starts with it read or viewed; everyone
//! else, including unknown callers, sees it unread and not a favorite. Scripts
//! have no read states: to them every record stays unread.
//!
//! `update_project_last_accessed()` (RPC
//! `update_project_last_accessed_by_current_user`) records per-user access
//! times in `_fake_sg_project_accesses`, which `last_accessed_by_current_user`
//! reads through a second temporary view.

use std::time::Duration;

use rusqlite::{Connection, Transaction, TransactionBehavior};
use serde_json::Value;

use crate::{
    database::Database,
    schema::{self, Schema},
};

use super::{
    fault::OpError,
    identity::Claim,
    read::{ReadError, ruby_value},
};

/// RPC name used in this method's fault messages.
const LAST_ACCESSED_METHOD: &str = "update_project_last_accessed_by_current_user";

/// How a per-caller field stores and reports its value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Kind {
    /// A `read`/`unread` list value; writing `None` marks the record read.
    ReadState,
    /// A checkbox that is `False` until the caller sets it.
    Favorite,
    /// A timestamp set by `update_project_last_accessed()`, `None` until then.
    LastAccessed,
}

/// Identify the per-caller fields verified against the source server.
pub(super) fn kind(entity: &str, field: &str) -> Option<Kind> {
    match (entity, field) {
        ("Note" | "Ticket" | "Delivery", "read_by_current_user")
        | ("Version", "viewed_by_current_user")
        | ("Playlist", "media_center_viewed_by_current_user") => Some(Kind::ReadState),
        ("Project" | "Playlist" | "Page", "current_user_favorite") => Some(Kind::Favorite),
        ("Project", "last_accessed_by_current_user") => Some(Kind::LastAccessed),
        _ => None,
    }
}

/// Return the flag whose time a read-only `*_at` field reports.
fn timed_flag(entity: &str, field: &str) -> Option<&'static str> {
    match (entity, field) {
        ("Version", "viewed_by_current_user_at") => Some("viewed_by_current_user"),
        ("Playlist", "media_center_viewed_by_current_user_at") => {
            Some("media_center_viewed_by_current_user")
        }
        _ => None,
    }
}

/// Return SQL computing a per-caller field for the record aliased `alias`.
pub(super) fn expression(entity: &str, field: &str, alias: &str) -> Option<String> {
    if let Some(flag) = timed_flag(entity, field) {
        return Some(format!(
            "(SELECT f.flagged_at FROM temp._fake_sg_user_flag_state f WHERE f.entity_type = '{entity}' \
             AND f.field = '{flag}' AND f.entity_id = {alias}.id)"
        ));
    }
    let flagged = format!(
        "EXISTS (SELECT 1 FROM temp._fake_sg_user_flag_state f WHERE f.entity_type = '{entity}' \
         AND f.field = '{field}' AND f.entity_id = {alias}.id)"
    );
    Some(match kind(entity, field)? {
        Kind::ReadState => format!("(CASE WHEN {flagged} THEN 'read' ELSE 'unread' END)"),
        Kind::Favorite => format!("(CASE WHEN {flagged} THEN 1 ELSE 0 END)"),
        Kind::LastAccessed => format!(
            "(SELECT s.accessed_at FROM temp._fake_sg_project_access_state s \
             WHERE s.project_id = {alias}.id)"
        ),
    })
}

/// Create the stored flag table used by writes.
pub(super) fn ensure_table(connection: &Connection) -> Result<(), ReadError> {
    connection.execute_batch(
        "CREATE TABLE IF NOT EXISTS _fake_sg_user_flags (
            entity_type TEXT NOT NULL, entity_id INTEGER NOT NULL, field TEXT NOT NULL,
            user_type TEXT NOT NULL, user_id INTEGER NOT NULL, flagged_at TEXT NOT NULL,
            PRIMARY KEY (entity_type, entity_id, field, user_type, user_id)
        )",
    )?;
    Ok(())
}

/// Tell whether a table exists in the main database.
fn has_table(connection: &Connection, name: &str) -> Result<bool, ReadError> {
    Ok(connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM main.sqlite_master WHERE type='table' AND name=?1)",
        [name],
        |row| row.get(0),
    )?)
}

/// Expose the caller's flags, project access times, and the site's retired
/// records through temporary views, empty when none are stored.
///
/// The caller must already be recorded in `temp._fake_sg_actor`.
pub(super) fn initialize(connection: &Connection) -> Result<(), ReadError> {
    connection.execute_batch(if has_table(connection, "_fake_sg_user_flags")? {
        "CREATE TEMP VIEW _fake_sg_user_flag_state AS \
         SELECT f.entity_type, f.entity_id, f.field, f.flagged_at FROM main._fake_sg_user_flags f \
         JOIN temp._fake_sg_actor a ON f.user_type = a.entity_type AND f.user_id = a.entity_id"
    } else {
        "CREATE TEMP VIEW _fake_sg_user_flag_state AS \
         SELECT NULL AS entity_type, NULL AS entity_id, NULL AS field, \
         NULL AS flagged_at WHERE 0"
    })?;
    connection.execute_batch(if has_table(connection, "_fake_sg_project_accesses")? {
        "CREATE TEMP VIEW _fake_sg_project_access_state AS \
         SELECT p.project_id, p.accessed_at FROM main._fake_sg_project_accesses p \
         JOIN temp._fake_sg_actor a ON p.user_type = a.entity_type AND p.user_id = a.entity_id"
    } else {
        "CREATE TEMP VIEW _fake_sg_project_access_state AS \
         SELECT NULL AS project_id, NULL AS accessed_at WHERE 0"
    })?;
    connection.execute_batch(if has_table(connection, "_fake_sg_retired_entities")? {
        "CREATE TEMP VIEW _fake_sg_retirement_state AS \
         SELECT entity_type, entity_id FROM main._fake_sg_retired_entities"
    } else {
        "CREATE TEMP VIEW _fake_sg_retirement_state AS \
         SELECT NULL AS entity_type, NULL AS entity_id WHERE 0"
    })?;
    Ok(())
}

/// Tell whether the caller is a script, which can't read or view records.
pub(super) fn is_script(connection: &Connection) -> Result<bool, ReadError> {
    Ok(connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM temp._fake_sg_actor WHERE entity_type = 'ApiUser')",
        [],
        |row| row.get(0),
    )?)
}

/// Make a Note unread for everyone, returning whether anyone had read it.
pub(super) fn forget_readers(transaction: &Transaction<'_>, note: i64) -> Result<bool, ReadError> {
    Ok(transaction.execute(
        "DELETE FROM _fake_sg_user_flags WHERE entity_type = 'Note' AND entity_id = ?1 \
         AND field = 'read_by_current_user'",
        [note],
    )? > 0)
}

/// Set or clear one flag for the calling user; unknown callers change nothing.
///
/// Scripts' read states are ignored, as the source ignores them.
/// Setting a flag again moves its time, as marking a viewed record viewed does.
pub(super) fn set(
    transaction: &Transaction<'_>,
    entity: &str,
    id: i64,
    field: &str,
    flagged: bool,
) -> Result<(), ReadError> {
    let Some((kind, user_id)) = transaction
        .query_row(
            "SELECT entity_type, entity_id FROM temp._fake_sg_actor",
            [],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)),
        )
        .map(Some)
        .or_else(|error| match error {
            rusqlite::Error::QueryReturnedNoRows => Ok(None),
            error => Err(error),
        })?
    else {
        return Ok(());
    };
    if kind == "ApiUser" && self::kind(entity, field) == Some(Kind::ReadState) {
        return Ok(());
    }
    if flagged {
        transaction.execute(
            "INSERT OR REPLACE INTO _fake_sg_user_flags VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            (
                entity,
                id,
                field,
                kind,
                user_id,
                super::event_log::now_iso_utc(),
            ),
        )?;
    } else {
        transaction.execute(
            "DELETE FROM _fake_sg_user_flags WHERE entity_type = ?1 AND entity_id = ?2 \
             AND field = ?3 AND user_type = ?4 AND user_id = ?5",
            (entity, id, field, kind, user_id),
        )?;
    }
    Ok(())
}

/// Tell whether a flag is set for the calling user; unknown callers have none.
pub(super) fn is_set(
    connection: &Connection,
    entity: &str,
    id: i64,
    field: &str,
) -> Result<bool, ReadError> {
    Ok(connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM _fake_sg_user_flags f JOIN temp._fake_sg_actor a \
         ON f.user_type = a.entity_type AND f.user_id = a.entity_id \
         WHERE f.entity_type = ?1 AND f.entity_id = ?2 AND f.field = ?3)",
        (entity, id, field),
        |row| row.get(0),
    )?)
}

/// Return the field saying whether the caller has read or viewed a type's records.
pub(super) fn read_state_field(entity: &str) -> Option<&'static str> {
    match entity {
        "Note" | "Ticket" | "Delivery" => Some("read_by_current_user"),
        "Version" => Some("viewed_by_current_user"),
        "Playlist" => Some("media_center_viewed_by_current_user"),
        _ => None,
    }
}

/// Mark a new record read or viewed for its author, returning the field that says so.
///
/// Returns `None` for types without such a field and for records made by scripts.
pub(super) fn mark_created(
    transaction: &Transaction<'_>,
    entity: &str,
    id: i64,
) -> Result<Option<&'static str>, ReadError> {
    let Some(field) = read_state_field(entity) else {
        return Ok(None);
    };
    if is_script(transaction)? {
        return Ok(None);
    }
    set(transaction, entity, id, field, true)?;
    Ok(Some(field))
}

/// Update the last-accessed Project and return a structured fault on failure.
///
/// Observed on a real site: `project_id` must be an integer and `user_id`, when
/// given, an integer HumanUser ID (an unknown user is accepted and ignored).
/// Without `user_id` the time is stored for the calling user, including a
/// `sudo_as_login` target or a script. Retired and archived projects are
/// accepted, but an ID with no Project row is a CRUD error. The Project's
/// `updated_at` and the event log are left alone.
pub(super) fn update_project_last_accessed(
    schema: &Schema,
    database: &Database,
    params: Option<&Value>,
    claim: Option<&Claim>,
) -> Result<Value, OpError> {
    let empty = Value::Object(Default::default());
    let params = params.unwrap_or(&empty);
    let Some(object) = params.as_object() else {
        return Err(OpError::rpc_fault(
            format!(
                "API {LAST_ACCESSED_METHOD}() invalid/missing hash method argument:\n{}",
                ruby_value(params)
            ),
            Some(103),
        ));
    };
    let Some(project_id) = object.get("project_id").and_then(Value::as_i64) else {
        return Err(OpError::rpc_fault(
            format!(
                "API {LAST_ACCESSED_METHOD}() invalid/missing integer entity 'project_id':\n{}",
                ruby_value(params)
            ),
            Some(103),
        ));
    };
    let user_id = match object.get("user_id") {
        None => None,
        Some(value) => match value.as_i64() {
            Some(id) => Some(id),
            None => {
                return Err(OpError::rpc_fault(
                    format!(
                        "API {LAST_ACCESSED_METHOD}() invalid integer entity 'user_id':\n{}",
                        ruby_value(params)
                    ),
                    Some(103),
                ));
            }
        },
    };
    if let Some(key) = object
        .keys()
        .find(|key| !matches!(key.as_str(), "project_id" | "user_id"))
    {
        return Err(OpError::rpc_fault(
            format!(
                "API {LAST_ACCESSED_METHOD}() unrecognized '{key}' key:\n{}",
                ruby_value(params)
            ),
            Some(103),
        ));
    }
    let mut database = database.open_read_write()?;
    database.busy_timeout(Duration::from_secs(5))?;
    let transaction = database.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let exists: bool = transaction.query_row(
        &format!(
            "SELECT EXISTS(SELECT 1 FROM {} WHERE id = ?1)",
            schema::quote("Project")
        ),
        [project_id],
        |row| row.get(0),
    )?;
    if !exists {
        return Err(OpError::rpc_fault(
            format!("API {LAST_ACCESSED_METHOD}() CRUD ERROR #: "),
            Some(104),
        ));
    }
    super::write::initialize_actor(schema, &transaction, claim)?;
    let user = match user_id {
        Some(id) => Some(("HumanUser".to_owned(), id)),
        None => transaction
            .query_row(
                "SELECT entity_type, entity_id FROM temp._fake_sg_actor",
                [],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)),
            )
            .map(Some)
            .or_else(|error| match error {
                rusqlite::Error::QueryReturnedNoRows => Ok(None),
                error => Err(error),
            })?,
    };
    if let Some((user_type, user_id)) = user {
        transaction.execute_batch(
            "CREATE TABLE IF NOT EXISTS _fake_sg_project_accesses (
                project_id INTEGER NOT NULL, user_type TEXT NOT NULL, user_id INTEGER NOT NULL,
                accessed_at TEXT NOT NULL,
                PRIMARY KEY (project_id, user_type, user_id)
            )",
        )?;
        transaction.execute(
            "INSERT OR REPLACE INTO _fake_sg_project_accesses VALUES (?1, ?2, ?3, ?4)",
            (
                project_id,
                user_type,
                user_id,
                super::event_log::now_iso_utc(),
            ),
        )?;
    }
    transaction.commit()?;
    Ok(Value::Bool(true))
}
