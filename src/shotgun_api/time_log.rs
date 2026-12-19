//! Task time-tracking totals kept in step with TimeLogs and estimates.
//!
//! Shotgun stores three read-only Task fields: `time_logs_sum`, the total
//! `duration` of the Task's active TimeLogs; `time_vs_est`, the estimate
//! (`est_in_mins`, an empty one counting as 0) minus that total, or empty when
//! the Task has neither; and `time_percent_of_est`, the total as a rounded
//! percentage of the estimate, or empty when the estimate is empty or 0.
//! Creating, editing, moving, retiring, or reviving a TimeLog recalculates
//! its Tasks and logs each change, and changing a Task's estimate
//! recalculates the two estimate figures. An update recalculates as each of
//! the TimeLog's fields is written, so a request that moves a TimeLog and
//! changes its duration logs totals that use the old duration first.

use rusqlite::{OptionalExtension, Transaction};
use serde_json::{Value, json};

use crate::schema::{self, Entity, Schema};

use super::read::ReadError;

/// The Task fields this module maintains, in the order Shotgun logs their changes.
const FIELDS: [(&str, &str); 3] = [
    ("time_vs_est", "duration"),
    ("time_percent_of_est", "percent"),
    ("time_logs_sum", "duration"),
];

/// Work out `time_vs_est` and `time_percent_of_est` from an estimate and logged total.
fn estimate_figures(estimate: Option<i64>, logged: i64) -> (Option<i64>, Option<i64>) {
    let versus = match estimate {
        None if logged == 0 => None,
        estimate => Some(estimate.unwrap_or(0) - logged),
    };
    let percent = estimate
        .filter(|estimate| *estimate != 0)
        .map(|estimate| (logged as f64 * 100.0 / estimate as f64).round() as i64);
    (versus, percent)
}

/// Return a Task field's stored column.
fn column<'a>(task: &'a Entity, field: &str) -> Option<&'a str> {
    task.fields
        .get(field)
        .and_then(|field| field.storage.scalar_column())
}

/// Return whether this site's Task schema has every field the totals need.
fn task_schema(schema: &Schema) -> Option<&Entity> {
    let task = schema.entities.get("Task")?;
    [
        "est_in_mins",
        "time_logs_sum",
        "time_vs_est",
        "time_percent_of_est",
    ]
    .iter()
    .all(|field| column(task, field).is_some())
    .then_some(task)
}

/// Read a Task's stored integer field, `None` when empty or when the Task is missing.
fn read_integer(
    task: &Entity,
    transaction: &Transaction<'_>,
    id: i64,
    field: &str,
) -> Result<Option<i64>, ReadError> {
    let Some(column) = column(task, field) else {
        return Ok(None);
    };
    Ok(transaction
        .query_row(
            &format!(
                "SELECT CAST({} AS INTEGER) FROM \"Task\" WHERE id = ?1",
                schema::quote(column)
            ),
            [id],
            |row| row.get::<_, Option<i64>>(0),
        )
        .optional()?
        .flatten())
}

/// Store a Task's three totals.
fn store(
    task: &Entity,
    transaction: &Transaction<'_>,
    id: i64,
    values: [Option<i64>; 3],
) -> Result<(), ReadError> {
    let assignments: Vec<String> = FIELDS
        .iter()
        .enumerate()
        .filter_map(|(index, (field, _))| {
            column(task, field).map(|column| format!("{} = ?{}", schema::quote(column), index + 1))
        })
        .collect();
    transaction.execute(
        &format!(
            "UPDATE \"Task\" SET {} WHERE id = ?4",
            assignments.join(", ")
        ),
        rusqlite::params![values[0], values[1], values[2], id],
    )?;
    Ok(())
}

/// Refresh a Task's estimate figures after its estimate was written.
///
/// The logged total keeps its stored value (0 for a new Task). The write's
/// own event snapshot logs any change.
pub(super) fn refresh_estimate(
    schema: &Schema,
    transaction: &Transaction<'_>,
    id: i64,
) -> Result<(), ReadError> {
    let Some(task) = task_schema(schema) else {
        return Ok(());
    };
    let logged = read_integer(task, transaction, id, "time_logs_sum")?.unwrap_or(0);
    let estimate = read_integer(task, transaction, id, "est_in_mins")?;
    let (versus, percent) = estimate_figures(estimate, logged);
    store(task, transaction, id, [versus, percent, Some(logged)])
}

/// Return the Task a TimeLog is logged against, if any.
pub(super) fn time_log_task(
    schema: &Schema,
    transaction: &Transaction<'_>,
    id: i64,
) -> Result<Option<i64>, ReadError> {
    let Some((type_column, id_column)) = schema
        .entities
        .get("TimeLog")
        .and_then(|time_log| time_log.fields.get("entity"))
        .and_then(|field| field.storage.entity_columns())
    else {
        return Ok(None);
    };
    Ok(transaction
        .query_row(
            &format!(
                "SELECT {} FROM \"TimeLog\" WHERE id = ?1 AND {} = 'Task'",
                schema::quote(id_column),
                schema::quote(type_column)
            ),
            [id],
            |row| row.get::<_, Option<i64>>(0),
        )
        .optional()?
        .flatten())
}

/// A TimeLog partway through an update: the Task and duration written so far.
#[derive(Clone, Copy)]
pub(super) struct Partial {
    time_log: i64,
    task: Option<i64>,
    duration: i64,
}

/// Follows one TimeLog update field by field, recalculating its Tasks as Shotgun does.
pub(super) struct Tracker {
    original_task: Option<i64>,
    partial: Partial,
}

impl Tracker {
    /// Record a TimeLog's Task and duration before an update writes them.
    pub(super) fn before(
        schema: &Schema,
        transaction: &Transaction<'_>,
        id: i64,
    ) -> Result<Self, ReadError> {
        let task = time_log_task(schema, transaction, id)?;
        Ok(Self {
            original_task: task,
            partial: Partial {
                time_log: id,
                task,
                duration: time_log_duration(schema, transaction, id)?,
            },
        })
    }

    /// The Task the TimeLog was logged against before the update.
    pub(super) fn original_task(&self) -> Option<i64> {
        self.original_task
    }

    /// Take in one field's logged change and recalculate the Tasks it affects.
    ///
    /// A new `entity` recalculates the previous Task and then the new one,
    /// and a new `duration` recalculates the current Task, each counting the
    /// TimeLog with only the fields written so far.
    pub(super) fn after_field(
        &mut self,
        schema: &Schema,
        transaction: &Transaction<'_>,
        field: &str,
    ) -> Result<(), ReadError> {
        let id = self.partial.time_log;
        let mut tasks = Vec::new();
        match field {
            "entity" => {
                tasks.extend(self.partial.task);
                self.partial.task = time_log_task(schema, transaction, id)?;
                tasks.extend(self.partial.task.filter(|task| !tasks.contains(task)));
            }
            "duration" => {
                self.partial.duration = time_log_duration(schema, transaction, id)?;
                tasks.extend(self.partial.task);
            }
            _ => {}
        }
        for task in tasks {
            refresh_task(schema, transaction, task, false, Some(self.partial))?;
        }
        Ok(())
    }
}

/// Read a TimeLog's stored duration, 0 when empty.
fn time_log_duration(
    schema: &Schema,
    transaction: &Transaction<'_>,
    id: i64,
) -> Result<i64, ReadError> {
    let Some(duration) = schema
        .entities
        .get("TimeLog")
        .and_then(|time_log| column(time_log, "duration"))
    else {
        return Ok(0);
    };
    Ok(transaction
        .query_row(
            &format!(
                "SELECT CAST({} AS INTEGER) FROM \"TimeLog\" WHERE id = ?1",
                schema::quote(duration)
            ),
            [id],
            |row| row.get::<_, Option<i64>>(0),
        )
        .optional()?
        .flatten()
        .unwrap_or(0))
}

/// Add up the durations of a Task's active TimeLogs.
///
/// With `partial`, that TimeLog counts with its partly written Task and
/// duration instead of its stored ones.
fn logged_total(
    schema: &Schema,
    transaction: &Transaction<'_>,
    task_id: i64,
    partial: Option<Partial>,
) -> Result<i64, ReadError> {
    let Some(time_log) = schema.entities.get("TimeLog") else {
        return Ok(0);
    };
    let (Some((type_column, id_column)), Some(duration)) = (
        time_log
            .fields
            .get("entity")
            .and_then(|field| field.storage.entity_columns()),
        column(time_log, "duration"),
    ) else {
        return Ok(0);
    };
    let has_retired: bool = transaction.query_row(
        "SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE name = '_fake_sg_retired_entities')",
        [],
        |row| row.get(0),
    )?;
    let active = if has_retired {
        " AND NOT EXISTS (SELECT 1 FROM _fake_sg_retired_entities r WHERE r.entity_type = 'TimeLog' AND r.entity_id = t.id)"
    } else {
        ""
    };
    let total: i64 = transaction.query_row(
        &format!(
            "SELECT CAST(COALESCE(SUM({}), 0) AS INTEGER) FROM \"TimeLog\" t WHERE {} = 'Task' AND {} = ?1 AND t.id IS NOT ?2{active}",
            schema::quote(duration),
            schema::quote(type_column),
            schema::quote(id_column)
        ),
        rusqlite::params![task_id, partial.map(|partial| partial.time_log)],
        |row| row.get(0),
    )?;
    Ok(match partial {
        Some(partial) if partial.task == Some(task_id) => total + partial.duration,
        _ => total,
    })
}

/// Recalculate a Task's totals from its TimeLogs and log each change.
///
/// `in_create` marks the events as part of the TimeLog create that caused
/// them, and `partial` counts a TimeLog partway through an update.
pub(super) fn refresh_task(
    schema: &Schema,
    transaction: &Transaction<'_>,
    task_id: i64,
    in_create: bool,
    partial: Option<Partial>,
) -> Result<(), ReadError> {
    let Some(task) = task_schema(schema) else {
        return Ok(());
    };
    let exists: Option<i64> = transaction
        .query_row("SELECT id FROM \"Task\" WHERE id = ?1", [task_id], |row| {
            row.get(0)
        })
        .optional()?;
    if exists.is_none() {
        return Ok(());
    }
    let before = [
        read_integer(task, transaction, task_id, "time_vs_est")?,
        read_integer(task, transaction, task_id, "time_percent_of_est")?,
        read_integer(task, transaction, task_id, "time_logs_sum")?,
    ];
    let logged = logged_total(schema, transaction, task_id, partial)?;
    let estimate = read_integer(task, transaction, task_id, "est_in_mins")?;
    let (versus, percent) = estimate_figures(estimate, logged);
    let after = [versus, percent, Some(logged)];
    store(task, transaction, task_id, after)?;
    for ((field, data_type), (old, new)) in FIELDS.iter().zip(before.into_iter().zip(after)) {
        if old != new {
            super::event_log::log_attribute_change(
                schema,
                transaction,
                "Task",
                task_id,
                field,
                Some(data_type),
                old.map_or(Value::Null, |value| json!(value)),
                new.map_or(Value::Null, |value| json!(value)),
                in_create,
            )?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::estimate_figures;

    /// Match the figures observed on the reference server.
    #[test]
    fn estimate_figures_match_reference() {
        assert_eq!(estimate_figures(None, 0), (None, None));
        assert_eq!(estimate_figures(Some(120), 0), (Some(120), Some(0)));
        assert_eq!(estimate_figures(Some(120), 190), (Some(-70), Some(158)));
        assert_eq!(estimate_figures(Some(0), 90), (Some(-90), None));
        assert_eq!(estimate_figures(Some(7), 90), (Some(-83), Some(1286)));
        assert_eq!(estimate_figures(Some(-30), 90), (Some(-120), Some(-300)));
        assert_eq!(estimate_figures(None, 90), (Some(-90), None));
        assert_eq!(estimate_figures(Some(300), 100), (Some(200), Some(33)));
    }
}
