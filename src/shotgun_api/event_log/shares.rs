//! Log the events that sharing a Playlist causes besides the share's own.
//!
//! Every write to a PlaylistShare logs a `CRS_PlaylistShare_Create` event, even
//! an update or a deletion, and a Playlist logs changes to its share count.

use rusqlite::{OptionalExtension, Transaction};
use serde_json::{Value, json};

use super::{current_actor, insert_event, is_enabled, log_attribute_change};
use crate::schema::{self, Schema};
use crate::shotgun_api::read::ReadError;

/// The parts of a PlaylistShare its events describe.
pub(in crate::shotgun_api) struct Share {
    /// The PlaylistShare's ID.
    pub id: i64,
    /// The shared Playlist's ID.
    pub playlist: i64,
    /// The type and ID of the person it is shared with.
    pub user: (String, i64),
    /// Whether that person may download the source files.
    pub allow_download: bool,
}

/// Read a stored PlaylistShare, or `None` when the site or share lacks its links.
pub(in crate::shotgun_api) fn stored_share(
    schema: &Schema,
    transaction: &Transaction<'_>,
    id: i64,
) -> Result<Option<Share>, ReadError> {
    let Some(entity) = schema.entities.get("PlaylistShare") else {
        return Ok(None);
    };
    let link = |name: &str| {
        entity
            .fields
            .get(name)
            .and_then(|field| field.storage.entity_columns())
            .map(|(kind, id)| (schema::quote(kind), schema::quote(id)))
    };
    let (Some((_, playlist)), Some((user_type, user))) = (link("playlist"), link("user")) else {
        return Ok(None);
    };
    let allow = entity
        .fields
        .get("allow_download_source_file")
        .and_then(|field| field.storage.scalar_column())
        .map_or_else(|| "0".to_owned(), schema::quote);
    Ok(transaction
        .query_row(
            &format!(
                "SELECT {playlist}, {user_type}, {user}, COALESCE({allow}, 0) FROM \"PlaylistShare\" \
                 WHERE id = ?1 AND {playlist} IS NOT NULL AND {user} IS NOT NULL"
            ),
            [id],
            |row| {
                Ok(Share {
                    id,
                    playlist: row.get(0)?,
                    user: (row.get(1)?, row.get(2)?),
                    allow_download: row.get(3)?,
                })
            },
        )
        .optional()?)
}

/// Log the `CRS_PlaylistShare_Create` event that precedes a share's other events.
///
/// It is linked to the caller and the Playlist's Project. The source always
/// reports required sign-in, no thumbnails in emails, and no expiry, whatever
/// the share holds.
pub(in crate::shotgun_api) fn log_share(
    schema: &Schema,
    transaction: &Transaction<'_>,
    share: &Share,
) -> Result<(), ReadError> {
    if !is_enabled(schema, transaction)? {
        return Ok(());
    }
    let project = super::entity_project_id(schema, transaction, "Playlist", share.playlist)?;
    let actor = current_actor(transaction)?;
    insert_event(
        schema,
        transaction,
        "CRS_PlaylistShare_Create",
        None,
        "PlaylistShare created for user",
        actor.as_ref().map(|(kind, id)| (kind.as_str(), *id)),
        project,
        &json!({
            "playlistshare_id": share.id,
            "user_type": share.user.0,
            "user_id": share.user.1,
            "playlist_id": share.playlist,
            "require_user_authentication": true,
            "allow_download_source_file": share.allow_download,
            "display_thumbnails_in_emails": false,
            "expiry_date": null,
        }),
    )?;
    Ok(())
}

/// Log one share event for each field an update writes, as the source does.
///
/// Call this before the write: each event shows the download permission as it
/// stands once its own field is written.
pub(in crate::shotgun_api) fn log_share_update(
    schema: &Schema,
    transaction: &Transaction<'_>,
    id: i64,
    fields: &[Value],
) -> Result<(), ReadError> {
    let Some(mut share) = stored_share(schema, transaction, id)? else {
        return Ok(());
    };
    for field in fields {
        if field.get("field_name").and_then(Value::as_str) == Some("allow_download_source_file") {
            share.allow_download = field.get("value") == Some(&Value::Bool(true));
        }
        log_share(schema, transaction, &share)?;
    }
    Ok(())
}

/// Log a change to how many people a Playlist is shared with.
pub(in crate::shotgun_api) fn log_share_count(
    schema: &Schema,
    transaction: &Transaction<'_>,
    playlist: i64,
    before: i64,
    after: i64,
) -> Result<(), ReadError> {
    log_attribute_change(
        schema,
        transaction,
        "Playlist",
        playlist,
        "external_share_count",
        Some("number"),
        json!(before),
        json!(after),
        false,
    )?;
    Ok(())
}
