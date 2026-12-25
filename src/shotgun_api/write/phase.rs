//! Keep Phase dates valid and destroy the Phases a Project lets go of.
//!
//! A Phase needs both of its dates, and a milestone has only one date, held
//! in both fields. Editing one date of an ordinary Phase drags the other along
//! when they would cross. Projects read their own dates from their Phases
//! (`shotgun_api/derived.rs`), and a Phase taken off its Project's `phases`
//! is gone for good rather than unlinked.

use rusqlite::Transaction;
use serde_json::Value;

use super::fault;
use crate::schema::{self, Entity};
use crate::shotgun_api::{fault as faults, read::ReadError};

/// A Phase's dates and whether it is a milestone.
pub(super) struct PhaseDates {
    start: Option<String>,
    end: Option<String>,
    milestone: bool,
}

/// Read a Phase's stored dates and milestone flag.
pub(super) fn phase_dates(
    entity: &Entity,
    transaction: &Transaction<'_>,
    id: i64,
) -> Result<PhaseDates, ReadError> {
    Ok(transaction.query_row(
        &format!(
            "SELECT {}, {}, COALESCE({}, 0) FROM \"Phase\" WHERE id = ?1",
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

/// Settle a new Phase's dates after its fields were stored.
///
/// A milestone takes its end date, or its start date when it has no end.
/// Faults like the source when a date is missing or the dates are reversed.
pub(super) fn finish_create(
    entity: &Entity,
    transaction: &Transaction<'_>,
    id: i64,
) -> Result<(), ReadError> {
    let mut dates = phase_dates(entity, transaction, id)?;
    if dates.milestone {
        dates.end = dates.end.or(dates.start);
        dates.start = dates.end.clone();
    }
    let problem = match (&dates.start, &dates.end) {
        (None, _) => "start_date is required.",
        (_, None) => "end_date is required.",
        (Some(start), Some(end)) if start > end => "start_date must be before end_date.",
        _ => {
            store(entity, transaction, id, &dates)?;
            return Ok(());
        }
    };
    Err(faults::crud_failure(
        "create",
        6,
        format!("Create failed for [Phase]: Invalid properties for new Phase: {problem}"),
    ))
}

/// Apply an update's date and milestone fields in request order.
///
/// `before` holds the values from before the update. Returns whether the
/// stored dates differ from what the request itself wrote.
pub(super) fn finish_update(
    entity: &Entity,
    transaction: &Transaction<'_>,
    id: i64,
    fields: &[Value],
    mut before: PhaseDates,
) -> Result<bool, ReadError> {
    for entry in fields {
        let date = || {
            entry
                .get("value")
                .and_then(Value::as_str)
                .map(str::to_owned)
        };
        match entry.get("field_name").and_then(Value::as_str) {
            Some("start_date") => {
                before.start = date();
                if before.milestone || before.start > before.end {
                    before.end.clone_from(&before.start);
                }
            }
            Some("end_date") => {
                before.end = date();
                if before.milestone || before.end < before.start {
                    before.start.clone_from(&before.end);
                }
            }
            Some("milestone") => {
                before.milestone = entry.get("value") == Some(&Value::Bool(true));
                if before.milestone {
                    before.start.clone_from(&before.end);
                }
            }
            _ => {}
        }
    }
    store(entity, transaction, id, &before)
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
