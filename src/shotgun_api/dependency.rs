//! Keep Task dependencies free of loops and move dependent Tasks like Shotgun.
//!
//! A `TaskDependency` makes its `task` (the downstream Task) depend on its
//! `dependent_task` (the upstream Task). Shotgun places every unpinned
//! downstream Task exactly where its upstream Tasks allow, keeping its
//! duration, and refuses dependencies that would form a loop. Changing a
//! downstream Task's start date by hand pins it; a pinned Task stays put and
//! reports `dependency_violation` when it starts or ends too early.
//!
//! Each dependency type fixes one date of the downstream Task, counted in the
//! downstream Task's working days and shifted by `offset_days`:
//!
//! - `finish-to-start-next-day`: starts the working day after the upstream end.
//! - `start-to-start`: starts when the upstream Task starts.
//! - `finish-to-finish`: ends when the upstream Task ends.
//! - `start-to-finish-next-day`: ends the working day before the upstream start.
//!
//! A zero-length upstream Task (such as a milestone) drops the extra day, and a
//! date that falls on a non-working day moves to the next working day.
//! Upstream Tasks without both a start and an end date place nothing, and the
//! end-date types place only downstream Tasks that have a duration.

use std::collections::BTreeSet;

use rusqlite::{OptionalExtension, Transaction, params};
use serde_json::Value;

use super::read::ReadError;
use super::schedule::{TaskCalendar, date_day, day_date};
use crate::schema::{self, Entity, Schema};

/// The dependency type Shotgun stores when a write doesn't supply one.
pub(super) const DEFAULT_TYPE: &str = "finish-to-start-next-day";

/// Every dependency type Shotgun accepts, in the order its fault lists them.
const TYPES: [&str; 4] = [
    "finish-to-start-next-day",
    "start-to-start",
    "finish-to-finish",
    "start-to-finish-next-day",
];

/// The reason Shotgun gives when a dependency would make a Task depend on itself.
pub(super) const LOOP: &str = "Can't create this dependency as it causes a loop.";

/// How a dependent Task may move when its dependencies are checked.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Snap {
    /// Only refresh `dependency_violation`.
    No,
    /// Move the Task to its dependency position unless it is pinned.
    Unpinned,
    /// Move the Task even when pinned, as Shotgun does for new undated Tasks.
    Always,
    /// Lay an unpinned Task out again from its dependency position even when
    /// its start does not change, as Shotgun does after a calendar change, so
    /// its due date follows the new working days.
    Reflow,
}

/// Return a client-facing fault.
fn fault(message: impl Into<String>) -> ReadError {
    ReadError::Fault(message.into())
}

/// Physical `TaskDependency` columns used to follow dependencies.
struct Columns<'a> {
    task_type: &'a str,
    task_id: &'a str,
    upstream_type: &'a str,
    upstream_id: &'a str,
    kind: Option<&'a str>,
    offset: Option<&'a str>,
}

/// Locate the `TaskDependency` columns, or `None` when the schema has no dependencies.
fn columns(schema: &Schema) -> Option<Columns<'_>> {
    let entity = schema.entities.get("TaskDependency")?;
    let (task_type, task_id) = entity.fields.get("task")?.storage.entity_columns()?;
    let (upstream_type, upstream_id) = entity
        .fields
        .get("dependent_task")?
        .storage
        .entity_columns()?;
    let scalar = |name| {
        entity
            .fields
            .get(name)
            .and_then(|field| field.storage.scalar_column())
    };
    Some(Columns {
        task_type,
        task_id,
        upstream_type,
        upstream_id,
        kind: scalar("dependency_type"),
        offset: scalar("offset_days"),
    })
}

/// Check whether the database records retirements at all.
fn has_retirements(transaction: &Transaction<'_>) -> Result<bool, ReadError> {
    Ok(transaction.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' \
         AND name = '_fake_sg_retired_entities')",
        [],
        |row| row.get(0),
    )?)
}

/// SQL that is true when the named record is not retired.
fn active(retirements: bool, kind: &str, id: &str) -> String {
    if retirements {
        format!(
            "NOT EXISTS (SELECT 1 FROM _fake_sg_retired_entities r \
             WHERE r.entity_type = {kind} AND r.entity_id = {id})"
        )
    } else {
        "1".to_owned()
    }
}

/// Reject a dependency type Shotgun doesn't accept, with its create or update fault.
pub(super) fn validate_type(creating: bool, value: &Value) -> Result<(), ReadError> {
    if value.as_str().is_some_and(|kind| TYPES.contains(&kind)) {
        return Ok(());
    }
    let shown = match value {
        Value::Null => String::new(),
        Value::String(text) => text.clone(),
        other => other.to_string(),
    };
    let detail = format!(
        "Dependency type Dependency type '{shown}' is invalid, accepted values are {}.",
        TYPES.join(", ")
    );
    Err(if creating {
        super::fault::crud_failure_with_uuid(
            "create",
            6,
            format!("Create failed for [TaskDependency]: Validation failed: {detail}"),
        )
    } else {
        super::fault::crud_failure(
            "update",
            5,
            format!("Update failed for [TaskDependency.dependency_type]: {detail}"),
        )
    })
}

/// Store the default dependency type on a dependency created through a Task field.
pub(super) fn initialize_connection(
    schema: &Schema,
    transaction: &Transaction<'_>,
    id: i64,
) -> Result<(), ReadError> {
    if let Some(column) = columns(schema).and_then(|columns| columns.kind) {
        transaction.execute(
            &format!(
                "UPDATE \"TaskDependency\" SET {} = ?1 WHERE id = ?2",
                schema::quote(column)
            ),
            params![DEFAULT_TYPE, id],
        )?;
    }
    sync_task_ids(schema, transaction, id)
}

/// Copy a dependency's Task link IDs into its numeric `task_id` and
/// `dependent_task_id` fields, which Shotgun keeps equal to the links.
pub(super) fn sync_task_ids(
    schema: &Schema,
    transaction: &Transaction<'_>,
    id: i64,
) -> Result<(), ReadError> {
    let (Some(columns), Some(entity)) = (columns(schema), schema.entities.get("TaskDependency"))
    else {
        return Ok(());
    };
    for (field, link) in [
        ("task_id", columns.task_id),
        ("dependent_task_id", columns.upstream_id),
    ] {
        if let Some(column) = entity
            .fields
            .get(field)
            .and_then(|field| field.storage.scalar_column())
        {
            transaction.execute(
                &format!(
                    "UPDATE \"TaskDependency\" SET {} = {} WHERE id = ?1",
                    schema::quote(column),
                    schema::quote(link)
                ),
                [id],
            )?;
        }
    }
    Ok(())
}

/// Read the downstream Task of one dependency record, whether or not it is retired.
pub(super) fn dependency_task(
    schema: &Schema,
    transaction: &Transaction<'_>,
    id: i64,
) -> Result<Option<i64>, ReadError> {
    let Some(columns) = columns(schema) else {
        return Ok(None);
    };
    Ok(transaction
        .query_row(
            &format!(
                "SELECT {} FROM \"TaskDependency\" WHERE id = ?1 AND {} = 'Task'",
                schema::quote(columns.task_id),
                schema::quote(columns.task_type)
            ),
            [id],
            |row| row.get::<_, Option<i64>>(0),
        )
        .optional()?
        .flatten())
}

/// Store Shotgun's display name for a dependency created directly.
pub(super) fn name_dependency(
    schema: &Schema,
    transaction: &Transaction<'_>,
    id: i64,
) -> Result<(), ReadError> {
    let (Some(columns), Some(display)) = (
        columns(schema),
        schema
            .entities
            .get("TaskDependency")
            .and_then(|entity| entity.fields.get("cached_display_name"))
            .and_then(|field| field.storage.scalar_column()),
    ) else {
        return Ok(());
    };
    transaction.execute(
        &format!(
            "UPDATE \"TaskDependency\" SET {display} = 'Task ' || {task} || ' dependent on Task ' || {upstream} \
             WHERE id = ?1 AND {task} IS NOT NULL AND {upstream} IS NOT NULL",
            display = schema::quote(display),
            task = schema::quote(columns.task_id),
            upstream = schema::quote(columns.upstream_id),
        ),
        [id],
    )?;
    Ok(())
}

/// List the Tasks one Task directly depends on through active dependencies.
fn upstream_ids(
    columns: &Columns<'_>,
    retirements: bool,
    transaction: &Transaction<'_>,
    task_id: i64,
) -> Result<Vec<i64>, ReadError> {
    let mut statement = transaction.prepare(&format!(
        "SELECT d.{upstream_id} FROM \"TaskDependency\" d \
         WHERE d.{task_type} = 'Task' AND d.{task_id} = ?1 \
         AND d.{upstream_type} = 'Task' AND d.{upstream_id} IS NOT NULL AND {active}",
        upstream_id = schema::quote(columns.upstream_id),
        upstream_type = schema::quote(columns.upstream_type),
        task_type = schema::quote(columns.task_type),
        task_id = schema::quote(columns.task_id),
        active = active(retirements, "'TaskDependency'", "d.id"),
    ))?;
    let ids = statement
        .query_map([task_id], |row| row.get(0))?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(ids)
}

/// Check whether a Task now depends on itself through its active dependencies.
pub(super) fn causes_loop(
    schema: &Schema,
    transaction: &Transaction<'_>,
    task_id: i64,
) -> Result<bool, ReadError> {
    let Some(columns) = columns(schema) else {
        return Ok(false);
    };
    let retirements = has_retirements(transaction)?;
    let mut seen = BTreeSet::new();
    let mut pending = upstream_ids(&columns, retirements, transaction, task_id)?;
    while let Some(next) = pending.pop() {
        if next == task_id {
            return Ok(true);
        }
        if seen.insert(next) {
            pending.extend(upstream_ids(&columns, retirements, transaction, next)?);
        }
    }
    Ok(false)
}

/// List the Tasks that depend on one Task, optionally including retired dependencies.
pub(super) fn downstream_ids(
    schema: &Schema,
    transaction: &Transaction<'_>,
    task_id: i64,
    include_retired: bool,
) -> Result<Vec<i64>, ReadError> {
    let Some(columns) = columns(schema) else {
        return Ok(Vec::new());
    };
    let retirements = has_retirements(transaction)? && !include_retired;
    let mut statement = transaction.prepare(&format!(
        "SELECT DISTINCT d.{task_id} FROM \"TaskDependency\" d \
         WHERE d.{upstream_type} = 'Task' AND d.{upstream_id} = ?1 \
         AND d.{task_type} = 'Task' AND d.{task_id} IS NOT NULL AND {active} ORDER BY 1",
        upstream_id = schema::quote(columns.upstream_id),
        upstream_type = schema::quote(columns.upstream_type),
        task_type = schema::quote(columns.task_type),
        task_id = schema::quote(columns.task_id),
        active = active(retirements, "'TaskDependency'", "d.id"),
    ))?;
    let ids = statement
        .query_map([task_id], |row| row.get(0))?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(ids)
}

/// Check whether a Task has any active dependency on an active upstream Task.
pub(super) fn has_upstream(
    schema: &Schema,
    transaction: &Transaction<'_>,
    task_id: i64,
) -> Result<bool, ReadError> {
    Ok(!links(schema, transaction, task_id)?.is_empty())
}

/// One active dependency of a downstream Task, with its upstream Task's dates.
struct Link {
    kind: String,
    offset: i64,
    start: Option<String>,
    due: Option<String>,
    duration: Option<i64>,
}

/// Load a downstream Task's active dependencies on active upstream Tasks.
fn links(
    schema: &Schema,
    transaction: &Transaction<'_>,
    task_id: i64,
) -> Result<Vec<Link>, ReadError> {
    let (Some(columns), Some(task)) = (columns(schema), schema.entities.get("Task")) else {
        return Ok(Vec::new());
    };
    let Some([start, due, duration]) = date_columns(task) else {
        return Ok(Vec::new());
    };
    let retirements = has_retirements(transaction)?;
    let kind = columns
        .kind
        .map(|column| format!("d.{}", schema::quote(column)))
        .unwrap_or_else(|| "NULL".to_owned());
    let offset = columns
        .offset
        .map(|column| format!("d.{}", schema::quote(column)))
        .unwrap_or_else(|| "NULL".to_owned());
    let mut statement = transaction.prepare(&format!(
        "SELECT {kind}, {offset}, t.{start}, t.{due}, t.{duration} \
         FROM \"TaskDependency\" d JOIN \"Task\" t ON t.id = d.{upstream_id} \
         WHERE d.{task_type} = 'Task' AND d.{task_id} = ?1 AND d.{upstream_type} = 'Task' \
         AND {active_dependency} AND {active_task} ORDER BY d.id",
        start = schema::quote(start),
        due = schema::quote(due),
        duration = schema::quote(duration),
        upstream_id = schema::quote(columns.upstream_id),
        upstream_type = schema::quote(columns.upstream_type),
        task_type = schema::quote(columns.task_type),
        task_id = schema::quote(columns.task_id),
        active_dependency = active(retirements, "'TaskDependency'", "d.id"),
        active_task = active(retirements, "'Task'", "t.id"),
    ))?;
    let rows = statement
        .query_map([task_id], |row| {
            Ok(Link {
                kind: row
                    .get::<_, Option<String>>(0)?
                    .unwrap_or_else(|| DEFAULT_TYPE.to_owned()),
                offset: row.get::<_, Option<i64>>(1)?.unwrap_or(0),
                start: row.get(2)?,
                due: row.get(3)?,
                duration: row.get(4)?,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

/// Locate a Task's start, due, and duration columns.
fn date_columns(task: &Entity) -> Option<[&str; 3]> {
    Some([
        task.fields.get("start_date")?.storage.scalar_column()?,
        task.fields.get("due_date")?.storage.scalar_column()?,
        task.fields.get("duration")?.storage.scalar_column()?,
    ])
}

/// A Task's current dates and pin state.
pub(super) struct TaskDates {
    pub(super) start: Option<String>,
    due: Option<String>,
    duration: Option<i64>,
    pinned: bool,
}

impl TaskDates {
    /// Check whether two readings of a Task have the same schedule.
    pub(super) fn same_schedule(&self, other: &Self) -> bool {
        self.start == other.start && self.due == other.due && self.duration == other.duration
    }
}

/// Read a Task's dates and whether it is pinned, or `None` without scheduling fields.
pub(super) fn task_dates(
    task: &Entity,
    transaction: &Transaction<'_>,
    id: i64,
) -> Result<Option<TaskDates>, ReadError> {
    let Some([start, due, duration]) = date_columns(task) else {
        return Ok(None);
    };
    let pinned = task
        .fields
        .get("pinned")
        .and_then(|field| field.storage.scalar_column())
        .map(|column| format!("{} IS 1", schema::quote(column)))
        .unwrap_or_else(|| "0".to_owned());
    Ok(transaction
        .query_row(
            &format!(
                "SELECT {}, {}, {}, {pinned} FROM \"Task\" WHERE id = ?1",
                schema::quote(start),
                schema::quote(due),
                schema::quote(duration),
            ),
            [id],
            |row| {
                Ok(TaskDates {
                    start: row.get(0)?,
                    due: row.get(1)?,
                    duration: row.get(2)?,
                    pinned: row.get(3)?,
                })
            },
        )
        .optional()?)
}

/// Where a downstream Task's dependencies place it, and whether it breaks one.
struct Placement {
    /// Whether the Task has any active dependency.
    linked: bool,
    /// The latest start date its dependencies allow, when one can be computed.
    start: Option<i64>,
    /// Whether the Task currently starts or ends before a dependency allows.
    violated: bool,
    /// Whether an upstream Task has a due date but no start date. Shotgun
    /// then keeps the Task's own start as its `inventory_date`.
    due_only: bool,
}

/// Compute a downstream Task's dependency placement in its own working calendar.
fn placement(
    schema: &Schema,
    transaction: &Transaction<'_>,
    task_id: i64,
    dates: &TaskDates,
) -> Result<Placement, ReadError> {
    let links = links(schema, transaction, task_id)?;
    let mut placement = Placement {
        linked: !links.is_empty(),
        start: None,
        violated: false,
        due_only: false,
    };
    let mut calendar = None;
    let start = dates
        .start
        .as_deref()
        .map(|date| date_day(transaction, date))
        .transpose()?;
    let due = dates
        .due
        .as_deref()
        .map(|date| date_day(transaction, date))
        .transpose()?;
    for link in links {
        let (Some(up_start), Some(up_due)) = (&link.start, &link.due) else {
            placement.due_only |= link.start.is_none() && link.due.is_some();
            continue;
        };
        let up_start = date_day(transaction, up_start)?;
        let up_due = date_day(transaction, up_due)?;
        if calendar.is_none() {
            calendar = Some(TaskCalendar::load(schema, transaction, task_id)?);
        }
        let calendar = calendar
            .as_ref()
            .ok_or_else(|| fault("Task calendar could not be loaded"))?;
        let instant = link.duration == Some(0);
        let (starts, day) = match link.kind.as_str() {
            "start-to-start" => (true, calendar.step(up_start, link.offset)?),
            "finish-to-finish" => (false, calendar.step(up_due, link.offset)?),
            "start-to-finish-next-day" => {
                let base = if instant {
                    up_start
                } else {
                    calendar.step(up_start, -1)?
                };
                (false, calendar.step(base, link.offset)?)
            }
            _ => {
                let base = if instant {
                    up_due
                } else {
                    calendar.step(up_due, 1)?
                };
                (true, calendar.step(base, link.offset)?)
            }
        };
        let (candidate, violated) = if starts {
            (day, start.is_some_and(|start| start < day))
        } else {
            // An end date can only place a Task whose duration is known.
            let candidate = match dates.duration {
                Some(duration) if duration > 0 => calendar.start_for_due(day, duration)?,
                Some(_) => day,
                None => continue,
            };
            (candidate, due.is_some_and(|due| due < day))
        };
        placement.violated |= violated;
        placement.start = Some(
            placement
                .start
                .map_or(candidate, |best| best.max(candidate)),
        );
    }
    Ok(placement)
}

/// Compute the start date a Task's dependencies give it, if they give one.
pub(super) fn target_start(
    schema: &Schema,
    transaction: &Transaction<'_>,
    task_id: i64,
) -> Result<Option<String>, ReadError> {
    let Some(task) = schema.entities.get("Task") else {
        return Ok(None);
    };
    let Some(dates) = task_dates(task, transaction, task_id)? else {
        return Ok(None);
    };
    placement(schema, transaction, task_id, &dates)?
        .start
        .map(|day| day_date(transaction, day))
        .transpose()
}

/// Mark a Task as pinned so its dependencies no longer move it.
pub(super) fn pin(task: &Entity, transaction: &Transaction<'_>, id: i64) -> Result<(), ReadError> {
    if let Some(column) = task
        .fields
        .get("pinned")
        .and_then(|field| field.storage.scalar_column())
    {
        transaction.execute(
            &format!(
                "UPDATE \"Task\" SET {} = 1 WHERE id = ?1",
                schema::quote(column)
            ),
            [id],
        )?;
    }
    Ok(())
}

/// Check whether a record is retired.
fn retired(transaction: &Transaction<'_>, kind: &str, id: i64) -> Result<bool, ReadError> {
    if !has_retirements(transaction)? {
        return Ok(false);
    }
    Ok(transaction.query_row(
        "SELECT EXISTS(SELECT 1 FROM _fake_sg_retired_entities WHERE entity_type = ?1 AND entity_id = ?2)",
        (kind, id),
        |row| row.get(0),
    )?)
}

/// Place a downstream Task after its dependencies and refresh `dependency_violation`.
///
/// Moving the Task goes through the ordinary Task update, so its own
/// downstream Tasks follow. A Task whose dependencies give no dates keeps
/// its current violation flag, as Shotgun does.
pub(super) fn refresh(
    schema: &Schema,
    transaction: &Transaction<'_>,
    task_id: i64,
    snap: Snap,
) -> Result<(), ReadError> {
    refresh_task(schema, transaction, task_id, snap, true)
}

/// Refresh `dependency_violation` without recomputing `inventory_date`.
///
/// Shotgun leaves `inventory_date` alone when a Task's own due date or
/// duration is edited without moving its start.
pub(super) fn refresh_keeping_inventory(
    schema: &Schema,
    transaction: &Transaction<'_>,
    task_id: i64,
) -> Result<(), ReadError> {
    refresh_task(schema, transaction, task_id, Snap::No, false)
}

/// Shared body of [`refresh`]; `inventory` says whether to store `inventory_date`.
fn refresh_task(
    schema: &Schema,
    transaction: &Transaction<'_>,
    task_id: i64,
    snap: Snap,
    inventory: bool,
) -> Result<(), ReadError> {
    let Some(task) = schema.entities.get("Task") else {
        return Ok(());
    };
    if retired(transaction, "Task", task_id)? {
        return Ok(());
    }
    let Some(mut dates) = task_dates(task, transaction, task_id)? else {
        return Ok(());
    };
    let mut placement = placement(schema, transaction, task_id, &dates)?;
    let movable = match snap {
        Snap::No => false,
        Snap::Unpinned | Snap::Reflow => !dates.pinned,
        Snap::Always => true,
    };
    // Shotgun logs the new inventory_date before the dates a move changes.
    if inventory {
        let start = inventory_start(transaction, &placement, &dates)?;
        store_inventory_date(schema, task, transaction, task_id, start)?;
    }
    if movable
        && let Some(day) = placement.start
        && (snap == Snap::Reflow
            || dates
                .start
                .as_deref()
                .map(|start| date_day(transaction, start))
                .transpose()?
                != Some(day))
    {
        let start = day_date(transaction, day)?;
        super::write::reschedule_task(schema, transaction, task_id, &start)?;
        dates = task_dates(task, transaction, task_id)?
            .ok_or_else(|| fault("Task schedule storage is unavailable"))?;
        placement = self::placement(schema, transaction, task_id, &dates)?;
    }
    if inventory {
        let start = inventory_start(transaction, &placement, &dates)?;
        store_inventory_date(schema, task, transaction, task_id, start)?;
    }
    let Some(column) = task
        .fields
        .get("dependency_violation")
        .and_then(|field| field.storage.scalar_column())
    else {
        return Ok(());
    };
    let violation = if !placement.linked {
        false
    } else if placement.start.is_none() {
        return Ok(());
    } else {
        dates.pinned && placement.violated
    };
    let updated = transaction.execute(
        &format!(
            "UPDATE \"Task\" SET {column} = ?1 WHERE id = ?2 AND {column} IS NOT ?1",
            column = schema::quote(column)
        ),
        params![violation, task_id],
    )?;
    if updated > 0 {
        super::event_log::log_attribute_change(
            schema,
            transaction,
            "Task",
            task_id,
            "dependency_violation",
            Some("checkbox"),
            serde_json::json!(!violation),
            serde_json::json!(violation),
            false,
        )?;
    }
    Ok(())
}

/// Store `inventory_date`, the start a Task's dependencies give it.
///
/// Shotgun keeps this even for pinned Tasks, so it shows where the Task
/// would start without its pin. It is empty when no start can be computed.
///
/// A change is logged as a Task attribute change, as Shotgun does.
fn store_inventory_date(
    schema: &Schema,
    task: &Entity,
    transaction: &Transaction<'_>,
    task_id: i64,
    start: Option<i64>,
) -> Result<(), ReadError> {
    let Some(column) = task
        .fields
        .get("inventory_date")
        .and_then(|field| field.storage.scalar_column())
    else {
        return Ok(());
    };
    let value = start.map(|day| day_date(transaction, day)).transpose()?;
    let previous: Option<String> = transaction.query_row(
        &format!(
            "SELECT {} FROM \"Task\" WHERE id = ?1",
            schema::quote(column)
        ),
        [task_id],
        |row| row.get(0),
    )?;
    if previous == value {
        return Ok(());
    }
    transaction.execute(
        &format!(
            "UPDATE \"Task\" SET {} = ?1 WHERE id = ?2",
            schema::quote(column)
        ),
        params![value, task_id],
    )?;
    super::event_log::log_attribute_change(
        schema,
        transaction,
        "Task",
        task_id,
        "inventory_date",
        Some("date"),
        serde_json::json!(previous),
        serde_json::json!(value),
        false,
    )?;
    Ok(())
}

/// The `inventory_date` a placement gives a Task: its dependency start, or
/// its own start when an upstream Task has only a due date.
fn inventory_start(
    transaction: &Transaction<'_>,
    placement: &Placement,
    dates: &TaskDates,
) -> Result<Option<i64>, ReadError> {
    match placement.start {
        Some(day) => Ok(Some(day)),
        None if placement.due_only => dates
            .start
            .as_deref()
            .map(|start| date_day(transaction, start))
            .transpose(),
        None => Ok(None),
    }
}

/// Move the unpinned Tasks that depend on a Task after its schedule changes.
pub(super) fn cascade(
    schema: &Schema,
    transaction: &Transaction<'_>,
    task_id: i64,
) -> Result<(), ReadError> {
    for downstream in downstream_ids(schema, transaction, task_id, false)? {
        refresh(schema, transaction, downstream, Snap::Unpinned)?;
    }
    Ok(())
}
