//! Keep Phase dates valid and destroy the Phases a Project lets go of.
//!
//! A Phase needs both of its dates, and a milestone has only one date, held
//! in both fields. Editing one date of an ordinary Phase drags the other along
//! when they would cross. Projects read their own dates from their Phases
//! (`shotgun_api/derived.rs`), and a Phase taken off its Project's `phases`
//! is gone for good rather than unlinked.

use rusqlite::Transaction;
use serde_json::{Value, json};

use super::fault;
use crate::schema::{self, Entity, Schema};
use crate::shotgun_api::{fault as faults, read::ReadError};

/// A Phase's dates and whether it is a milestone.
pub(super) struct PhaseDates {
    start: Option<String>,
    end: Option<String>,
    /// `None` until it is first set, which events report.
    milestone: Option<bool>,
}

/// Read a Phase's stored dates and milestone flag.
pub(super) fn phase_dates(
    entity: &Entity,
    transaction: &Transaction<'_>,
    id: i64,
) -> Result<PhaseDates, ReadError> {
    Ok(transaction.query_row(
        &format!(
            "SELECT {}, {}, {} FROM \"Phase\" WHERE id = ?1",
            column(entity, "start_date")?,
            column(entity, "end_date")?,
            column(entity, "milestone")?,
        ),
        [id],
        |row| {
            Ok(PhaseDates {
                start: row.get(0)?,
                end: row.get(1)?,
                milestone: row.get(2)?,
            })
        },
    )?)
}

/// Return the quoted column of one of Phase's scalar fields.
fn column(entity: &Entity, name: &str) -> Result<String, ReadError> {
    entity
        .fields
        .get(name)
        .and_then(|field| field.storage.scalar_column())
        .map(schema::quote)
        .ok_or_else(|| fault(format!("Phase {name} storage is unavailable")))
}

/// One value change made while a Phase's fields were applied in request order.
pub(in crate::shotgun_api) struct Change {
    /// The requested field that caused the change.
    pub(in crate::shotgun_api) cause: &'static str,
    /// The field that changed: `cause` itself or a date it dragged along.
    pub(in crate::shotgun_api) field: &'static str,
    pub(in crate::shotgun_api) old: Value,
    pub(in crate::shotgun_api) new: Value,
}

impl PhaseDates {
    /// Return a new Phase's values from before any field is applied.
    fn unset() -> Self {
        Self {
            start: None,
            end: None,
            milestone: None,
        }
    }

    /// Tell whether the Phase is a milestone.
    fn is_milestone(&self) -> bool {
        self.milestone == Some(true)
    }

    /// Return a field's current value as JSON.
    fn value(&self, field: &str) -> Value {
        match field {
            "start_date" => json!(self.start),
            "end_date" => json!(self.end),
            _ => json!(self.milestone),
        }
    }

    /// Apply a request's date and milestone fields in order, returning each change.
    ///
    /// A milestone's dates always move together. With `keep_order`, a date
    /// that would cross the other drags it along, as in updates; creates
    /// refuse such dates instead.
    fn apply(&mut self, fields: &[Value], keep_order: bool) -> Vec<Change> {
        let mut changes = Vec::new();
        for entry in fields {
            let date = entry
                .get("value")
                .and_then(Value::as_str)
                .map(str::to_owned);
            let name = entry.get("field_name").and_then(Value::as_str);
            let previous =
                ["start_date", "end_date", "milestone"].map(|field| (field, self.value(field)));
            let was_milestone = self.is_milestone();
            let (cause, mut logged) = match name {
                Some("start_date") => {
                    self.start = date;
                    if self.is_milestone() || keep_order && self.start > self.end {
                        self.end.clone_from(&self.start);
                    }
                    ("start_date", ["start_date", "end_date"])
                }
                Some("end_date") => {
                    self.end = date;
                    if self.is_milestone() || keep_order && self.end < self.start {
                        self.start.clone_from(&self.end);
                    }
                    ("end_date", ["end_date", "start_date"])
                }
                Some("milestone") => {
                    self.milestone = entry.get("value").and_then(Value::as_bool);
                    if self.is_milestone() {
                        self.start.clone_from(&self.end);
                    }
                    ("milestone", ["start_date", "milestone"])
                }
                _ => continue,
            };
            // A milestone's other date is set before the one that was sent.
            if was_milestone && cause != "milestone" {
                logged.reverse();
            }
            for field in logged {
                let new = self.value(field);
                if let Some((_, old)) = previous
                    .iter()
                    .find(|(name, old)| *name == field && *old != new)
                {
                    changes.push(Change {
                        cause,
                        field,
                        old: old.clone(),
                        new,
                    });
                }
            }
        }
        changes
    }
}

/// Settle a new Phase's dates after its fields were stored.
///
/// The fields count in request order, so a milestone takes the last date set
/// after it became one, or its end date when both came before. Faults like the
/// source when a date is missing or the dates are reversed. Returns the fields
/// to log, in the order each was first set, with their final values.
pub(super) fn finish_create(
    entity: &Entity,
    transaction: &Transaction<'_>,
    id: i64,
    fields: &[Value],
) -> Result<Vec<Change>, ReadError> {
    let mut dates = PhaseDates::unset();
    let steps = dates.apply(fields, false);
    let problem = match (&dates.start, &dates.end) {
        (None, _) if !dates.is_milestone() => Some("start_date is required."),
        (_, None) => Some("end_date is required."),
        (Some(start), Some(end)) if start > end => Some("start_date must be before end_date."),
        _ => None,
    };
    if let Some(problem) = problem {
        return Err(faults::crud_failure(
            "create",
            6,
            format!("Create failed for [Phase]: Invalid properties for new Phase: {problem}"),
        ));
    }
    store(entity, transaction, id, &dates)?;
    let mut changes: Vec<Change> = Vec::new();
    for change in steps {
        if changes.iter().all(|earlier| earlier.field != change.field) {
            changes.push(Change {
                old: Value::Null,
                new: dates.value(change.field),
                ..change
            });
        }
    }
    Ok(changes)
}

/// Apply an update's date and milestone fields in request order.
///
/// `before` holds the values from before the update. Returns the changes to
/// log and whether the stored dates differ from what the request itself wrote.
pub(super) fn finish_update(
    entity: &Entity,
    transaction: &Transaction<'_>,
    id: i64,
    fields: &[Value],
    mut before: PhaseDates,
) -> Result<(Vec<Change>, bool), ReadError> {
    let changes = before.apply(fields, true);
    let moved = store(entity, transaction, id, &before)?;
    Ok((changes, moved))
}

/// Destroy the Phases that were taken off their Project.
///
/// Every Phase has a Project, so one without was unlinked by this transaction.
/// It stays until the events that name it are logged.
pub(super) fn destroy_unlinked(
    schema: &Schema,
    transaction: &Transaction<'_>,
) -> Result<(), ReadError> {
    let Some((_, project)) = schema
        .entities
        .get("Phase")
        .and_then(|phase| phase.fields.get("project"))
        .and_then(|field| field.storage.entity_columns())
    else {
        return Ok(());
    };
    super::initialize_id_sequence(transaction, "Phase")?;
    transaction.execute(
        &format!(
            "DELETE FROM \"Phase\" WHERE {} IS NULL",
            schema::quote(project)
        ),
        [],
    )?;
    Ok(())
}

/// Store a Phase's two dates and return whether either changed.
fn store(
    entity: &Entity,
    transaction: &Transaction<'_>,
    id: i64,
    dates: &PhaseDates,
) -> Result<bool, ReadError> {
    let (start, end) = (column(entity, "start_date")?, column(entity, "end_date")?);
    Ok(transaction.execute(
        &format!(
            "UPDATE \"Phase\" SET {start} = ?1, {end} = ?2 \
             WHERE id = ?3 AND ({start} IS NOT ?1 OR {end} IS NOT ?2)"
        ),
        (&dates.start, &dates.end, id),
    )? != 0)
}

/// Return the fault for clearing a field every Phase must have.
pub(super) fn required_fault(field_name: &str) -> ReadError {
    faults::crud_failure(
        "update",
        5,
        format!(
            "Update failed for [Phase.{field_name}]: Invalid properties for new Phase: {field_name} is required."
        ),
    )
}
