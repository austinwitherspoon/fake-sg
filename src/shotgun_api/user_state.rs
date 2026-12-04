//! Store per-caller flags behind Shotgun's `*_current_user` fields.
//!
//! Some fields answer for whoever is asking: whether a Note, Version, or
//! Playlist has been read or viewed, whether a Project or Playlist is a
//! favorite, and when a Project was last accessed. Their values are kept per
//! user in `_fake_sg_user_flags`, and every connection exposes the calling
//! user's flags through a temporary view so reads and filters can compute
//! these fields. A record's author starts with it read or viewed; everyone
//! else, including unknown callers, sees it unread and not a favorite.

use rusqlite::{Connection, Transaction};

use super::read::ReadError;

/// How a per-caller field stores and reports its value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Kind {
    /// A `read`/`unread` list value; writing `None` marks the record read.
    ReadState,
    /// A checkbox that is `False` until the caller sets it.
    Favorite,
    /// A timestamp the API cannot set, which reads as `None`.
    LastAccessed,
}

/// Identify the per-caller fields verified against the source server.
pub(super) fn kind(entity: &str, field: &str) -> Option<Kind> {
    match (entity, field) {
        ("Note", "read_by_current_user")
        | ("Version", "viewed_by_current_user")
        | ("Playlist", "media_center_viewed_by_current_user") => Some(Kind::ReadState),
        ("Project" | "Playlist", "current_user_favorite") => Some(Kind::Favorite),
        ("Project", "last_accessed_by_current_user") => Some(Kind::LastAccessed),
        _ => None,
    }
}

/// Return SQL computing a per-caller field for the record aliased `t`.
pub(super) fn expression(entity: &str, field: &str) -> Option<String> {
    let flagged = format!(
        "EXISTS (SELECT 1 FROM temp._fake_sg_user_flag_state f WHERE f.entity_type = '{entity}' \
         AND f.field = '{field}' AND f.entity_id = t.id)"
    );
    Some(match kind(entity, field)? {
        Kind::ReadState => format!("(CASE WHEN {flagged} THEN 'read' ELSE 'unread' END)"),
        Kind::Favorite => format!("(CASE WHEN {flagged} THEN 1 ELSE 0 END)"),
        Kind::LastAccessed => "NULL".to_owned(),
    })
}

/// Create the stored flag table used by writes.
pub(super) fn ensure_table(connection: &Connection) -> Result<(), ReadError> {
    connection.execute_batch(
        "CREATE TABLE IF NOT EXISTS _fake_sg_user_flags (
            entity_type TEXT NOT NULL, entity_id INTEGER NOT NULL, field TEXT NOT NULL,
            user_type TEXT NOT NULL, user_id INTEGER NOT NULL,
            PRIMARY KEY (entity_type, entity_id, field, user_type, user_id)
        )",
    )?;
    Ok(())
}

/// Expose the caller's flags through a temporary view, empty when none are stored.
///
/// The caller must already be recorded in `temp._fake_sg_actor`.
pub(super) fn initialize(connection: &Connection) -> Result<(), ReadError> {
    let stored: bool = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='_fake_sg_user_flags')",
        [],
        |row| row.get(0),
    )?;
    connection.execute_batch(if stored {
        "CREATE TEMP VIEW _fake_sg_user_flag_state AS \
         SELECT f.entity_type, f.entity_id, f.field FROM main._fake_sg_user_flags f \
         JOIN temp._fake_sg_actor a ON f.user_type = a.entity_type AND f.user_id = a.entity_id"
    } else {
        "CREATE TEMP VIEW _fake_sg_user_flag_state AS \
         SELECT NULL AS entity_type, NULL AS entity_id, NULL AS field WHERE 0"
    })?;
    Ok(())
}

/// Set or clear one flag for the calling user; unknown callers change nothing.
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
    if flagged {
        transaction.execute(
            "INSERT OR IGNORE INTO _fake_sg_user_flags VALUES (?1, ?2, ?3, ?4, ?5)",
            (entity, id, field, kind, user_id),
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

/// Mark a new record read or viewed for its author.
pub(super) fn mark_created(
    transaction: &Transaction<'_>,
    entity: &str,
    id: i64,
) -> Result<(), ReadError> {
    let field = match entity {
        "Note" => "read_by_current_user",
        "Version" => "viewed_by_current_user",
        "Playlist" => "media_center_viewed_by_current_user",
        _ => return Ok(()),
    };
    set(transaction, entity, id, field, true)
}
