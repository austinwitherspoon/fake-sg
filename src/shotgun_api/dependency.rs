//! Keep Task dependencies free of loops and move dependent Tasks like Shotgun.
//!
//! A `TaskDependency` makes its `task` (the downstream Task) depend on its
//! `dependent_task` (the upstream Task). Shotgun places every unpinned
//! downstream Task exactly where its upstream Tasks allow, keeping its
//! duration, and refuses dependencies that would form a loop. Changing a
//! downstream Task's start date by hand pins it; a pinned Task stays put and
//! reports `dependency_violation` when it starts too early.
//!
//! Each dependency type fixes one date of the downstream Task, counted in the
//! downstream Task's working days and shifted by `offset_days`:
//!
//! - `finish-to-start-next-day`: starts the working day after the upstream end.
//! - `start-to-start`: starts when the upstream Task starts.
//! - `finish-to-finish`: ends when the upstream Task ends.
//! - `start-to-finish-next-day`: ends the working day before the upstream start.
//!
//! An upstream Task without a duration, or with none left (such as a
//! milestone), drops the extra day, and a date that falls on a non-working day
//! moves to the next working day before the offset is counted.
//!
//! Incomplete upstream Tasks follow Shotgun's own rules, which [`target`]
//! applies: one without an end date places nothing, one with only an end date
//! keeps the downstream Task at its own start, and an end-date type can't place
//! a downstream Task that has no duration.

use std::collections::BTreeSet;

use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde_json::Value;

use super::read::ReadError;
use super::schedule::{self, Place, Plan, TaskCalendar, Unlogged, date_day};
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

/// Where a downstream Task's dependencies put its start.
pub(super) enum Target {
    /// They can't tell, so everything recorded about them stays as it was.
    Unknown,
    /// They give no start.
    Nowhere,
    /// They give this start day.
    Day(i64),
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

/// Read the downstream and upstream Task IDs of one dependency record.
pub(super) fn dependency_ends(
    schema: &Schema,
    connection: &Connection,
    id: i64,
) -> Result<(Option<i64>, Option<i64>), ReadError> {
    let columns = columns(schema).ok_or_else(|| fault("TaskDependency storage is unavailable"))?;
    Ok(connection.query_row(
        &format!(
            "SELECT {}, {} FROM \"TaskDependency\" WHERE id = ?1",
            schema::quote(columns.task_id),
            schema::quote(columns.upstream_id)
        ),
        [id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?)
}

/// Store Shotgun's display name for a dependency.
///
/// Shotgun does this whenever a dependency itself is written or revived. One made
/// by linking Tasks has no name until then.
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
///
/// The Task linked first comes first, the order in which Shotgun moves them
/// unless their dependencies were edited since.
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
        "SELECT d.{task_id} FROM \"TaskDependency\" d \
         WHERE d.{upstream_type} = 'Task' AND d.{upstream_id} = ?1 \
         AND d.{task_type} = 'Task' AND d.{task_id} IS NOT NULL AND {active} \
         GROUP BY d.{task_id} ORDER BY MIN(d.id)",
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
pub(super) fn has_upstream(place: Place<'_, '_>) -> Result<bool, ReadError> {
    Ok(!links(place.schema, place.transaction, place.id, None)?.is_empty())
}

/// One active dependency of a downstream Task, with its upstream Task's dates.
struct Link {
    kind: String,
    offset: i64,
    start: Option<i64>,
    due: Option<i64>,
    duration: Option<i64>,
}

/// Load a downstream Task's active dependencies on active upstream Tasks.
///
/// `moved` is an upstream Task's ID with the schedule to use instead of its stored one.
fn links(
    schema: &Schema,
    transaction: &Transaction<'_>,
    task_id: i64,
    moved: Option<(i64, &Plan)>,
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
        "SELECT {kind}, {offset}, t.{start}, t.{due}, t.{duration}, t.id \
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
    let mut rows = statement.query([task_id])?;
    let mut links = Vec::new();
    while let Some(row) = rows.next()? {
        let day = |index| {
            row.get::<_, Option<String>>(index)?
                .map(|date| date_day(transaction, &date))
                .transpose()
        };
        let upstream = row.get::<_, i64>(5)?;
        let (start, due, duration) = match moved {
            Some((id, plan)) if id == upstream => plan.dates_and_duration(),
            _ => (day(2)?, day(3)?, row.get(4)?),
        };
        links.push(Link {
            kind: row
                .get::<_, Option<String>>(0)?
                .unwrap_or_else(|| DEFAULT_TYPE.to_owned()),
            offset: row.get::<_, Option<i64>>(1)?.unwrap_or(0),
            start,
            due,
            duration,
        });
    }
    Ok(links)
}

/// Locate a Task's start, due, and duration columns.
fn date_columns(task: &Entity) -> Option<[&str; 3]> {
    Some([
        task.fields.get("start_date")?.storage.scalar_column()?,
        task.fields.get("due_date")?.storage.scalar_column()?,
        task.fields.get("duration")?.storage.scalar_column()?,
    ])
}

/// Work out where a downstream Task's dependencies put its start.
///
/// `start` and `duration` are the Task's own. One dependency decides, the one
/// that [`rank`]s latest. Two kinds of incomplete Task are special, as on the
/// reference server:
///
/// - An upstream Task with only a due date offers the downstream Task's own
///   start, which counts only when no other dependency gives one.
/// - An end-date type can't turn its end into a start for a Task without a
///   duration, so when it decides, the result is unknown.
///
/// `moved` is as in [`links`].
pub(super) fn target(
    place: Place<'_, '_>,
    start: Option<i64>,
    duration: Option<i64>,
    moved: Option<(i64, &Plan)>,
) -> Result<Target, ReadError> {
    let mut best = None;
    let mut own_start = false;
    let mut calendar = None;
    for link in links(place.schema, place.transaction, place.id, moved)? {
        let Some(up_due) = link.due else {
            continue;
        };
        let Some(up_start) = link.start else {
            own_start = true;
            continue;
        };
        let calendar = task_calendar(&mut calendar, place)?;
        // Without any work, the upstream Task's end is not followed by a next day.
        let next_day = i64::from(link.duration.unwrap_or(0) != 0);
        let (ends, date, steps) = match link.kind.as_str() {
            "start-to-start" => (false, up_start, 0),
            "finish-to-finish" => (true, up_due, 0),
            "start-to-finish-next-day" => (true, up_start, -next_day),
            _ => (false, up_due, next_day),
        };
        // The offset is counted from the working day found first.
        let day = calendar.step(calendar.step(date, steps)?, link.offset)?;
        let day = match duration {
            Some(duration) if ends && duration > 0 => Some(calendar.start_for_due(day, duration)?),
            None if ends => None,
            _ => Some(day),
        };
        let mut rank = rank(calendar, date, steps, link.offset)?;
        if ends {
            rank -= calendar.days(duration.unwrap_or(0));
        }
        // On a tie, a dependency that fixes the end decides.
        best = best.max(Some((rank, ends, day)));
    }
    Ok(match (best, start) {
        (Some((_, _, None)), _) => Target::Unknown,
        (Some((_, _, Some(day))), _) => Target::Day(day),
        (None, Some(start)) if own_start => {
            Target::Day(task_calendar(&mut calendar, place)?.step(start, 0)?)
        }
        _ => Target::Nowhere,
    })
}

/// Return the date by which Shotgun decides which of several dependencies counts.
///
/// It is not the date the dependency gives: the day after an upstream end, and
/// the day after the last day of a positive offset, stay on a day off here
/// instead of moving to the next working day.
fn rank(calendar: &TaskCalendar, date: i64, steps: i64, offset: i64) -> Result<i64, ReadError> {
    let date = match steps {
        1 => date + 1,
        -1 => calendar.step(date, -1)?,
        _ => date,
    };
    Ok(match offset {
        0 => date,
        1.. => calendar.step(calendar.step(date, 0)?, offset - 1)? + 1,
        _ => calendar.step(date, offset)?,
    })
}

/// Return a Task's calendar, loading it when it is first needed.
fn task_calendar<'c>(
    calendar: &'c mut Option<TaskCalendar>,
    place: Place<'_, '_>,
) -> Result<&'c TaskCalendar, ReadError> {
    if calendar.is_none() {
        *calendar = Some(TaskCalendar::load(
            place.schema,
            place.transaction,
            place.id,
        )?);
    }
    calendar
        .as_ref()
        .ok_or_else(|| fault("Task calendar could not be loaded"))
}

/// Check whether a record is retired.
pub(super) fn retired(
    transaction: &Transaction<'_>,
    kind: &str,
    id: i64,
) -> Result<bool, ReadError> {
    if !has_retirements(transaction)? {
        return Ok(false);
    }
    Ok(transaction.query_row(
        "SELECT EXISTS(SELECT 1 FROM _fake_sg_retired_entities WHERE entity_type = ?1 AND entity_id = ?2)",
        (kind, id),
        |row| row.get(0),
    )?)
}

/// Put a Task where its dependencies place it, and let its dependent Tasks follow.
///
/// A pinned Task stays where it is, and only `inventory_date` and
/// `dependency_violation` are updated. A retired Task is left alone.
pub(super) fn refresh(
    schema: &Schema,
    transaction: &Transaction<'_>,
    task_id: i64,
) -> Result<(), ReadError> {
    refresh_as(schema, transaction, task_id, None, None)
}

/// Do what [`refresh`] does for a Task whose schedule may have been read earlier.
///
/// Only the fields that differ from `plan` are saved and logged. `moved` is as
/// in [`links`].
pub(super) fn refresh_as(
    schema: &Schema,
    transaction: &Transaction<'_>,
    task_id: i64,
    plan: Option<Plan>,
    moved: Option<(i64, &Plan)>,
) -> Result<(), ReadError> {
    if retired(transaction, "Task", task_id)? {
        return Ok(());
    }
    let Some(entity) = schema.entities.get("Task") else {
        return Ok(());
    };
    let plan = match plan {
        Some(plan) => Some(plan),
        None => Plan::load(entity, transaction, task_id)?,
    };
    let Some(plan) = plan else {
        return Ok(());
    };
    let place = Place {
        schema,
        entity,
        transaction,
        id: task_id,
    };
    settle(place, plan, None, moved).map(drop)
}

/// Clear what a Task's dependencies say about it, leaving its dates alone.
///
/// A Task that is deleted loses this along with its first dependency.
pub(super) fn forget(
    schema: &Schema,
    transaction: &Transaction<'_>,
    task_id: i64,
) -> Result<(), ReadError> {
    let Some(entity) = schema.entities.get("Task") else {
        return Ok(());
    };
    let Some(plan) = Plan::load(entity, transaction, task_id)? else {
        return Ok(());
    };
    let place = Place {
        schema,
        entity,
        transaction,
        id: task_id,
    };
    schedule::settle(place, plan, None, false, None).map(drop)
}

/// Do what [`refresh`] does for a Task that was just laid out again.
///
/// `plan` is its schedule now, and `unlogged` what that changed. Returns the
/// schedule it ends up with.
pub(super) fn refresh_from(
    place: Place<'_, '_>,
    plan: Plan,
    unlogged: Unlogged,
) -> Result<Plan, ReadError> {
    settle(place, plan, Some(unlogged), None)
}

/// Place a Task by its dependencies, starting from the given schedule.
///
/// Returns its new schedule. `moved` is as in [`links`].
fn settle(
    place: Place<'_, '_>,
    plan: Plan,
    unlogged: Option<Unlogged>,
    moved: Option<(i64, &Plan)>,
) -> Result<Plan, ReadError> {
    let (start, _, duration) = plan.dates_and_duration();
    let day = match target(place, start, duration, moved)? {
        Target::Unknown => {
            if let Some(unlogged) = unlogged {
                unlogged.log(place, &plan)?;
            }
            return Ok(plan);
        }
        Target::Nowhere => None,
        Target::Day(day) => Some(day),
    };
    schedule::settle(place, plan, day, true, unlogged)
}

/// Check the Tasks that depend on a Task after its schedule changes.
///
/// Shotgun places them by the Task it has in memory. Give that schedule as
/// `plan` when it can differ from the stored one.
pub(super) fn cascade(
    schema: &Schema,
    transaction: &Transaction<'_>,
    task_id: i64,
    plan: Option<&Plan>,
) -> Result<(), ReadError> {
    let moved = plan.map(|plan| (task_id, plan));
    for downstream in downstream_ids(schema, transaction, task_id, false)? {
        refresh_as(schema, transaction, downstream, None, moved)?;
    }
    Ok(())
}
