//! Fill in fields the server sets as a side effect of writing others.
//!
//! Covers a Version's client approval stamp, a PublishedFile's
//! `path_cache_storage`, a Project's `layout_project`, the names of Tickets and
//! Deliveries, and the rules for sharing a Playlist.

use rusqlite::{OptionalExtension, Transaction};
use serde_json::Value;

use super::{current_actor, fault, illegal_link, record_playlist_lock};
use crate::schema::{self, Entity, FieldType, Schema};
use crate::shotgun_api::{
    event_log::{self, Change, shares::Share},
    fault as faults,
    read::ReadError,
};

/// Return a field's quoted scalar column, or `None` when this site lacks it.
fn column(entity: &Entity, name: &str) -> Option<String> {
    entity
        .fields
        .get(name)
        .and_then(|field| field.storage.scalar_column())
        .map(schema::quote)
}

/// Return whether a request supplies `name`, and at which position.
fn position(fields: &[Value], name: &str) -> Option<usize> {
    fields
        .iter()
        .position(|entry| entry.get("field_name").and_then(Value::as_str) == Some(name))
}

/// Read whether a Version is client approved; sites without the field are not.
pub(super) fn client_approved(
    entity: &Entity,
    transaction: &Transaction<'_>,
    id: i64,
) -> Result<bool, ReadError> {
    let Some(approved) = column(entity, "client_approved") else {
        return Ok(false);
    };
    Ok(transaction.query_row(
        &format!("SELECT COALESCE({approved}, 0) FROM \"Version\" WHERE id = ?1"),
        [id],
        |row| row.get(0),
    )?)
}

/// Record who approved a Version and when, or clear both once it is unapproved.
///
/// Only a change from `before` counts. A create stamps over supplied values. An
/// update stamps as soon as it writes `client_approved` (see
/// [`fields_stamped_by`]), so values the request lists later replace the stamps.
/// Returns whether anything changed.
pub(super) fn stamp_client_approval(
    entity: &Entity,
    transaction: &Transaction<'_>,
    id: i64,
    before: bool,
) -> Result<bool, ReadError> {
    let approved = client_approved(entity, transaction, id)?;
    if approved == before {
        return Ok(false);
    }
    let mut changed = false;
    if let Some(at) = column(entity, "client_approved_at") {
        changed |= transaction.execute(
            &format!(
                "UPDATE \"Version\" SET {at} = CASE WHEN ?1 THEN strftime('%Y-%m-%dT%H:%M:%SZ', 'now') END WHERE id = ?2"
            ),
            (approved, id),
        )? != 0;
    }
    if let Some(field) = entity.fields.get("client_approved_by")
        && let FieldType::Entity(metadata) = &field.data_type
        && let Some((kind_column, id_column)) = field.storage.entity_columns()
    {
        let types = metadata.allowed_types()?;
        let actor = current_actor(transaction)?.filter(|(kind, _)| {
            approved
                && types
                    .as_ref()
                    .is_none_or(|types| types.contains(&kind.as_str()))
        });
        let (kind, actor_id) = actor.unzip();
        changed |= transaction.execute(
            &format!(
                "UPDATE \"Version\" SET {} = ?1, {} = ?2 WHERE id = ?3",
                schema::quote(kind_column),
                schema::quote(id_column)
            ),
            (kind, actor_id, id),
        )? != 0;
    }
    Ok(changed)
}

/// Return the two fields an update stamps when it writes this checkbox, in event order.
pub(super) fn fields_stamped_by(
    name: &str,
    field: &str,
) -> Option<(&'static str, [&'static str; 2])> {
    match (name, field) {
        ("Version", "client_approved") => Some((
            "client_approved",
            ["client_approved_at", "client_approved_by"],
        )),
        ("Playlist", "locked") => Some(("locked", ["locked_by", "locked_at"])),
        _ => None,
    }
}

/// Write a checkbox with `store`, stamp the fields beside it, and return every change.
///
/// The first change is the checkbox's own, and each has the values from right
/// before and after it, whether or not they differ.
pub(super) fn stamp_update(
    schema: &Schema,
    entity: &Entity,
    transaction: &Transaction<'_>,
    (name, id): (&str, i64),
    (cause, stamped): (&'static str, [&'static str; 2]),
    store: impl FnOnce() -> Result<bool, ReadError>,
) -> Result<(bool, Vec<Change>), ReadError> {
    let read = || -> Result<Vec<(&'static str, Value)>, ReadError> {
        [cause, stamped[0], stamped[1]]
            .into_iter()
            .filter(|field| entity.fields.contains_key(*field))
            .map(|field| {
                let value =
                    event_log::read_field_value(schema, transaction, entity, name, id, field)?;
                Ok((field, value))
            })
            .collect()
    };
    let approved = name == "Version" && client_approved(entity, transaction, id)?;
    let before = read()?;
    let mut changed = store()?;
    changed |= if name == "Version" {
        stamp_client_approval(entity, transaction, id, approved)?
    } else {
        record_playlist_lock(entity, transaction, id)?
    };
    let changes = before
        .into_iter()
        .zip(read()?)
        .map(|((field, old), (_, new))| Change {
            cause,
            field,
            old,
            new,
            renamed: None,
        })
        .collect();
    Ok((changed, changes))
}

/// Give a new Project the site's "Start From Scratch" Project as its `layout_project`.
///
/// Shotgun marks that one Project with `is_template_project`. Sites without
/// it, such as the bundled empty site, leave the field empty.
pub(super) fn link_layout_project(
    entity: &Entity,
    transaction: &Transaction<'_>,
    id: i64,
) -> Result<(), ReadError> {
    let columns = entity
        .fields
        .get("layout_project")
        .and_then(|field| field.storage.entity_columns());
    let (Some(marker), Some((kind_column, id_column))) =
        (column(entity, "is_template_project"), columns)
    else {
        return Ok(());
    };
    let active = if crate::shotgun_api::read::has_retired_table(transaction)? {
        "AND id NOT IN (SELECT entity_id FROM _fake_sg_retired_entities WHERE entity_type = 'Project')"
    } else {
        ""
    };
    let template: Option<i64> = transaction
        .query_row(
            &format!(
                "SELECT id FROM \"Project\" WHERE {marker} = 1 AND id <> ?1 {active} ORDER BY id LIMIT 1"
            ),
            [id],
            |row| row.get(0),
        )
        .optional()?;
    if let Some(template) = template {
        transaction.execute(
            &format!(
                "UPDATE \"Project\" SET {} = 'Project', {} = ?1 WHERE id = ?2",
                schema::quote(kind_column),
                schema::quote(id_column)
            ),
            [template, id],
        )?;
    }
    Ok(())
}

/// Point a PublishedFile's `path_cache_storage` at the LocalStorage of its path.
///
/// The field follows `path` alone: web links and empty paths clear it, and a
/// supplied storage is ignored for a local path and refused for any other.
pub(super) fn follow_local_path(
    entity: &Entity,
    transaction: &Transaction<'_>,
    id: i64,
    fields: &[Value],
) -> Result<(), ReadError> {
    let columns = entity
        .fields
        .get("path_cache_storage")
        .and_then(|field| field.storage.entity_columns());
    let (Some(path), Some((kind_column, id_column))) = (column(entity, "path"), columns) else {
        return Ok(());
    };
    let storage: Option<i64> = transaction.query_row(
        &format!(
            "SELECT json_extract({path}, '$.local_storage.id') FROM \"PublishedFile\" WHERE id = ?1"
        ),
        [id],
        |row| row.get(0),
    )?;
    let supplied = position(fields, "path_cache_storage").is_some_and(|index| {
        fields[index]
            .get("value")
            .is_some_and(|value| !value.is_null())
    });
    if supplied && storage.is_none() {
        return Err(illegal_link("PublishedFile", "path_cache_storage"));
    }
    transaction.execute(
        &format!(
            "UPDATE \"PublishedFile\" SET {} = CASE WHEN ?1 IS NOT NULL THEN 'LocalStorage' END, {} = ?1 WHERE id = ?2",
            schema::quote(kind_column),
            schema::quote(id_column)
        ),
        (storage, id),
    )?;
    Ok(())
}

/// Name a Ticket or Delivery by its ID and title.
pub(in crate::shotgun_api) fn numbered_name(id: i64, title: Option<&str>) -> String {
    format!("#{id}: {}", title.unwrap_or("(No Title)"))
}

/// Rebuild a Ticket's or Delivery's display name, `#<id>: <title>`.
pub(super) fn update_numbered_display_name(
    entity: &Entity,
    transaction: &Transaction<'_>,
    name: &str,
    id: i64,
) -> Result<(), ReadError> {
    let (Some(title), Some(display)) = (
        column(entity, "title"),
        column(entity, "cached_display_name"),
    ) else {
        return Ok(());
    };
    let table = schema::quote(name);
    let title: Option<String> = transaction.query_row(
        &format!("SELECT {title} FROM {table} WHERE id = ?1"),
        [id],
        |row| row.get(0),
    )?;
    transaction.execute(
        &format!("UPDATE {table} SET {display} = ?1 WHERE id = ?2"),
        (numbered_name(id, title.as_deref()), id),
    )?;
    Ok(())
}

/// A checked request to share a Playlist, and how it changes the share count.
pub(super) struct NewShare {
    pub playlist: i64,
    pub count_before: i64,
    pub count_after: i64,
    user: (String, i64),
}

impl NewShare {
    /// Describe the share created as `id` from the request's fields for its event.
    pub(super) fn describe(&self, id: i64, fields: &[Value]) -> Share {
        let allow = position(fields, "allow_download_source_file")
            .is_some_and(|index| fields[index].get("value") == Some(&Value::Bool(true)));
        Share {
            id,
            playlist: self.playlist,
            user: self.user.clone(),
            allow_download: allow,
        }
    }
}

/// Count the active PlaylistShares of a Playlist, as `external_share_count` does.
pub(super) fn share_count(
    schema: &Schema,
    transaction: &Transaction<'_>,
    playlist: i64,
) -> Result<i64, ReadError> {
    let Some((_, link)) = schema
        .entities
        .get("PlaylistShare")
        .and_then(|entity| entity.fields.get("playlist"))
        .and_then(|field| field.storage.entity_columns())
    else {
        return Ok(0);
    };
    Ok(transaction.query_row(
        &format!(
            "SELECT COUNT(*) FROM \"PlaylistShare\" s WHERE s.{} = ?1 AND NOT EXISTS \
             (SELECT 1 FROM _fake_sg_retired_entities r WHERE r.entity_type = 'PlaylistShare' AND r.entity_id = s.id)",
            schema::quote(link)
        ),
        [playlist],
        |row| row.get(0),
    )?)
}

/// Tell whether a record exists and isn't retired.
fn is_active(transaction: &Transaction<'_>, kind: &str, id: i64) -> Result<bool, ReadError> {
    let exists: bool = transaction.query_row(
        &format!(
            "SELECT EXISTS(SELECT 1 FROM {} WHERE id = ?1)",
            schema::quote(kind)
        ),
        [id],
        |row| row.get(0),
    )?;
    Ok(exists && !super::is_retired(transaction, kind, id)?)
}

/// Refuse to revive a PlaylistShare that the source can't share again.
///
/// Its Playlist and person must still be active, and the Playlist can't already
/// be shared with the person through another active PlaylistShare.
pub(super) fn check_share_revival(
    entity: &Entity,
    transaction: &Transaction<'_>,
    id: i64,
) -> Result<(), ReadError> {
    let failed = |reason: &str| {
        faults::crud_failure_with_uuid(
            "revive",
            10,
            format!("Revive failed for [PlaylistShare with id={id}]: {reason}"),
        )
    };
    let columns = |name: &str| {
        entity
            .fields
            .get(name)
            .and_then(|field| field.storage.entity_columns())
            .map(|(kind, id)| (schema::quote(kind), schema::quote(id)))
            .ok_or_else(|| fault(format!("PlaylistShare {name} storage is unavailable")))
    };
    let (playlist_type, playlist_id) = columns("playlist")?;
    let (user_type, user_id) = columns("user")?;
    let links = transaction.query_row(
        &format!(
            "SELECT {playlist_type}, {playlist_id}, {user_type}, {user_id} \
             FROM \"PlaylistShare\" WHERE id = ?1"
        ),
        [id],
        |row| {
            Ok([
                (
                    row.get::<_, Option<String>>(0)?,
                    row.get::<_, Option<i64>>(1)?,
                ),
                (row.get(2)?, row.get(3)?),
            ])
        },
    )?;
    for link in &links {
        let active = match link {
            (Some(kind), Some(id)) => is_active(transaction, kind, *id)?,
            _ => false,
        };
        if !active {
            return Err(failed("undefined method 'id' for nil"));
        }
    }
    let shared: bool = transaction.query_row(
        &format!(
            "SELECT EXISTS(SELECT 1 FROM \"PlaylistShare\" s JOIN \"PlaylistShare\" r ON r.id = ?1 \
             WHERE s.id <> r.id AND s.{playlist_id} = r.{playlist_id} \
             AND s.{user_type} = r.{user_type} AND s.{user_id} = r.{user_id} \
             AND NOT EXISTS (SELECT 1 FROM _fake_sg_retired_entities e \
             WHERE e.entity_type = 'PlaylistShare' AND e.entity_id = s.id))"
        ),
        [id],
        |row| row.get(0),
    )?;
    if shared {
        // The source's own message, from a query it runs after the failed one.
        return Err(failed(
            "PG::InFailedSqlTransaction: ERROR:  current transaction is aborted, commands ignored \
             until end of transaction block\n: SELECT \"display_columns\".* FROM \"display_columns\"  \
             WHERE \"display_columns\".\"retirement_date\" IS NULL AND \
             \"display_columns\".\"entity_type\" = 'PlaylistShare'",
        ));
    }
    Ok(())
}

/// Check a new PlaylistShare's links and retire the share it replaces.
///
/// A Playlist can be shared with a person once, so sharing it again retires
/// the earlier PlaylistShare without logging it. Links to anything but an
/// active person and Playlist, and to disabled people, fail as the source's
/// checks do: the person first, then the Playlist. Returns `None` for malformed links, which fault once the fields are written.
pub(super) fn prepare_playlist_share(
    schema: &Schema,
    entity: &Entity,
    transaction: &Transaction<'_>,
    fields: &[Value],
) -> Result<Option<NewShare>, ReadError> {
    let mut links = Vec::with_capacity(2);
    for name in ["playlist", "user"] {
        let Some(index) = position(fields, name) else {
            return Err(faults::crud_failure(
                "create",
                102,
                "Both playlist and user fields must be set when creating a PlaylistShare."
                    .to_owned(),
            ));
        };
        let value = fields[index].get("value");
        let link = value
            .and_then(|value| Some((value.get("type")?.as_str()?, value.get("id")?.as_i64()?)));
        match link {
            Some(link) => links.push(link),
            None if value.is_some_and(Value::is_null) => {
                return Err(faults::crud_failure(
                    "create",
                    10,
                    "Create failed for entity type [PlaylistShare]: undefined method '[]' for nil"
                        .to_owned(),
                ));
            }
            None => return Ok(None),
        }
    }
    let failed = |reason: &str| {
        faults::crud_failure_with_uuid(
            "create",
            2,
            format!("Create failed for [PlaylistShare]: {reason}"),
        )
    };
    let (user_kind, user_id) = links[1];
    if [links[0].0, user_kind]
        .iter()
        .any(|kind| !super::is_api_entity(schema, kind))
    {
        return Ok(None);
    }
    if !is_active(transaction, user_kind, user_id)? {
        return Err(failed("undefined method 'disabled?' for nil"));
    }
    if !matches!(user_kind, "HumanUser" | "ClientUser") {
        return Err(failed(&format!(
            "undefined method 'disabled?' for an instance of {user_kind}"
        )));
    }
    if let Some(person) = schema.entities.get(user_kind)
        && let Some(status) = column(person, "sg_status_list")
    {
        let status: Option<Option<String>> = transaction
            .query_row(
                &format!(
                    "SELECT {status} FROM {} WHERE id = ?1",
                    schema::quote(user_kind)
                ),
                [user_id],
                |row| row.get(0),
            )
            .optional()?;
        if status.flatten().as_deref() == Some("dis") {
            return Err(failed("invalid_permissions"));
        }
    }
    if links[0].0 != "Playlist" || !is_active(transaction, "Playlist", links[0].1)? {
        return Err(failed("undefined method 'project' for nil"));
    }
    let reference = |name: &str| {
        entity
            .fields
            .get(name)
            .and_then(|field| field.storage.entity_columns())
            .map(|(kind, id)| (schema::quote(kind), schema::quote(id)))
            .ok_or_else(|| fault(format!("PlaylistShare {name} storage is unavailable")))
    };
    let (_, playlist_id) = reference("playlist")?;
    let (user_type, user_column) = reference("user")?;
    let replaced = transaction
        .prepare(&format!(
            "SELECT s.id FROM \"PlaylistShare\" s WHERE s.{playlist_id} = ?1 AND s.{user_type} = ?2 \
             AND s.{user_column} = ?3 AND NOT EXISTS (SELECT 1 FROM _fake_sg_retired_entities r \
             WHERE r.entity_type = 'PlaylistShare' AND r.entity_id = s.id)"
        ))?
        .query_map((links[0].1, user_kind, user_id), |row| row.get::<_, i64>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let playlist = links[0].1;
    let count_before = share_count(schema, transaction, playlist)?;
    for share in replaced {
        super::retire::mark_retired(transaction, "PlaylistShare", share)?;
    }
    Ok(Some(NewShare {
        playlist,
        count_before,
        count_after: share_count(schema, transaction, playlist)? + 1,
        user: (user_kind.to_owned(), user_id),
    }))
}

/// Keep a PlaylistShare requiring sign-in, which the source never turns off.
pub(super) fn keep_sign_in(
    entity: &Entity,
    transaction: &Transaction<'_>,
    id: i64,
) -> Result<(), ReadError> {
    if let Some(required) = column(entity, "require_user_authentication") {
        transaction.execute(
            &format!("UPDATE \"PlaylistShare\" SET {required} = 1 WHERE id = ?1"),
            [id],
        )?;
    }
    Ok(())
}

/// Make the random 14-character key in a shared Playlist's link.
pub(super) fn access_key() -> Result<String, ReadError> {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut random = [0_u8; 14];
    getrandom::fill(&mut random).map_err(|error| ReadError::Internal(Box::new(error)))?;
    Ok(random
        .iter()
        .map(|byte| char::from(ALPHABET[usize::from(byte % 64)]))
        .collect())
}
