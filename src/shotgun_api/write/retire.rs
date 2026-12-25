//! Retire and revive records, and apply Shotgun's observed retirement cascades and revival checks.

use rusqlite::{OptionalExtension, Transaction};
use serde_json::{Value, json};

use super::booking::validate_contract_revival;
use super::{
    fault, is_retired, missing_record_fault, recalculate_rule_tasks, request_entity, request_id,
    touch_updated_at, validate_unique_name,
};
use crate::shotgun_api::read::ReadError;
use crate::{
    preferences::SitePreferences,
    schema::{self, FieldType, Schema},
};

/// Retire or revive an existing record without destroying its stored values.
pub(super) fn retire(
    schema: &Schema,
    transaction: &Transaction<'_>,
    method: &str,
    params: &Value,
) -> Result<Value, ReadError> {
    let prefs = SitePreferences::load(transaction)?;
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
        return Err(missing_record_fault(method, name, id));
    }
    if let Some(permissions) =
        crate::shotgun_api::permissions::ReadPermissions::load(schema, transaction)?
    {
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
            return Err(crate::shotgun_api::fault::crud_failure(
                method,
                4,
                format!(
                    "Entity of type EventLogEntry can not be {verb} by this user. Rule: Admin -- PermissionRule 271: DENY retire_entity FOR entity_type => EventLogEntry"
                ),
            ));
        }
        if method == "revive" {
            return Ok(json!(false));
        }
        let detail = format!(
            "Delete failed for [{name} with id={id}]: Entity type {name} doesn't respond to retirement"
        );
        return Err(if matches!(name, "PageSetting" | "PageHit") {
            crate::shotgun_api::fault::crud_failure("delete", 10, detail)
        } else {
            fault(format!("API delete() CRUD ERROR #10: {detail}"))
        });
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
        let share = if name == "PlaylistShare" {
            crate::shotgun_api::event_log::shares::stored_share(schema, transaction, id)?
        } else {
            None
        };
        if let Some(share) = &share {
            crate::shotgun_api::event_log::shares::log_share(schema, transaction, share)?;
        }
        // The record is already marked, so the count before is one off the count now.
        let log_share_count = || match &share {
            Some(share) => {
                let after = super::stamps::share_count(schema, transaction, share.playlist)?;
                let before = if method == "delete" {
                    after + 1
                } else {
                    after - 1
                };
                crate::shotgun_api::event_log::shares::log_share_count(
                    schema,
                    transaction,
                    share.playlist,
                    before,
                    after,
                )
            }
            None => Ok(()),
        };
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
        let previous_utc = retired_at.map(crate::shotgun_api::event_log::format_retirement_utc);
        let retirement_utc = if method == "delete" {
            Some(
                transaction
                    .query_row(
                        "SELECT retired_at FROM _fake_sg_retirement_times WHERE entity_type = ?1 AND entity_id = ?2",
                        (name, id),
                        |row| row.get::<_, i64>(0),
                    )
                    .optional()?
                    .map(crate::shotgun_api::event_log::format_retirement_utc)
                    .unwrap_or_else(crate::shotgun_api::event_log::now_retirement_utc),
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
            crate::shotgun_api::event_log::log_retirement_date_change(
                schema,
                transaction,
                name,
                id,
                previous_utc.as_deref().filter(|_| method == "revive"),
                retirement_utc.as_deref(),
            )?;
        }
        crate::shotgun_api::follow::on_retire_or_revive(transaction, name, id, method == "delete")?;
        if name == "Project" {
            retire_project_entities(schema, transaction, id, method == "delete", retired_at)?;
        } else {
            cascade_dependents(schema, transaction, name, id, method == "delete")?;
        }
        if name == "Task" {
            // Tasks that depended on this one follow their remaining dependencies.
            for dependent in
                crate::shotgun_api::dependency::downstream_ids(schema, transaction, id, true)?
            {
                crate::shotgun_api::dependency::refresh(
                    schema,
                    transaction,
                    dependent,
                    crate::shotgun_api::dependency::Snap::Unpinned,
                )?;
            }
            if method == "revive" {
                crate::shotgun_api::dependency::refresh(
                    schema,
                    transaction,
                    id,
                    crate::shotgun_api::dependency::Snap::Unpinned,
                )?;
            }
        } else if name == "TaskDependency" {
            if let Some(task) =
                crate::shotgun_api::dependency::dependency_task(schema, transaction, id)?
            {
                if method == "revive"
                    && crate::shotgun_api::dependency::causes_loop(schema, transaction, task)?
                {
                    return Err(dependency_loop_revival_fault(id));
                }
                crate::shotgun_api::dependency::refresh(
                    schema,
                    transaction,
                    task,
                    crate::shotgun_api::dependency::Snap::Unpinned,
                )?;
            }
        } else if name == "HumanUser" {
            let tasks = crate::shotgun_api::schedule::recalculate_user(schema, transaction, id)?;
            if let Some(task) = schema.entities.get("Task") {
                for task_id in tasks {
                    touch_updated_at(task, transaction, "Task", task_id)?;
                    crate::shotgun_api::dependency::cascade(schema, transaction, task_id)?;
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
                crate::shotgun_api::event_log::log_revival_event(schema, transaction, name, id)?;
            } else if matches!(name, "TimeLog" | "PlaylistShare") {
                // Totals that count the record change between its date change and Revival events.
                crate::shotgun_api::event_log::log_retirement_date_change(
                    schema,
                    transaction,
                    name,
                    id,
                    previous_utc.as_deref(),
                    None,
                )?;
                if name == "TimeLog" {
                    crate::shotgun_api::time_log::count_changed(
                        schema,
                        transaction,
                        id,
                        true,
                        false,
                    )?;
                }
                log_share_count()?;
                crate::shotgun_api::event_log::log_revival_event(schema, transaction, name, id)?;
            } else {
                crate::shotgun_api::event_log::log_entity_revival(
                    schema,
                    transaction,
                    name,
                    id,
                    previous_utc.as_deref(),
                )?;
            }
        } else {
            let ret_utc =
                retirement_utc.unwrap_or_else(crate::shotgun_api::event_log::now_retirement_utc);
            if name == "Project" {
                crate::shotgun_api::event_log::log_retirement_event(
                    schema,
                    transaction,
                    name,
                    id,
                    &ret_utc,
                )?;
            } else if matches!(name, "TimeLog" | "PlaylistShare") {
                // Totals that count the record change between its date change and Retirement events.
                crate::shotgun_api::event_log::log_retirement_date_change(
                    schema,
                    transaction,
                    name,
                    id,
                    None,
                    Some(&ret_utc),
                )?;
                if name == "TimeLog" {
                    crate::shotgun_api::time_log::count_changed(
                        schema,
                        transaction,
                        id,
                        false,
                        false,
                    )?;
                }
                log_share_count()?;
                crate::shotgun_api::event_log::log_retirement_event(
                    schema,
                    transaction,
                    name,
                    id,
                    &ret_utc,
                )?;
            } else {
                crate::shotgun_api::event_log::log_entity_retirement(
                    schema,
                    transaction,
                    name,
                    id,
                    &ret_utc,
                )?;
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
pub(in crate::shotgun_api) fn mark_retired(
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
                            .map(crate::shotgun_api::event_log::format_retirement_utc),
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
    let route = crate::shotgun_api::read::multi_route(schema, "Note", "note_links", field)?;
    let source = crate::shotgun_api::read::route_source(&route);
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
            .map(crate::shotgun_api::event_log::format_retirement_utc)
            .unwrap_or_else(crate::shotgun_api::event_log::now_retirement_utc);
        crate::shotgun_api::event_log::log_cascade_connection_change(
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
    let route = crate::shotgun_api::read::multi_route(schema, "Note", "note_links", field)?;
    let source = crate::shotgun_api::read::route_source(&route);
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
        .map(crate::shotgun_api::event_log::format_retirement_utc);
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
                .map(crate::shotgun_api::event_log::format_retirement_utc)
                .unwrap_or_else(crate::shotgun_api::event_log::now_retirement_utc);
            crate::shotgun_api::event_log::log_cascade_connection_change(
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
            .map(crate::shotgun_api::event_log::format_retirement_utc)
            .unwrap_or_else(crate::shotgun_api::event_log::now_retirement_utc);
        crate::shotgun_api::event_log::log_entity_retirement(
            schema,
            transaction,
            kind,
            id,
            &retirement_utc,
        )?;
    } else if let Some(state) = restored {
        crate::shotgun_api::event_log::log_retirement_date_change(
            schema,
            transaction,
            kind,
            id,
            state.previous_retirement_utc.as_deref(),
            None,
        )?;
        if revival_event {
            crate::shotgun_api::event_log::log_revival_event(schema, transaction, kind, id)?;
        }
    }
    Ok(())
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
            return Err(crate::shotgun_api::fault::crud_failure_with_uuid(
                "revive",
                10,
                match kind {
                    "HumanUser" => format!(
                        "Revive failed for [HumanUser with id={id}]: Can't revive the Person because the column 'Login' (login) has a non-unique value '{value}'."
                    ),
                    "PublishedFileType" => format!(
                        "Revive failed for [PublishedFileType with id={id}]: PG::InFailedSqlTransaction: ERROR:  current transaction is aborted, commands ignored until end of transaction block\n: SELECT \"display_columns\".* FROM \"display_columns\"  WHERE \"display_columns\".\"retirement_date\" IS NULL AND \"display_columns\".\"entity_type\" = 'PublishedFileType'"
                    ),
                    _ => unreachable!(),
                },
            ));
        }
    }
    Ok(())
}

/// Report a dependency loop when a retired dependency is revived.
fn dependency_loop_revival_fault(id: i64) -> ReadError {
    crate::shotgun_api::fault::crud_failure_with_uuid(
        "revive",
        10,
        format!(
            "Revive failed for [TaskDependency with id={id}]: {}",
            crate::shotgun_api::dependency::LOOP
        ),
    )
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

#[cfg(test)]
mod tests {
    //! Verify retirement errors retain both transport formats.

    use super::*;
    use crate::schema::{Field, FieldStorage, FieldType, Metadata};
    use crate::shotgun_api::fault::FaultKind;

    /// Event log retirement denials have CRUD envelopes without event metadata.
    #[test]
    fn event_log_retirement_denial_is_structured() {
        let mut connection = rusqlite::Connection::open_in_memory().unwrap();
        connection
            .execute_batch(
                "CREATE TABLE EventLogEntry (id INTEGER); INSERT INTO EventLogEntry VALUES (1);",
            )
            .unwrap();
        let transaction = connection.transaction().unwrap();
        let mut schema = Schema::default();
        schema.entities.insert(
            "EventLogEntry".into(),
            schema::Entity {
                official_schema: Some(json!({})),
                javascript_schema: Some(json!({"retireable": false})),
                ..Default::default()
            },
        );
        for (method, verb) in [("delete", "deleted"), ("revive", "revived")] {
            let Err(ReadError::Structured(fault)) = retire(
                &schema,
                &transaction,
                method,
                &json!({"type": "EventLogEntry", "id": 1}),
            ) else {
                panic!("expected a structured event log retirement fault");
            };
            let title = format!(
                "Entity of type EventLogEntry can not be {verb} by this user. Rule: Admin -- PermissionRule 271: DENY retire_entity FOR entity_type => EventLogEntry"
            );
            assert_eq!(fault.summary.as_deref(), Some(title.as_str()));
            assert_eq!(
                fault.message,
                format!("API {method}() CRUD ERROR #4: {title}")
            );
            assert!(matches!(fault.kind, FaultKind::Crud));
        }
    }

    /// Non-retireable PageSetting and PageHit delete failures retain CRUD envelopes.
    #[test]
    fn page_record_retirement_denial_is_structured() {
        let mut connection = rusqlite::Connection::open_in_memory().unwrap();
        connection
            .execute_batch(
                "CREATE TABLE PageSetting (id INTEGER); INSERT INTO PageSetting VALUES (1); \
                 CREATE TABLE PageHit (id INTEGER); INSERT INTO PageHit VALUES (1);",
            )
            .unwrap();
        let transaction = connection.transaction().unwrap();
        let mut schema = Schema::default();
        for kind in ["PageSetting", "PageHit"] {
            schema.entities.insert(
                kind.into(),
                schema::Entity {
                    official_schema: Some(json!({})),
                    javascript_schema: Some(json!({"retireable": false})),
                    ..Default::default()
                },
            );
            let Err(ReadError::Structured(fault)) = retire(
                &schema,
                &transaction,
                "delete",
                &json!({"type": kind, "id": 1}),
            ) else {
                panic!("expected a structured {kind} retirement fault");
            };
            let title = format!(
                "Delete failed for [{kind} with id=1]: Entity type {kind} doesn't respond to retirement"
            );
            assert_eq!(fault.summary.as_deref(), Some(title.as_str()));
            assert_eq!(
                fault.message,
                format!("API delete() CRUD ERROR #10: {title}")
            );
            assert!(matches!(fault.kind, FaultKind::Crud));
        }
    }

    /// Loop detection preserves the reference revival message and CRUD metadata.
    #[test]
    fn dependency_loop_revival_fault_is_structured() {
        let ReadError::Structured(fault) = dependency_loop_revival_fault(123) else {
            panic!("expected a structured dependency fault");
        };
        let title = "Revive failed for [TaskDependency with id=123]: Can't create this dependency as it causes a loop.";
        assert_eq!(fault.summary.as_deref(), Some(title));
        assert_eq!(
            fault.message,
            format!("API revive() CRUD ERROR #10: {title}")
        );
        assert!(matches!(fault.kind, FaultKind::CrudWithUuid));
    }

    /// Duplicate user and published-file-type revival errors include CRUD metadata.
    #[test]
    fn duplicate_revival_faults_keep_rpc_and_rest_details() {
        let mut connection = rusqlite::Connection::open_in_memory().unwrap();
        connection
            .execute_batch(
                "CREATE TABLE HumanUser (id INTEGER, login TEXT); \
                 CREATE TABLE PublishedFileType (id INTEGER, code TEXT); \
                 CREATE TABLE _fake_sg_retired_entities (entity_type TEXT, entity_id INTEGER); \
                 INSERT INTO HumanUser VALUES (1, 'Name'), (2, 'name'); \
                 INSERT INTO PublishedFileType VALUES (1, 'name'), (2, 'name');",
            )
            .unwrap();
        let transaction = connection.transaction().unwrap();
        for (kind, field, title) in [
            (
                "HumanUser",
                "login",
                "Revive failed for [HumanUser with id=2]: Can't revive the Person because the column 'Login' (login) has a non-unique value 'name'.",
            ),
            (
                "PublishedFileType",
                "code",
                "Revive failed for [PublishedFileType with id=2]: PG::InFailedSqlTransaction: ERROR:  current transaction is aborted, commands ignored until end of transaction block\n: SELECT \"display_columns\".* FROM \"display_columns\"  WHERE \"display_columns\".\"retirement_date\" IS NULL AND \"display_columns\".\"entity_type\" = 'PublishedFileType'",
            ),
        ] {
            let mut entity = schema::Entity::default();
            entity.fields.insert(
                field.into(),
                Field {
                    display_column_id: None,
                    data_type: FieldType::new("text", Metadata::default()).unwrap(),
                    display_name: None,
                    description: None,
                    storage: FieldStorage::Scalar(field.into()),
                },
            );
            let Err(ReadError::Structured(fault)) =
                validate_revival_uniqueness(&entity, &transaction, kind, 2)
            else {
                panic!("expected a structured duplicate revival fault");
            };
            assert_eq!(fault.summary.as_deref(), Some(title));
            assert_eq!(
                fault.message,
                format!("API revive() CRUD ERROR #10: {title}")
            );
            assert!(matches!(fault.kind, FaultKind::CrudWithUuid));
        }
    }
}
