//! Edit one Task's schedule the way Shotgun's field setters do.
//!
//! Shotgun applies the schedule fields of a request one after another, and each
//! one fully rearranges the Task before the next is applied. [`Plan`] holds a
//! Task's schedule in memory and has one setter per field, so any combination
//! of fields follows from their order:
//!
//! - A non-null `splits` replaces the schedule and hides every other field.
//! - `milestone` comes next; a milestone keeps one date and no duration.
//! - `start_date` and `duration` are applied in the order they were sent, except
//!   that `duration` is ignored when both dates were sent.
//! - `due_date` is applied last.
//!
//! Dependencies are checked after every field as well. Changing the start by
//! hand pins a Task that has upstream Tasks, and each change moves the Tasks
//! that depend on this one before the next field is applied. [`Rules`] says
//! which of these apply, and every step logs its changes in Shotgun's order.
//!
//! A Task that is being created is a [`Draft`], which goes through the same
//! steps in memory and is saved, logged, and followed only now and then.

use chrono::NaiveDate;
use rusqlite::{Transaction, types::Value as SqlValue};
use serde_json::{Map, Value, json};

use super::{Calendar, RecalculateMode, columns, day_number, day_text, fault};
use crate::preferences::SitePreferences;
use crate::schema::{self, Entity, Schema};
use crate::shotgun_api::dependency::{self, Target};
use crate::shotgun_api::event_log::{self, HeldEvent};
use crate::shotgun_api::read::{ReadError, valid_date};

/// The Task fields that this module applies.
const FIELDS: [&str; 5] = ["start_date", "due_date", "duration", "milestone", "splits"];

/// The mark on a request's `milestone` that sets the flag but moves no dates.
pub(in crate::shotgun_api) const MILESTONE_FLAG: &str = "_fake_sg_milestone_flag";

/// One stretch of work of a split Task, as whole day numbers.
#[derive(Clone, PartialEq)]
struct Segment {
    start: i64,
    end: i64,
    /// The stored object, which keeps any other keys the client sent.
    json: Map<String, Value>,
}

/// One Task's schedule.
#[derive(Clone, PartialEq)]
pub(in crate::shotgun_api) struct Plan {
    start: Option<i64>,
    due: Option<i64>,
    duration: Option<i64>,
    milestone: Option<bool>,
    splits: Option<Vec<Segment>>,
    /// Alternating working-day counts of the segments and the gaps between them.
    /// Shotgun keeps these when a milestone drops its splits.
    counts: Option<Vec<i64>>,
    /// Whether the Task ignores where its dependencies would place it.
    pinned: Option<bool>,
    /// Whether a pinned Task starts before its dependencies allow.
    /// A pinned Task without a start has no answer.
    violation: Option<bool>,
    /// The start its dependencies give it (`inventory_date`).
    inventory: Option<i64>,
}

/// The optional columns that record what a Task's dependencies did to it.
const DEPENDENCY_FIELDS: [&str; 3] = ["pinned", "dependency_violation", "inventory_date"];

/// Locate the optional columns that hold a Task's splits and their day counts.
fn split_columns(entity: &Entity) -> Option<[String; 2]> {
    Some([
        scalar_column(entity, "splits")?,
        scalar_column(entity, "split_durations")?,
    ])
}

/// Return the quoted column of a field, when the schema stores it.
fn scalar_column(entity: &Entity, name: &str) -> Option<String> {
    let column = entity.fields.get(name)?.storage.scalar_column()?;
    Some(schema::quote(column))
}

/// Report a rejected Task split under the field whose change caused it.
fn split_fault(field: &str, detail: impl std::fmt::Display) -> ReadError {
    crate::shotgun_api::fault::crud_failure(
        "update",
        5,
        format!("Update failed for [Task.{field}]: {detail}"),
    )
}

/// Read a segment's date from any of the common forms Ruby's `Date.parse` takes.
///
/// A time after the date is ignored, so the datetimes that `shotgun_api3` sends
/// for Python `datetime` values work too.
fn segment_date(text: &str) -> Option<String> {
    const FORMATS: [&str; 6] = [
        "%Y-%m-%d",
        "%Y/%m/%d",
        "%Y%m%d",
        "%B %d %Y",
        "%B %d, %Y",
        "%d %B %Y",
    ];
    FORMATS.iter().find_map(|format| {
        let (date, rest) = NaiveDate::parse_and_remainder(text.trim(), format).ok()?;
        let date = date.format("%Y-%m-%d").to_string();
        (!rest.starts_with(|next: char| next.is_ascii_digit()) && valid_date(&date)).then_some(date)
    })
}

impl Plan {
    /// Read a Task's stored schedule, or `None` when the schema has no schedule fields.
    pub(in crate::shotgun_api) fn load(
        entity: &Entity,
        transaction: &Transaction<'_>,
        id: i64,
    ) -> Result<Option<Self>, ReadError> {
        let Some(names) = columns(entity) else {
            return Ok(None);
        };
        let [splits, counts] =
            split_columns(entity).unwrap_or_else(|| ["NULL".to_owned(), "NULL".to_owned()]);
        type Row = (
            Option<String>,
            Option<String>,
            Option<i64>,
            Option<bool>,
            Option<String>,
            Option<String>,
            Option<bool>,
            Option<bool>,
            Option<String>,
        );
        let links = DEPENDENCY_FIELDS
            .map(|name| scalar_column(entity, name).unwrap_or_else(|| "NULL".to_owned()));
        let row: Row = transaction.query_row(
            &format!(
                "SELECT {}, {splits}, {counts}, {} FROM \"Task\" WHERE id = ?1",
                names.map(schema::quote).join(", "),
                links.join(", ")
            ),
            [id],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                    row.get(6)?,
                    row.get(7)?,
                    row.get(8)?,
                ))
            },
        )?;
        let (start, due, duration, milestone, splits, counts, pinned, violation, inventory) = row;
        let day =
            |date: Option<String>| date.map(|date| day_number(transaction, &date)).transpose();
        let internal = |error| ReadError::Internal(Box::new(error));
        let splits = splits
            .map(|text| serde_json::from_str::<Vec<Map<String, Value>>>(&text))
            .transpose()
            .map_err(internal)?
            .map(|segments| {
                segments
                    .into_iter()
                    .map(|json| {
                        let date = |key| {
                            let text = json.get(key).and_then(Value::as_str);
                            day_number(
                                transaction,
                                text.ok_or_else(|| fault("Invalid stored Task splits"))?,
                            )
                        };
                        Ok(Segment {
                            start: date("start")?,
                            end: date("end")?,
                            json,
                        })
                    })
                    .collect::<Result<Vec<_>, ReadError>>()
            })
            .transpose()?;
        let counts = counts
            .map(|text| serde_json::from_str::<Vec<i64>>(&text))
            .transpose()
            .map_err(internal)?;
        if splits.is_some()
            && counts.as_ref().is_none_or(|counts| {
                counts.len() < 3 || counts.len() % 2 == 0 || counts.iter().any(|count| *count < 0)
            })
        {
            return Err(fault("Invalid stored Task split durations"));
        }
        Ok(Some(Self {
            start: day(start)?,
            due: day(due)?,
            duration,
            milestone,
            splits,
            counts,
            pinned,
            violation,
            inventory: day(inventory)?,
        }))
    }

    /// The Task's start and due days, when it has both.
    pub(super) fn span(&self) -> Option<(i64, i64)> {
        self.start.zip(self.due)
    }

    /// The Task's start day, due day, and duration.
    pub(in crate::shotgun_api) fn dates_and_duration(
        &self,
    ) -> (Option<i64>, Option<i64>, Option<i64>) {
        (self.start, self.due, self.duration)
    }

    /// Whether a change from `before` moves the Tasks that depend on this one.
    ///
    /// A new start or new segments alone don't, whatever end of the Task the
    /// dependencies use.
    pub(super) fn moves_followers(&self, before: &Self) -> bool {
        let ends = |plan: &Self| (plan.due, plan.duration, plan.milestone.unwrap_or(false));
        ends(self) != ends(before)
    }

    /// Tell whether a due date can be worked out from this schedule.
    ///
    /// The segments of a split Task are enough without a duration.
    pub(in crate::shotgun_api) fn has_working_time(&self) -> bool {
        self.duration.is_some() || self.splits.is_some()
    }

    /// Whether calendar changes may lay the Task out again.
    pub(super) fn is_scheduled(&self) -> bool {
        self.start.is_some() && self.duration.is_some() && self.milestone != Some(true)
    }

    /// Store what changed since `before`, the copy this schedule was edited from.
    ///
    /// Like Shotgun, this leaves the other columns alone, which matters when the
    /// Task was moved after `before` was read (see [`super::follow_calendar`]).
    fn store(&self, before: &Self, place: Place<'_, '_>) -> Result<(), ReadError> {
        let (entity, transaction) = (place.entity, place.transaction);
        let Some(names) = columns(entity) else {
            return Ok(());
        };
        let [start, due, duration, milestone] = names.map(schema::quote);
        let date = |day: Option<i64>| -> Result<SqlValue, ReadError> {
            Ok(match day {
                Some(day) => SqlValue::Text(day_text(transaction, day)?),
                None => SqlValue::Null,
            })
        };
        let text = |value: Option<String>| value.map_or(SqlValue::Null, SqlValue::Text);
        let flag = |on: Option<bool>| on.map_or(SqlValue::Null, |on| SqlValue::Integer(on.into()));
        let mut values: Vec<(String, SqlValue)> = Vec::new();
        if self.start != before.start {
            values.push((start, date(self.start)?));
        }
        if self.due != before.due {
            values.push((due, date(self.due)?));
        }
        if self.duration != before.duration {
            let minutes = self.duration.map_or(SqlValue::Null, SqlValue::Integer);
            values.push((duration, minutes));
        }
        if self.milestone != before.milestone {
            values.push((milestone, flag(self.milestone)));
        }
        if let Some([splits, counts]) = split_columns(entity) {
            if self.splits != before.splits {
                let segments = self
                    .splits
                    .as_ref()
                    .map(|segments| json!(segments.iter().map(|s| &s.json).collect::<Vec<_>>()));
                values.push((splits, text(segments.map(|value| value.to_string()))));
            }
            if self.counts != before.counts {
                let days = self.counts.as_ref().map(|days| json!(days).to_string());
                values.push((counts, text(days)));
            }
        } else if self.splits.is_some() {
            return Err(fault("Task split storage is unavailable"));
        }
        for (name, changed, value) in [
            ("pinned", self.pinned != before.pinned, flag(self.pinned)),
            (
                "dependency_violation",
                self.violation != before.violation,
                flag(self.violation),
            ),
            (
                "inventory_date",
                self.inventory != before.inventory,
                date(self.inventory)?,
            ),
        ] {
            if changed {
                values.extend(scalar_column(entity, name).map(|column| (column, value)));
            }
        }
        if values.is_empty() {
            return Ok(());
        }
        let assignments = values
            .iter()
            .enumerate()
            .map(|(index, (name, _))| format!("{name} = ?{}", index + 2))
            .collect::<Vec<_>>()
            .join(", ");
        let bound = std::iter::once(SqlValue::Integer(place.id))
            .chain(values.into_iter().map(|(_, value)| value));
        transaction.execute(
            &format!("UPDATE \"Task\" SET {assignments} WHERE id = ?1"),
            rusqlite::params_from_iter(bound),
        )?;
        Ok(())
    }

    /// Return one field as the API shows it, for the event log.
    fn value(&self, transaction: &Transaction<'_>, field: &str) -> Result<Value, ReadError> {
        let date = |day: Option<i64>| -> Result<Value, ReadError> {
            Ok(json!(
                day.map(|day| day_text(transaction, day)).transpose()?
            ))
        };
        let segments =
            |splits: &Vec<Segment>| json!(splits.iter().map(|s| &s.json).collect::<Vec<_>>());
        match field {
            "start_date" => date(self.start),
            "due_date" => date(self.due),
            "inventory_date" => date(self.inventory),
            "duration" => Ok(json!(self.duration)),
            "milestone" => Ok(json!(self.milestone.unwrap_or(false))),
            "pinned" => Ok(json!(self.pinned.unwrap_or(false))),
            "dependency_violation" => Ok(json!(self.violation)),
            "splits" => Ok(self.splits.as_ref().map_or(Value::Null, segments)),
            _ => Ok(json!(self.counts)),
        }
    }

    /// Tell whether one field differs from an earlier schedule.
    fn differs(&self, before: &Self, field: &str) -> bool {
        match field {
            "start_date" => self.start != before.start,
            "due_date" => self.due != before.due,
            "inventory_date" => self.inventory != before.inventory,
            "duration" => self.duration != before.duration,
            "milestone" => self.milestone != before.milestone,
            "pinned" => self.pinned != before.pinned,
            "dependency_violation" => self.violation != before.violation,
            "splits" => self.splits != before.splits,
            _ => self.counts != before.counts,
        }
    }

    /// Log the listed fields' changes from an earlier schedule, in order.
    ///
    /// A field is logged even if it is the same again.
    fn log_changes(
        &self,
        place: Place<'_, '_>,
        before: &Self,
        order: &[&str],
    ) -> Result<(), ReadError> {
        for field in order {
            let (old, new) = (
                before.value(place.transaction, field)?,
                self.value(place.transaction, field)?,
            );
            let kind = place
                .entity
                .fields
                .get(*field)
                .and_then(|field| event_log::field_data_type_name(&field.data_type));
            event_log::log_attribute_change_with(
                place.schema,
                place.transaction,
                "Task",
                place.id,
                field,
                kind,
                old,
                new,
                event_log::is_creating(),
                true,
            )?;
        }
        Ok(())
    }
}

/// Changes to a Task that are stored but not logged yet.
///
/// A Task that is laid out again and then placed by its dependencies is saved
/// once on Shotgun, so each field is logged once, with what became of it, even
/// if that is what it was before.
pub(in crate::shotgun_api) struct Unlogged {
    before: Plan,
    /// The changed fields, in the order in which they first changed.
    order: Vec<&'static str>,
}

impl Unlogged {
    /// Whether the changes Shotgun noticed make the Tasks that depend on this one follow.
    pub(in crate::shotgun_api) fn moves_followers(&self, after: &Plan) -> bool {
        after.moves_followers(&self.before)
    }

    /// Start collecting the changes to a Task.
    fn new(before: Plan) -> Self {
        Self {
            before,
            order: Vec::new(),
        }
    }

    /// Add the listed fields that one step changed, and any it wrote `again`.
    fn add(
        &mut self,
        before: &Plan,
        after: &Plan,
        order: &[&'static str],
        again: Option<&'static str>,
    ) {
        for field in order {
            if !self.order.contains(field) && (after.differs(before, field) || again == Some(field))
            {
                self.order.push(field);
            }
        }
    }

    /// Log the collected changes to a Task that is not changing any further.
    pub(in crate::shotgun_api) fn log(
        self,
        place: Place<'_, '_>,
        plan: &Plan,
    ) -> Result<(), ReadError> {
        // Shotgun drops the day counts of a Task that is no longer split quietly.
        let order: Vec<_> = self
            .order
            .iter()
            .copied()
            .filter(|field| *field != "split_durations" || plan.counts.is_some())
            .collect();
        plan.log_changes(place, &self.before, &order)
    }
}

/// Which Task is being edited, and where it is stored.
#[derive(Clone, Copy)]
pub(in crate::shotgun_api) struct Place<'a, 'b> {
    pub(in crate::shotgun_api) schema: &'a Schema,
    pub(in crate::shotgun_api) entity: &'a Entity,
    pub(in crate::shotgun_api) transaction: &'a Transaction<'b>,
    pub(in crate::shotgun_api) id: i64,
}

/// What else happens when a schedule field changes.
#[derive(Clone, Copy, Default)]
struct Rules {
    /// A new start date pins the Task, because it has upstream Tasks.
    pins: bool,
    /// The start comes from the Task's dependencies, so it can't break them.
    placed: bool,
    /// The Tasks that depend on this one follow each change.
    follow: bool,
    /// Each change is logged as it happens.
    log: bool,
    /// Changes are only collected, for a Task that is saved later.
    draft: bool,
}

/// The order in which Shotgun logs what one field's change altered.
fn log_order(field: &str, plan: &Plan) -> &'static [&'static str] {
    let milestone = plan.milestone == Some(true);
    match field {
        "start_date" if plan.splits.is_some() || milestone => &[
            "due_date",
            "splits",
            "duration",
            "split_durations",
            "pinned",
            "inventory_date",
            "dependency_violation",
            "start_date",
        ],
        "start_date" => &[
            "duration",
            "due_date",
            "splits",
            "split_durations",
            "pinned",
            "inventory_date",
            "dependency_violation",
            "start_date",
        ],
        "due_date" if milestone => &["start_date", "duration", "due_date"],
        "due_date" => &[
            "splits",
            "duration",
            "split_durations",
            "start_date",
            "due_date",
        ],
        "duration" => &[
            "splits",
            "split_durations",
            "due_date",
            "start_date",
            "duration",
        ],
        "splits" if plan.splits.is_none() => &["splits", "duration", "due_date"],
        "splits" => &[
            "start_date",
            "due_date",
            "splits",
            "duration",
            "split_durations",
            "milestone",
        ],
        _ => &["start_date", "due_date", "splits", "duration", "milestone"],
    }
}

/// A Task's schedule being edited, with its working calendar.
struct Editor<'a, 'b> {
    place: Place<'a, 'b>,
    plan: Plan,
    calendar: Option<Calendar>,
    rules: Rules,
    /// The field to blame when a split can't be laid out.
    field: &'static str,
    /// Whether segments were stored, even the same ones.
    ///
    /// Shotgun always counts that as a change to the Task's `updated_at`.
    split: bool,
    /// Earlier changes to log along with the first field that is set.
    unlogged: Option<Unlogged>,
}

impl<'a, 'b> Editor<'a, 'b> {
    /// Start editing a Task.
    fn new(place: Place<'a, 'b>, plan: Plan, rules: Rules) -> Self {
        Self {
            place,
            plan,
            calendar: None,
            rules,
            field: "splits",
            split: false,
            unlogged: None,
        }
    }

    /// Run one field's setter, then store it and apply the dependency rules.
    ///
    /// `value` is the date the field was set to, for the date fields.
    fn set(
        &mut self,
        field: &'static str,
        value: Option<i64>,
        change: impl FnOnce(&mut Self) -> Result<(), ReadError>,
    ) -> Result<(), ReadError> {
        self.field = field;
        let before = self.plan.clone();
        let earlier = std::mem::take(&mut self.split);
        change(self)?;
        // Segments that are laid out count as changed even if none of them moved,
        // and so does the start of a milestone that is given a due date.
        let again = if self.split && self.plan.splits.is_some() {
            Some("splits")
        } else if field == "due_date" && self.plan.milestone == Some(true) {
            Some("start_date")
        } else {
            None
        };
        self.split |= earlier;
        if self.rules.placed {
            self.plan.violation = Some(false);
        } else if self.rules.pins && field == "start_date" {
            self.pin(value)?;
        }
        let place = self.place;
        if self.rules.log || self.rules.draft {
            let mut unlogged = self
                .unlogged
                .take()
                .unwrap_or_else(|| Unlogged::new(before.clone()));
            unlogged.add(&before, &self.plan, log_order(field, &self.plan), again);
            self.unlogged = Some(unlogged);
        }
        if self.rules.draft {
            return Ok(());
        }
        self.plan.store(&before, place)?;
        if let Some(unlogged) = self.unlogged.take() {
            unlogged.log(place, &self.plan)?;
        }
        if self.rules.follow && self.plan.moves_followers(&before) {
            dependency::cascade(place.schema, place.transaction, place.id, Some(&self.plan))
                .map_err(|error| rename_fault(error, &format!("Task.{field}")))?;
        }
        Ok(())
    }

    /// Pin a Task whose start was set by hand, unless it is where it belongs.
    fn pin(&mut self, start: Option<i64>) -> Result<(), ReadError> {
        // Shotgun compares with the date from before the pin, which may be missing.
        self.plan.violation = start
            .zip(self.plan.inventory)
            .map(|(start, inventory)| start < inventory);
        if start == self.plan.inventory {
            return Ok(());
        }
        self.plan.pinned = Some(true);
        match dependency::target(self.place, self.plan.start, self.plan.duration, None)? {
            Target::Unknown => {}
            Target::Nowhere => self.plan.inventory = None,
            Target::Day(day) => self.plan.inventory = Some(day),
        }
        Ok(())
    }

    /// Return the Task's calendar, loading it when a calculation first needs it.
    fn calendar(&mut self) -> Result<&Calendar, ReadError> {
        if self.calendar.is_none() {
            let place = self.place;
            self.calendar = Some(Calendar::load(place.schema, place.transaction, place.id)?);
        }
        self.calendar
            .as_ref()
            .ok_or_else(|| fault("Task calendar could not be loaded"))
    }

    /// Count the working days between two days in either order, inclusively.
    fn count(&mut self, start: i64, end: i64) -> Result<i64, ReadError> {
        let calendar = self.calendar()?;
        Ok(calendar.duration(start.min(end), start.max(end))? / calendar.minutes_per_day)
    }

    /// Return the working minutes from one day to another, inclusively.
    fn minutes(&mut self, start: i64, end: i64) -> Result<i64, ReadError> {
        self.calendar()?.duration(start, end)
    }

    /// Find the day that holds the last minute of a duration counted from `day`.
    fn shift(&mut self, day: i64, minutes: i64, direction: i64) -> Result<i64, ReadError> {
        if minutes <= 0 {
            return Ok(day);
        }
        self.calendar()?.shift(day, minutes, direction)
    }

    /// Find the day that holds the `days`-th working day counted from `day`.
    ///
    /// Segments and gaps use this, which looks further ahead than `shift`.
    fn shift_days(&mut self, day: i64, days: i64) -> Result<i64, ReadError> {
        if days <= 0 {
            return Ok(day);
        }
        self.calendar()?.walk(day - 1, days, 1)
    }

    /// Round a duration up to whole working days.
    fn days(&mut self, minutes: i64) -> Result<i64, ReadError> {
        let day = self.calendar()?.minutes_per_day;
        Ok(if minutes <= 0 {
            0
        } else {
            minutes / day + i64::from(minutes % day != 0)
        })
    }

    /// Apply a request's schedule fields.
    fn update(&mut self, edits: &[(&str, &Value)]) -> Result<(), ReadError> {
        let supplied = |name: &str| edits.iter().find(|edit| edit.0 == name).map(|edit| edit.1);
        let transaction = self.place.transaction;
        let date = |value: &Value| {
            value
                .as_str()
                .map(|date| day_number(transaction, date))
                .transpose()
        };
        let start = supplied("start_date").map(date).transpose()?;
        let due = supplied("due_date").map(date).transpose()?;
        let milestone = *self.plan.milestone.get_or_insert(false);
        match supplied("splits") {
            Some(Value::Null) if !milestone => self.set("splits", None, Self::clear_splits)?,
            None | Some(Value::Null) => {}
            Some(_) if milestone => return Ok(()),
            Some(value) => return self.set("splits", None, |task| task.set_splits(value)),
        }
        if supplied(MILESTONE_FLAG).is_some() {
            return self.set("milestone", None, |task| {
                task.plan.milestone = Some(true);
                Ok(())
            });
        }
        let wanted = supplied("milestone").map(|value| value.as_bool() == Some(true));
        if wanted.unwrap_or(milestone) {
            if wanted == Some(true)
                && let (Some(start), Some(due)) = (start, due)
                && start != due
            {
                return Err(milestone_dates_fault());
            }
            if wanted.is_some() {
                let day = self.plan.due.or(self.plan.start);
                self.set("milestone", day, |task| {
                    task.plan.milestone = Some(true);
                    task.plan.splits = None;
                    task.set_single_day(day)
                })?;
            } else if self.plan.duration.is_none()
                && supplied("duration").is_some_and(|value| !value.is_null())
            {
                // Only a flag set alone leaves a milestone without a duration.
                return Err(self.refuse_duration());
            }
            // A new milestone's dates are the same, so Shotgun only sets one of them.
            let start = start.filter(|_| wanted != Some(true) || due.is_none());
            for (field, day) in [("start_date", start), ("due_date", due)] {
                if let Some(day) = day {
                    self.set(field, day, |task| task.set_single_day(day))?;
                }
            }
            return Ok(());
        }
        if wanted.is_some() {
            self.set("milestone", None, |task| {
                task.plan.milestone = Some(false);
                Ok(())
            })?;
        }
        for (name, value) in edits {
            match *name {
                "start_date" => {
                    let day = start.flatten();
                    self.set("start_date", day, |task| task.set_start(day))?;
                }
                "duration" if start.is_none() || due.is_none() => {
                    let minutes = value
                        .as_i64()
                        .or_else(|| value.as_f64().map(|number| number as i64));
                    self.set("duration", None, |task| task.set_duration(minutes))?;
                }
                _ => {}
            }
        }
        if let Some(due) = due {
            self.set("due_date", due, |task| task.set_due(due))?;
        }
        Ok(())
    }

    /// Give a milestone its one date.
    fn set_single_day(&mut self, day: Option<i64>) -> Result<(), ReadError> {
        self.plan.start = day;
        self.plan.due = day;
        self.plan.duration = Some(0);
        Ok(())
    }

    /// Refuse a duration for a milestone that has none, which Shotgun can't set.
    fn refuse_duration(&self) -> ReadError {
        let title = "Update failed for [Task.duration]: Value is not legal.".to_owned();
        if self.rules.draft {
            crate::shotgun_api::fault::crud_failure_with_uuid(
                "create",
                6,
                format!("Invalid field value, update failed [5 - {title}]"),
            )
        } else {
            crate::shotgun_api::fault::crud_failure("update", 5, title)
        }
    }

    /// Set the start date, moving the due date or measuring the duration.
    fn set_start(&mut self, value: Option<i64>) -> Result<(), ReadError> {
        let split = self.plan.splits.is_some();
        let Some(start) = value else {
            if split {
                self.plan.duration = self.measured_minutes()?;
                self.drop_splits();
            }
            self.plan.start = None;
            return Ok(());
        };
        if split {
            let counts = self.measure()?;
            return self.lay_out(start, &counts, None, true);
        }
        self.plan.start = Some(start);
        if let Some(duration) = self.plan.duration {
            self.plan.due = Some(self.shift(start, duration, 1)?);
        } else if let Some(due) = self.plan.due {
            if start > due {
                self.plan.due = Some(start);
                self.plan.duration = Some(0);
            } else {
                self.plan.duration = Some(self.minutes(start, due)?);
            }
        }
        Ok(())
    }

    /// Set the due date, measuring the duration or moving a later start back.
    fn set_due(&mut self, value: Option<i64>) -> Result<(), ReadError> {
        let Some(due) = value else {
            if self.plan.splits.is_some() {
                self.drop_splits();
            }
            self.plan.due = None;
            return Ok(());
        };
        if let Some(segments) = self.plan.splits.clone() {
            let last = segments.len() - 1;
            let mut kept = Vec::new();
            for (index, mut segment) in segments.into_iter().enumerate() {
                if due < segment.start {
                    if index == 0 {
                        break;
                    }
                    segment.start = due;
                    segment.json.insert("start".to_owned(), self.text(due)?);
                }
                let ends = due <= segment.end || index == last;
                if ends {
                    segment.end = due;
                    segment.json.insert("end".to_owned(), self.text(due)?);
                }
                kept.push(segment);
                if ends {
                    break;
                }
            }
            if kept.len() > 1 {
                return self.keep(kept, true);
            }
            self.drop_splits();
            // The start stays, even when the Task now ends before it.
            let start = self.plan.start.unwrap_or(due);
            self.plan.due = Some(due);
            self.plan.duration = Some(self.minutes(start.min(due), start.max(due))?);
            return Ok(());
        }
        self.plan.due = Some(due);
        match (self.plan.start, self.plan.duration) {
            (Some(start), _) if due >= start => {
                self.plan.duration = Some(self.minutes(start, due)?);
            }
            (_, Some(duration)) => self.plan.start = Some(self.shift(due, duration, -1)?),
            (Some(_), None) => {
                self.plan.start = Some(due);
                self.plan.duration = Some(0);
            }
            (None, None) => {}
        }
        Ok(())
    }

    /// Set the duration, moving the due date, or the start of a Task without one.
    fn set_duration(&mut self, value: Option<i64>) -> Result<(), ReadError> {
        if self.plan.splits.is_some()
            && let Some(minutes) = value
        {
            let mut counts = self.measure()?;
            let worked = worked_days(&counts);
            let before = match self.plan.duration {
                Some(duration) => duration,
                None => worked.saturating_mul(self.calendar()?.minutes_per_day),
            };
            // The last segment of a longer Task gains the difference, rounded
            // up to whole days. Otherwise the Task loses its last working days,
            // and its splits when they all fit in the first segment.
            let limit = if minutes > before {
                let gained = self.days(minutes - before)?;
                if let Some(last) = counts.last_mut() {
                    *last += gained;
                }
                None
            } else {
                Some(self.days(minutes)?)
            };
            if limit.is_none_or(|days| days > counts[0])
                && let Some(start) = self.plan.start
            {
                self.lay_out(start, &counts, limit, false)?;
                self.plan.duration = value;
                return Ok(());
            }
            self.drop_splits();
        }
        if self.plan.splits.is_some() {
            self.plan.counts = Some(self.measure()?);
            self.split = true;
        }
        self.plan.duration = value;
        if let Some(minutes) = value {
            if let Some(start) = self.plan.start {
                self.plan.due = Some(self.shift(start, minutes, 1)?);
            } else if let Some(due) = self.plan.due {
                self.plan.start = Some(self.shift(due, minutes, -1)?);
            }
        }
        Ok(())
    }

    /// Replace the splits with the segments of a request.
    fn set_splits(&mut self, value: &Value) -> Result<(), ReadError> {
        let segments = match value {
            Value::Array(values) => values.as_slice(),
            Value::Object(object) if object.is_empty() => &[],
            Value::Object(_) => {
                return Err(self.reject("no implicit conversion of String into Integer"));
            }
            _ => {
                return Err(ReadError::Fault(format!(
                    "API update() Task.splits expected [Hash,\n ActiveSupport::HashWithIndifferentAccess,\n ActionDispatch::Http::Parameters,\n ActionDispatch::Http::ParamsHashWithIndifferentAccess,\n Array,\n NilClass] data type(s) but got {}:\n{}",
                    crate::shotgun_api::write::ruby_class(value),
                    crate::shotgun_api::read::ruby_value(value)
                )));
            }
        };
        if segments.len() < 2 {
            return self.clear_splits();
        }
        let mut parsed: Vec<Segment> = Vec::new();
        for value in segments {
            let mut json = match value {
                Value::Object(object) => object.clone(),
                Value::String(_) => Map::new(),
                Value::Null => return Err(self.reject("undefined method '[]' for nil")),
                _ => return Err(self.reject("no implicit conversion of String into Integer")),
            };
            let mut date = |key: &str, missing: &str| {
                if json.get(key).is_some_and(Value::is_i64) {
                    return Err(self.reject("undefined method 'ajd' for an instance of Integer"));
                }
                let text = json.get(key).and_then(Value::as_str);
                let text = text.ok_or_else(|| self.reject(missing))?;
                let date = segment_date(text).ok_or_else(|| self.reject("invalid date"))?;
                let day = day_number(self.place.transaction, &date)?;
                json.insert(key.to_owned(), Value::String(date));
                Ok::<_, ReadError>(day)
            };
            let start = date("start", "undefined method '<' for nil")?;
            let end = date("end", "comparison of Date with nil failed")?;
            let segment = Segment { start, end, json };
            self.check(parsed.len(), &segment, parsed.last().map(|s| s.end))?;
            parsed.push(segment);
        }
        self.keep(parsed, false)?;
        self.plan.milestone = Some(false);
        Ok(())
    }

    /// Remove the splits, placing the due date a full duration after the start.
    ///
    /// The duration becomes the working days the segments had.
    fn clear_splits(&mut self) -> Result<(), ReadError> {
        if self.plan.splits.is_some() {
            self.plan.duration = self.measured_minutes()?;
            self.drop_splits();
        }
        if let (Some(start), Some(_), Some(duration)) =
            (self.plan.start, self.plan.due, self.plan.duration)
        {
            self.plan.due = Some(self.shift(start, duration, 1)?);
        }
        Ok(())
    }

    /// Forget the splits without changing anything else.
    fn drop_splits(&mut self) {
        self.plan.splits = None;
        self.plan.counts = None;
    }

    /// Count the working days of the segments, and of the gaps between them.
    ///
    /// Edits use these rather than the stored counts, which are out of date
    /// when the calendar changed without laying the Task out again.
    fn measure(&mut self) -> Result<Vec<i64>, ReadError> {
        let spans: Vec<_> = self
            .plan
            .splits
            .iter()
            .flatten()
            .map(|segment| (segment.start, segment.end))
            .collect();
        let mut counts = Vec::new();
        let mut previous = None;
        for (start, end) in spans {
            if let Some(previous) = previous {
                counts.push(self.count(previous + 1, start - 1)?);
            }
            counts.push(self.count(start, end)?);
            previous = Some(end);
        }
        if counts.is_empty() {
            counts.push(0);
        }
        Ok(counts)
    }

    /// Return the working minutes of all segments together.
    fn measured_minutes(&mut self) -> Result<Option<i64>, ReadError> {
        let worked = worked_days(&self.measure()?);
        Ok(worked.checked_mul(self.calendar()?.minutes_per_day))
    }

    /// Return a day as a JSON date.
    fn text(&self, day: i64) -> Result<Value, ReadError> {
        Ok(Value::String(day_text(self.place.transaction, day)?))
    }

    /// Return the fault for a split that can't be stored.
    fn reject(&self, detail: impl std::fmt::Display) -> ReadError {
        split_fault(self.field, detail)
    }

    /// Refuse a segment that is reversed, has no working days, or touches the previous one.
    fn check(
        &mut self,
        index: usize,
        segment: &Segment,
        previous: Option<i64>,
    ) -> Result<(), ReadError> {
        let (number, id) = (index + 1, self.place.id);
        if segment.end < segment.start {
            return Err(self.reject(format!(
                "The end date in split date segment {number} is earlier than it's start date. Task: {id}"
            )));
        }
        if self.count(segment.start, segment.end)? == 0
            && !SitePreferences::load(self.place.transaction)?
                .enable_task_splits_with_zero_duration()
        {
            return Err(self.reject(format!(
                "The split date segment {number} has 0 working days. Task: {id}"
            )));
        }
        match previous {
            Some(end) if segment.start <= end => Err(self.reject(format!(
                "The start date in split segment {number} comes before the end date of the previous segment. Task: {id}"
            ))),
            Some(end) if segment.start == end + 1 => Err(self.reject(format!(
                "The start date in split segment {number} is only one calendar day away from  the end date of the previous segment. There must be calendar days between split segments.  Task: {id}"
            ))),
            _ => Ok(()),
        }
    }

    /// Lay the segments out again from working-day counts.
    ///
    /// `days` limits the working days in all segments together. A segment
    /// without any ends the day before it starts. Only a move checks the new
    /// segments.
    fn lay_out(
        &mut self,
        start: i64,
        counts: &[i64],
        days: Option<i64>,
        check: bool,
    ) -> Result<(), ReadError> {
        let mut segments = Vec::new();
        let (mut start, mut left) = (start, days);
        for (index, count) in counts.iter().enumerate().step_by(2) {
            let worked = left.map_or(*count, |left| left.min(*count));
            let end = match worked {
                1.. => self.shift_days(start, worked)?,
                _ => start - 1,
            };
            let mut json = Map::new();
            json.insert("start".to_owned(), self.text(start)?);
            json.insert("end".to_owned(), self.text(end)?);
            segments.push(Segment { start, end, json });
            if let Some(left) = &mut left {
                *left -= worked;
                if *left <= 0 {
                    break;
                }
            }
            // The next segment starts the calendar day after the gap's last
            // working day, even when that day is not a working day.
            start = match counts.get(index + 1) {
                Some(gap) if *gap > 0 => self.shift_days(end + 1, *gap)? + 1,
                _ => end + 1,
            };
        }
        self.keep(segments, check)
    }

    /// Store segments and take the dates and duration from them.
    fn keep(&mut self, segments: Vec<Segment>, check: bool) -> Result<(), ReadError> {
        if check {
            let mut previous = None;
            for (index, segment) in segments.iter().enumerate() {
                self.check(index, segment, previous)?;
                previous = Some(segment.end);
            }
        }
        self.plan.start = segments.first().map(|segment| segment.start);
        self.plan.due = segments.last().map(|segment| segment.end);
        self.plan.splits = Some(segments);
        self.split = true;
        let counts = self.measure()?;
        self.plan.duration = worked_days(&counts).checked_mul(self.calendar()?.minutes_per_day);
        self.plan.counts = Some(counts);
        Ok(())
    }

    /// Lay the Task out again from its start after its calendar changed.
    ///
    /// Segments keep the working days they had in the old calendar.
    fn reflow(&mut self) -> Result<(), ReadError> {
        let Some(start) = self.plan.start else {
            return Ok(());
        };
        if self.plan.milestone == Some(true) {
            return Ok(());
        }
        match (&self.plan.splits, self.plan.counts.clone()) {
            (Some(_), Some(counts)) => self.lay_out(start, &counts, None, true),
            _ => self.set_start(Some(start)),
        }
    }

    /// Measure the Task again after its calendar changed, keeping its dates.
    ///
    /// A segment that lost all its working days disappears, and segments whose
    /// gap lost all its working days become one. Shotgun does this for only the
    /// first such segment or gap, so another one makes the split impossible.
    fn remeasure(&mut self) -> Result<(), ReadError> {
        if self.plan.milestone == Some(true) {
            return Ok(());
        }
        let Some(mut segments) = self.plan.splits.clone() else {
            if let Some((start, due)) = self.plan.span()
                && due >= start
            {
                self.plan.duration = Some(self.minutes(start, due)?);
            }
            return Ok(());
        };
        // Even entries count segments, and odd ones the gaps after them.
        let counts = self.measure()?;
        let Some(empty) = counts.iter().position(|count| *count == 0) else {
            return self.keep(segments, false);
        };
        let removed = segments.remove(empty.div_ceil(2));
        if empty % 2 == 1 {
            segments[empty / 2].end = removed.end;
        }
        let start = segments.first().map(|segment| segment.start);
        let split = segments.len() > 1;
        self.plan.splits = Some(segments);
        match start {
            Some(start) if split => {
                let counts = self.measure()?;
                self.lay_out(start, &counts, None, true)
            }
            _ => self.clear_splits(),
        }
    }
}

/// Add up the working days of the segments, leaving out the gaps.
fn worked_days(counts: &[i64]) -> i64 {
    counts.iter().step_by(2).sum()
}

/// Rearrange one Task after its calendar changed.
///
/// Returns its new schedule, whether that counts as a change to the Task, and
/// what is left to log. This leaves its dependencies to the caller, which
/// checks them once the Task has its new dates. `people` tells that the Task
/// changed hands rather than its calendar, which also logs segments that stay
/// where they are.
pub(super) fn recalculate(
    place: Place<'_, '_>,
    plan: Plan,
    how: RecalculateMode,
    people: bool,
) -> Result<(Plan, bool, Unlogged), ReadError> {
    let before = plan.clone();
    let mut editor = Editor::new(place, plan, Rules::default());
    let order: &[&str] = match how {
        RecalculateMode::DueDate => {
            editor.reflow()?;
            log_order("start_date", &editor.plan)
        }
        RecalculateMode::Duration => {
            editor.remeasure()?;
            if editor.plan.splits.is_some() && editor.plan.splits == before.splits {
                // Shotgun doesn't log the new duration of a Task that keeps its segments.
                &["split_durations"]
            } else {
                log_order("splits", &editor.plan)
            }
        }
    };
    let Editor { plan, split, .. } = editor;
    plan.store(&before, place)?;
    // Measuring a split Task again only counts when it changes something.
    let moved = how == RecalculateMode::DueDate;
    let changed = split && moved || plan != before;
    let mut unlogged = Unlogged::new(before.clone());
    unlogged.add(
        &before,
        &plan,
        order,
        (people && moved && split && plan.splits.is_some()).then_some("splits"),
    );
    if !order.contains(&"duration") {
        unlogged.before.duration = plan.duration;
    }
    Ok((plan, changed, unlogged))
}

/// Rearrange a Task for the calendar of its new assignees.
///
/// The site's preference tells whether that moves its dates or measures its
/// duration again. Its dependencies then place it. Returns whether its schedule changed, and
/// whether its new calendar makes the Tasks that depend on it follow.
pub(in crate::shotgun_api) fn reassign(place: Place<'_, '_>) -> Result<(bool, bool), ReadError> {
    let Some(before) = Plan::load(place.entity, place.transaction, place.id)? else {
        return Ok((false, false));
    };
    let how = RecalculateMode::site_default(&SitePreferences::load(place.transaction)?);
    let (after, changed, unlogged) = recalculate(place, before, how, true)?;
    let follow = unlogged.moves_followers(&after);
    if dependency::retired(place.transaction, "Task", place.id)? {
        unlogged.log(place, &after)?;
    } else {
        dependency::refresh_from(place, after, unlogged)?;
    }
    Ok((changed, follow))
}

/// Record the start a Task's dependencies give it, and move it there.
///
/// A pinned Task stays where it is and is marked when it starts too early.
/// `follow` lets the Tasks that depend on this one move along with it.
/// `unlogged` is what an earlier step left to log. Returns the new schedule.
pub(in crate::shotgun_api) fn settle(
    place: Place<'_, '_>,
    plan: Plan,
    day: Option<i64>,
    follow: bool,
    unlogged: Option<Unlogged>,
) -> Result<Plan, ReadError> {
    let before = plan.clone();
    let rules = Rules {
        follow,
        log: true,
        ..Rules::default()
    };
    let Editor { plan, split, .. } = put(place, plan, day, rules, unlogged)?;
    if split || plan != before {
        crate::shotgun_api::write::touch_updated_at(
            place.entity,
            place.transaction,
            "Task",
            place.id,
        )?;
    }
    Ok(plan)
}

/// Shared body of [`settle`] and [`Draft::place`], which returns the finished edit.
fn put<'a, 'b>(
    place: Place<'a, 'b>,
    mut plan: Plan,
    day: Option<i64>,
    rules: Rules,
    unlogged: Option<Unlogged>,
) -> Result<Editor<'a, 'b>, ReadError> {
    let before = plan.clone();
    let mut unlogged = unlogged.unwrap_or_else(|| Unlogged::new(before.clone()));
    plan.inventory = day;
    let start = day.filter(|_| plan.pinned != Some(true));
    if start.is_none() {
        plan.violation = match (day, plan.start) {
            (Some(day), start) => start.map(|start| start < day),
            (None, _) => Some(false),
        };
    }
    unlogged.add(
        &before,
        &plan,
        &["inventory_date", "dependency_violation"],
        None,
    );
    if !rules.draft {
        plan.store(&before, place)?;
    }
    let mut editor = Editor::new(
        place,
        plan,
        Rules {
            placed: true,
            ..rules
        },
    );
    match start {
        Some(day) => {
            editor.unlogged = Some(unlogged);
            let day = Value::String(day_text(place.transaction, day)?);
            editor.update(&[("start_date", &day)])?;
        }
        None if rules.draft => editor.unlogged = Some(unlogged),
        None => unlogged.log(place, &editor.plan)?,
    }
    Ok(editor)
}

/// The Tasks on either side of a Task that is being created.
struct Neighbours {
    /// Whether any Task places this one.
    upstream: bool,
    /// The Tasks that depend on this one.
    downstream: Vec<i64>,
}

/// A Task that is being created.
///
/// Shotgun keeps a new Task in memory, and saves it when it is linked to an
/// upstream Task and once more at the end. Setting its start or pin looks up the
/// Tasks around it, and it goes on using what it found. Links that are made
/// later neither place the Task nor make others follow it, unless a save that
/// changed when the Task ends made it look again.
pub(in crate::shotgun_api) struct Draft<'a, 'b> {
    place: Place<'a, 'b>,
    plan: Plan,
    /// The schedule as this Task last saved it.
    saved: Plan,
    unlogged: Unlogged,
    /// The request's fields set since the last save, each with how many fields
    /// had changed once it was.
    steps: Vec<(&'a str, usize)>,
    neighbours: Option<Neighbours>,
}

impl<'a, 'b> Draft<'a, 'b> {
    /// Start creating a Task whose record exists but has no schedule yet.
    pub(in crate::shotgun_api) fn load(place: Place<'a, 'b>) -> Result<Option<Self>, ReadError> {
        Ok(
            Plan::load(place.entity, place.transaction, place.id)?.map(|plan| Self {
                place,
                saved: plan.clone(),
                unlogged: Unlogged::new(plan.clone()),
                plan,
                steps: Vec::new(),
                neighbours: None,
            }),
        )
    }

    /// Return the Tasks around this one as it first saw them.
    fn neighbours(&mut self) -> Result<&Neighbours, ReadError> {
        let neighbours = match self.neighbours.take() {
            Some(neighbours) => neighbours,
            None => Neighbours {
                upstream: dependency::has_upstream(self.place)?,
                downstream: dependency::downstream_ids(
                    self.place.schema,
                    self.place.transaction,
                    self.place.id,
                    false,
                )?,
            },
        };
        Ok(self.neighbours.insert(neighbours))
    }

    /// Set some of the request's schedule fields together.
    ///
    /// Their changes are logged with the request's field `step`, if there is one.
    pub(in crate::shotgun_api) fn set(
        &mut self,
        edits: &[(&str, &Value)],
        step: Option<&'a str>,
    ) -> Result<(), ReadError> {
        if edits.is_empty() {
            return Ok(());
        }
        let moved = edits.iter().any(|edit| edit.0 == "start_date");
        let rules = Rules {
            pins: moved && self.neighbours()?.upstream,
            draft: true,
            ..Rules::default()
        };
        let mut editor = Editor::new(self.place, self.plan.clone(), rules);
        editor.unlogged = Some(self.take_unlogged());
        editor.update(edits)?;
        self.keep(editor);
        self.steps
            .extend(step.map(|step| (step, self.unlogged.order.len())));
        Ok(())
    }

    /// Set the request's `pinned` field, which puts a Task that isn't pinned in its place.
    pub(in crate::shotgun_api) fn set_pinned(
        &mut self,
        pinned: Option<bool>,
        step: &'a str,
    ) -> Result<(), ReadError> {
        let before = self.plan.clone();
        self.neighbours()?;
        self.plan.pinned = pinned;
        self.unlogged.add(&before, &self.plan, &["pinned"], None);
        self.place()?;
        self.steps.push((step, self.unlogged.order.len()));
        Ok(())
    }

    /// Put the Task where its upstream Tasks place it, if it knows of any.
    pub(in crate::shotgun_api) fn place(&mut self) -> Result<(), ReadError> {
        if !self.neighbours()?.upstream {
            return Ok(());
        }
        let day = match dependency::target(self.place, self.plan.start, self.plan.duration, None)? {
            Target::Unknown => return Ok(()),
            Target::Nowhere => None,
            Target::Day(day) => Some(day),
        };
        let rules = Rules {
            draft: true,
            ..Rules::default()
        };
        let unlogged = Some(self.take_unlogged());
        let editor = put(self.place, self.plan.clone(), day, rules, unlogged)?;
        self.keep(editor);
        Ok(())
    }

    /// Hand over the collected changes to an edit, which [`Self::keep`] gives back.
    fn take_unlogged(&mut self) -> Unlogged {
        std::mem::replace(&mut self.unlogged, Unlogged::new(self.saved.clone()))
    }

    /// Take over what an edit changed.
    fn keep(&mut self, editor: Editor<'a, 'b>) {
        self.plan = editor.plan;
        if let Some(unlogged) = editor.unlogged {
            self.unlogged = unlogged;
        }
    }

    /// Store the changes since the last save, and return their events.
    ///
    /// The first list has the events of each of the request's fields, and the
    /// second those of everything else. A new Task logs whatever was changed,
    /// even if it was changed back.
    #[allow(clippy::type_complexity)]
    pub(in crate::shotgun_api) fn save(
        &mut self,
    ) -> Result<(Vec<(&'a str, Vec<HeldEvent>)>, Vec<HeldEvent>), ReadError> {
        self.plan.store(&self.saved, self.place)?;
        let order = std::mem::take(&mut self.unlogged.order);
        let events = |fields: &[&str]| {
            let log = || self.plan.log_changes(self.place, &self.saved, fields);
            event_log::hold(log).map(|((), events)| events)
        };
        let mut done = 0;
        let mut steps = Vec::new();
        for (step, end) in std::mem::take(&mut self.steps) {
            steps.push((step, events(&order[done..end])?));
            done = end;
        }
        Ok((steps, events(&order[done..])?))
    }

    /// Let the Tasks that depend on this one follow what was just saved.
    pub(in crate::shotgun_api) fn move_followers(&mut self) -> Result<(), ReadError> {
        let moved = self.plan.moves_followers(&self.saved);
        self.saved = self.plan.clone();
        self.unlogged = Unlogged::new(self.saved.clone());
        if moved {
            self.neighbours()?;
            let neighbours = self.neighbours.take();
            for id in neighbours.into_iter().flat_map(|found| found.downstream) {
                dependency::refresh(self.place.schema, self.place.transaction, id)?;
            }
        }
        Ok(())
    }
}

/// Whether a request's field is one that [`apply`] sets.
pub(in crate::shotgun_api) fn is_schedule_field(entity: &Entity, name: &str) -> bool {
    FIELDS.contains(&name) && columns(entity).is_some()
}

/// Refuse a request that makes a Task a milestone and gives it two dates.
pub(in crate::shotgun_api) fn check_milestone(
    transaction: &Transaction<'_>,
    fields: &[Value],
) -> Result<(), ReadError> {
    let supplied = |name: &str| {
        fields
            .iter()
            .find(|entry| entry.get("field_name").and_then(Value::as_str) == Some(name))
            .and_then(|entry| entry.get("value"))
    };
    let day = |value: &Value| {
        value
            .as_str()
            .map(|date| day_number(transaction, date))
            .transpose()
    };
    let (Some(start), Some(due)) = (supplied("start_date"), supplied("due_date")) else {
        return Ok(());
    };
    if supplied("milestone").and_then(Value::as_bool) == Some(true) && day(start)? != day(due)? {
        return Err(milestone_dates_fault());
    }
    Ok(())
}

/// Say that a milestone can't have two dates.
fn milestone_dates_fault() -> ReadError {
    fault("Task.milestone set with non-matching start_date and due_date.")
}

/// Whether a schedule write changed or pinned a Task.
#[derive(Clone, Copy, Default)]
pub(in crate::shotgun_api) struct Applied {
    pub(in crate::shotgun_api) changed: bool,
    pub(in crate::shotgun_api) pinned: bool,
}

/// List the schedule fields of a request with their values.
///
/// A `milestone` that only sets the flag is listed as [`MILESTONE_FLAG`].
pub(in crate::shotgun_api) fn edits(fields: &[Value]) -> Vec<(&str, &Value)> {
    fields
        .iter()
        .filter_map(|entry| {
            Some((
                entry.get("field_name").and_then(Value::as_str)?,
                entry.get("value")?,
            ))
        })
        .filter(|(name, _)| FIELDS.contains(name))
        .map(|(name, value)| (edit_name(fields, name), value))
        .collect()
}

/// Return the name to apply a request's schedule field under.
pub(in crate::shotgun_api) fn edit_name<'a>(fields: &[Value], name: &'a str) -> &'a str {
    let flag = name == "milestone"
        && fields
            .iter()
            .any(|entry| entry.get(MILESTONE_FLAG).is_some());
    if flag { MILESTONE_FLAG } else { name }
}

/// Apply an update's schedule fields to a Task.
///
/// Each field pins the Task or moves the Tasks that depend on it in turn.
/// Shotgun lets a retired Task change, but not its schedule, which it refuses
/// only after checking the new one.
pub(in crate::shotgun_api) fn apply(
    place: Place<'_, '_>,
    fields: &[Value],
) -> Result<Applied, ReadError> {
    let edits = edits(fields);
    if edits.is_empty() {
        return Ok(Applied::default());
    }
    let Some(before) = Plan::load(place.entity, place.transaction, place.id)? else {
        return Ok(Applied::default());
    };
    let rules = Rules {
        pins: dependency::has_upstream(place)?,
        follow: true,
        log: true,
        ..Rules::default()
    };
    let mut editor = Editor::new(place, before.clone(), rules);
    editor.update(&edits)?;
    if dependency::retired(place.transaction, "Task", place.id)? {
        return Err(fault("API Task schedule field error."));
    }
    let Editor { plan, split, .. } = editor;
    plan.store(&before, place)?;
    Ok(Applied {
        changed: split || plan != before,
        pinned: plan.pinned == Some(true) && before.pinned != Some(true),
    })
}

/// Return a fault that names what the caller was changing.
///
/// Moving one Task can fail on another Task that depends on it, and Shotgun
/// reports that under the field or record the request changed.
pub(in crate::shotgun_api) fn rename_fault(error: ReadError, title: &str) -> ReadError {
    match failure_detail(&error) {
        Some(detail) => crate::shotgun_api::fault::crud_failure(
            "update",
            5,
            format!("Update failed for [{title}]: {detail}"),
        ),
        None => error,
    }
}

/// Return the reason inside an "Update failed for [Type.field]" fault.
pub(in crate::shotgun_api) fn failure_detail(error: &ReadError) -> Option<String> {
    let ReadError::Structured(fault) = error else {
        return None;
    };
    let rest = fault
        .summary
        .as_deref()?
        .strip_prefix("Update failed for [")?;
    rest.split_once("]: ").map(|(_, detail)| detail.to_owned())
}

#[cfg(test)]
mod tests {
    //! Check the shape of split faults and the dates that segments accept.

    use super::*;

    /// A split fault carries both the full message and the summary REST shows.
    #[test]
    fn split_faults_are_structured_crud_faults() {
        let ReadError::Structured(fault) = split_fault("due_date", "invalid date") else {
            panic!("expected structured Task split fault");
        };
        let title = "Update failed for [Task.due_date]: invalid date";
        assert_eq!(fault.summary.as_deref(), Some(title));
        assert_eq!(
            fault.message,
            format!("API update() CRUD ERROR #5: {title}")
        );
    }

    /// Segment dates may be written in several forms but must exist.
    #[test]
    fn segment_dates_are_normalized() {
        for text in [
            "2030-3-4",
            "2030-03-04T10:00:00Z",
            "2030/03/04",
            "March 4 2030",
        ] {
            assert_eq!(segment_date(text).as_deref(), Some("2030-03-04"), "{text}");
        }
        assert_eq!(segment_date("2030-02-30"), None);
        assert_eq!(segment_date("nope"), None);
    }
}
