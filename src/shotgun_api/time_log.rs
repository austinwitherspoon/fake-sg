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
//!
//! A Ticket's `time_logs_sum` is not stored: `derived.rs` adds it up on read.
//! This module only logs its changes, which it works out from what the one
//! written TimeLog counted before and after.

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

/// The Task or Ticket a TimeLog is logged against.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Target {
    Task(i64),
    Ticket(i64),
}

/// Return the Task or Ticket a TimeLog is logged against, if any.
pub(super) fn time_log_target(
    schema: &Schema,
    transaction: &Transaction<'_>,
    id: i64,
) -> Result<Option<Target>, ReadError> {
    let Some((type_column, id_column)) = schema
        .entities
        .get("TimeLog")
        .and_then(|time_log| time_log.fields.get("entity"))
        .and_then(|field| field.storage.entity_columns())
    else {
        return Ok(None);
    };
    let link: Option<(Option<String>, Option<i64>)> = transaction
        .query_row(
            &format!(
                "SELECT {}, {} FROM \"TimeLog\" WHERE id = ?1",
                schema::quote(type_column),
                schema::quote(id_column),
            ),
            [id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    Ok(match link {
        Some((Some(kind), Some(id))) if kind == "Task" => Some(Target::Task(id)),
        Some((Some(kind), Some(id))) if kind == "Ticket" => Some(Target::Ticket(id)),
        _ => None,
    })
}

/// A TimeLog partway through an update: the target and duration written so far.
#[derive(Clone, Copy)]
pub(super) struct Partial {
    time_log: i64,
    target: Option<Target>,
    duration: i64,
}

impl Partial {
    /// Return how much the TimeLog adds to `target`'s total.
    fn counted(&self, target: Target) -> i64 {
        if self.target == Some(target) {
            self.duration
        } else {
            0
        }
    }
}

/// Follows one TimeLog update field by field, recalculating its totals as Shotgun does.
pub(super) struct Tracker {
    original: Option<Target>,
    partial: Partial,
}

impl Tracker {
    /// Record a TimeLog's target and duration before an update writes them.
    pub(super) fn before(
        schema: &Schema,
        transaction: &Transaction<'_>,
        id: i64,
    ) -> Result<Self, ReadError> {
        let partial = stored(schema, transaction, id)?;
        Ok(Self {
            original: partial.target,
            partial,
        })
    }

    /// The Task or Ticket the TimeLog was logged against before the update.
    pub(super) fn original(&self) -> Option<Target> {
        self.original
    }

    /// Take in one field's logged change and recalculate the totals it affects.
    ///
    /// A new `entity` recalculates the previous target and then the new one,
    /// and a new `duration` recalculates the current target, each counting the
    /// TimeLog with only the fields written so far.
    pub(super) fn after_field(
        &mut self,
        schema: &Schema,
        transaction: &Transaction<'_>,
        field: &str,
    ) -> Result<(), ReadError> {
        let id = self.partial.time_log;
        let before = self.partial;
        let mut targets = Vec::new();
        match field {
            "entity" => {
                self.partial.target = time_log_target(schema, transaction, id)?;
                targets.extend(before.target);
                targets.extend(self.partial.target.filter(|new| !targets.contains(new)));
            }
            "duration" => {
                self.partial.duration = time_log_duration(schema, transaction, id)?;
                targets.extend(self.partial.target);
            }
            _ => {}
        }
        for target in targets {
            match target {
                Target::Task(task) => {
                    refresh_task(schema, transaction, task, false, Some(self.partial))?;
                }
                Target::Ticket(ticket) => log_ticket_change(
                    schema,
                    transaction,
                    ticket,
                    id,
                    (before.counted(target), self.partial.counted(target)),
                    false,
                )?,
            }
        }
        Ok(())
    }
}

/// Read a TimeLog's stored target and duration.
fn stored(schema: &Schema, transaction: &Transaction<'_>, id: i64) -> Result<Partial, ReadError> {
    Ok(Partial {
        time_log: id,
        target: time_log_target(schema, transaction, id)?,
        duration: time_log_duration(schema, transaction, id)?,
    })
}

/// Settle the total of a TimeLog's target after the TimeLog starts or stops counting.
///
/// `counts` is true once it was created or revived and false once it was
/// retired; `in_create` marks the events as part of its creation.
pub(super) fn count_changed(
    schema: &Schema,
    transaction: &Transaction<'_>,
    id: i64,
    counts: bool,
    in_create: bool,
) -> Result<(), ReadError> {
    let time_log = stored(schema, transaction, id)?;
    match time_log.target {
        Some(Target::Task(task)) => refresh_task(schema, transaction, task, in_create, None),
        Some(Target::Ticket(ticket)) => {
            let change = if counts {
                (0, time_log.duration)
            } else {
                (time_log.duration, 0)
            };
            log_ticket_change(schema, transaction, ticket, id, change, in_create)
        }
        None => Ok(()),
    }
}

/// Log a Ticket's new `time_logs_sum` when one TimeLog's share of it changes.
///
/// `change` holds the minutes the TimeLog counted before and counts now.
fn log_ticket_change(
    schema: &Schema,
    transaction: &Transaction<'_>,
    ticket_id: i64,
    time_log_id: i64,
    change: (i64, i64),
    in_create: bool,
) -> Result<(), ReadError> {
    let has_total = schema
        .entities
        .get("Ticket")
        .is_some_and(|ticket| ticket.fields.contains_key("time_logs_sum"));
    if change.0 == change.1 || !has_total {
        return Ok(());
    }
    let others = logged_total(
        schema,
        transaction,
        Target::Ticket(ticket_id),
        Some(time_log_id),
    )?;
    super::event_log::log_attribute_change(
        schema,
        transaction,
        "Ticket",
        ticket_id,
        "time_logs_sum",
        Some("duration"),
        json!(others + change.0),
        json!(others + change.1),
        in_create,
    )?;
    Ok(())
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

/// Add up the durations of a Task's or Ticket's active TimeLogs, except `skipped`.
fn logged_total(
    schema: &Schema,
    transaction: &Transaction<'_>,
    target: Target,
    skipped: Option<i64>,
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
    let (kind, target_id) = match target {
        Target::Task(id) => ("Task", id),
        Target::Ticket(id) => ("Ticket", id),
    };
    Ok(transaction.query_row(
        &format!(
            "SELECT CAST(COALESCE(SUM({}), 0) AS INTEGER) FROM \"TimeLog\" t WHERE {} = '{kind}' AND {} = ?1 AND t.id IS NOT ?2{active}",
            schema::quote(duration),
            schema::quote(type_column),
            schema::quote(id_column)
        ),
        rusqlite::params![target_id, skipped],
        |row| row.get(0),
    )?)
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
    let target = Target::Task(task_id);
    let logged = logged_total(
        schema,
        transaction,
        target,
        partial.map(|partial| partial.time_log),
    )? + partial.map_or(0, |partial| partial.counted(target));
    let estimate = read_integer(task, transaction, task_id, "est_in_mins")?;
    let (versus, percent) = estimate_figures(estimate, logged);
    let after = [versus, percent, Some(logged)];
    store(task, transaction, task_id, after)?;
    if before != after {
        super::write::touch_updated_at(task, transaction, "Task", task_id)?;
    }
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
