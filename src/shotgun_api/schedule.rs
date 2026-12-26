//! Work out working days and keep Task schedules in step with them.
//!
//! This module resolves the site, project, and assignee calendars, serves the
//! work schedule methods, and recalculates Tasks when a calendar changes.
//! `plan` applies the schedule fields of a Task write.

mod plan;

pub(super) use plan::{
    Applied, Draft, MILESTONE_FLAG, Place, Plan, Unlogged, apply, check_milestone, edit_name,
    edits, failure_detail, is_schedule_field, reassign, rename_fault, settle,
};

use rusqlite::{Connection, Transaction, params, types::Value as SqlValue};
use serde_json::{Map, Value, json};

use super::read::{ReadError, ruby_value, valid_date};
use crate::{
    database::Database,
    preferences::SitePreferences,
    schema::{self, Entity, Schema},
};

/// Return a fault for scheduling cases that cannot be calculated faithfully.
fn fault(message: &str) -> ReadError {
    ReadError::Fault(message.to_owned())
}

/// Locate the physical scalar columns used by Task scheduling.
fn columns(entity: &Entity) -> Option<[&str; 4]> {
    Some([
        entity.fields.get("start_date")?.storage.scalar_column()?,
        entity.fields.get("due_date")?.storage.scalar_column()?,
        entity.fields.get("duration")?.storage.scalar_column()?,
        entity.fields.get("milestone")?.storage.scalar_column()?,
    ])
}

/// A site's recurring or date-bounded rule for one weekday.
struct Rule {
    weekday: i64,
    working: bool,
    start: Option<i64>,
    end: Option<i64>,
    precedence: i64,
    scope: i64,
    user_id: Option<i64>,
    description: Option<String>,
}

/// Priority tuple implementing Shotgun's workday rule resolution order.
type RulePriority = (i64, i64, bool, i64, bool, i64);

impl Rule {
    /// Priority key matching Shotgun's `ORDER BY precedence DESC, user_id DESC NULLS LAST,
    /// project_id DESC NULLS LAST, start_date DESC NULLS LAST, end_date ASC NULLS LAST`.
    fn priority(&self) -> RulePriority {
        (
            self.precedence,
            self.scope,
            self.start.is_some(),
            self.start.unwrap_or(i64::MIN),
            self.end.is_some(),
            self.end.map_or(i64::MIN, |day| -day),
        )
    }

    /// Map a winning rule to Shotgun's `work_schedule_read` reason value.
    fn reason(&self) -> Value {
        match (self.scope, self.precedence) {
            (0, 0) => Value::String("STUDIO_WORK_WEEK".to_owned()),
            (0, 1) => Value::String("STUDIO_EXCEPTION".to_owned()),
            (1, 0) => Value::String("PROJECT_WORK_WEEK".to_owned()),
            (1, 1) => Value::String("PROJECT_EXCEPTION".to_owned()),
            (2, 0) => Value::String("USER_WORK_WEEK".to_owned()),
            (2, 1) => Value::String("USER_EXCEPTION".to_owned()),
            _ => json!(0),
        }
    }
}

/// Check whether `_fake_sg_global_workday_rules` stores a `description` column.
fn global_rules_has_description(connection: &Connection) -> Result<bool, ReadError> {
    let mut statement = connection.prepare("PRAGMA table_info(_fake_sg_global_workday_rules)")?;
    let mut rows = statement.query([])?;
    while let Some(row) = rows.next()? {
        if row.get::<_, String>(1)? == "description" {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Calendar configuration required for a schedule calculation.
struct Calendar {
    minutes_per_day: i64,
    rules: Vec<Rule>,
    assignees: Vec<i64>,
}

/// Convert an ISO date to a whole Julian day, rejecting invalid stored dates.
fn day_number(connection: &Connection, date: &str) -> Result<i64, ReadError> {
    if !valid_date(date) {
        return Err(fault("Invalid stored Task scheduling date"));
    }
    Ok(connection.query_row(
        "SELECT CAST(julianday(?1) + 0.5 AS INTEGER)",
        [date],
        |row| row.get(0),
    )?)
}

/// Convert a whole Julian day back to the supported ISO date range.
fn day_text(connection: &Connection, day: i64) -> Result<String, ReadError> {
    let date: Option<String> =
        connection.query_row("SELECT date(?1 - 0.5)", [day], |row| row.get(0))?;
    date.filter(|date| valid_date(date))
        .ok_or_else(|| fault("Task schedule is outside the supported date range"))
}

/// Load recurring and date-bounded rules for one project or user.
fn scoped_rules(
    entity: &Entity,
    connection: &Connection,
    owner_column: &str,
    other_column: &str,
    owners: (i64, Option<i64>),
    scope: i64,
    rules: &mut Vec<Rule>,
) -> Result<(), ReadError> {
    let columns = [
        "day_of_week",
        "working",
        "start_date",
        "end_date",
        "precedence",
    ]
    .map(|name| {
        entity
            .fields
            .get(name)
            .and_then(|field| field.storage.scalar_column())
    });
    let [
        Some(weekday),
        Some(working),
        Some(start),
        Some(end),
        Some(precedence),
    ] = columns
    else {
        return Err(fault("WorkDayRule calendar storage is unavailable"));
    };
    let description_select = entity
        .fields
        .get("description")
        .and_then(|field| field.storage.scalar_column())
        .map(|column| format!("w.{}", schema::quote(column)))
        .unwrap_or_else(|| "NULL".to_owned());
    let mut statement = connection.prepare(&format!(
        "SELECT w.{}, w.{}, w.{}, w.{}, w.{}, w.{} IS NOT NULL, {description_select} FROM \"WorkDayRule\" w \
         WHERE w.{} = ?1 AND (w.{} IS NULL OR w.{} = ?2) \
         AND NOT EXISTS (SELECT 1 FROM _fake_sg_retired_entities r WHERE r.entity_type = 'WorkDayRule' AND r.entity_id = w.id) ORDER BY w.id",
        schema::quote(weekday), schema::quote(working), schema::quote(start),
        schema::quote(end), schema::quote(precedence), schema::quote(other_column),
        schema::quote(owner_column), schema::quote(other_column), schema::quote(other_column)
    ))?;
    let mut rows = statement.query(params![owners.0, owners.1])?;
    while let Some(row) = rows.next()? {
        let start: Option<String> = row.get(2)?;
        let end: Option<String> = row.get(3)?;
        rules.push(Rule {
            weekday: row.get(0)?,
            working: row.get(1)?,
            start: start
                .as_deref()
                .map(|date| day_number(connection, date))
                .transpose()?,
            end: end
                .as_deref()
                .map(|date| day_number(connection, date))
                .transpose()?,
            precedence: row.get(4)?,
            scope: if row.get::<_, bool>(5)? { 3 } else { scope },
            user_id: (scope == 2).then_some(owners.0),
            description: row.get(6)?,
        });
    }
    Ok(())
}

/// Weekday rules (Sunday is 0) that a new Shotgun site starts with: Monday
/// through Friday working, weekends off. The source cannot retire these
/// rules, so every site has a full work week; databases without a cloned
/// calendar use this one.
const DEFAULT_WORK_WEEK: [bool; 7] = [false, true, true, true, true, true, false];

/// Check whether the database stores a cloned site-wide calendar.
fn has_global_rules(connection: &Connection) -> Result<bool, ReadError> {
    Ok(connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' \
         AND name = '_fake_sg_global_workday_rules')",
        [],
        |row| row.get(0),
    )?)
}

/// Create `_fake_sg_global_workday_rules` holding the default work week when
/// no calendar was cloned, so site-wide rule changes have a table to update.
fn ensure_global_rules(transaction: &Transaction<'_>) -> Result<(), ReadError> {
    if has_global_rules(transaction)? {
        return Ok(());
    }
    transaction.execute_batch(
        "CREATE TABLE _fake_sg_global_workday_rules (
            day_of_week INTEGER NOT NULL, working INTEGER NOT NULL,
            start_date TEXT, end_date TEXT, precedence INTEGER NOT NULL,
            description TEXT
        )",
    )?;
    for (weekday, working) in DEFAULT_WORK_WEEK.iter().enumerate() {
        transaction.execute(
            "INSERT INTO _fake_sg_global_workday_rules (day_of_week, working, precedence) \
             VALUES (?1, ?2, 0)",
            params![weekday as i64, working],
        )?;
    }
    Ok(())
}

/// Load site-wide rules from `_fake_sg_global_workday_rules` with optional
/// descriptions, or the default work week when no calendar was cloned.
fn load_global_rules(connection: &Connection, rules: &mut Vec<Rule>) -> Result<(), ReadError> {
    if !has_global_rules(connection)? {
        rules.extend(
            DEFAULT_WORK_WEEK
                .iter()
                .enumerate()
                .map(|(weekday, working)| Rule {
                    weekday: weekday as i64,
                    working: *working,
                    start: None,
                    end: None,
                    precedence: 0,
                    scope: 0,
                    user_id: None,
                    description: None,
                }),
        );
        return Ok(());
    }
    let has_description = global_rules_has_description(connection)?;
    let query = if has_description {
        "SELECT day_of_week, working, start_date, end_date, precedence, description FROM _fake_sg_global_workday_rules ORDER BY rowid"
    } else {
        "SELECT day_of_week, working, start_date, end_date, precedence, NULL FROM _fake_sg_global_workday_rules ORDER BY rowid"
    };
    let mut statement = connection.prepare(query)?;
    let mut rows = statement.query([])?;
    while let Some(row) = rows.next()? {
        let start: Option<String> = row.get(2)?;
        let end: Option<String> = row.get(3)?;
        rules.push(Rule {
            weekday: row.get(0)?,
            working: row.get(1)?,
            start: start
                .as_deref()
                .map(|date| day_number(connection, date))
                .transpose()?,
            end: end
                .as_deref()
                .map(|date| day_number(connection, date))
                .transpose()?,
            precedence: row.get(4)?,
            scope: 0,
            user_id: None,
            description: row.get(5)?,
        });
    }
    Ok(())
}

impl Calendar {
    /// Load site, project, and assignee exceptions for this Task.
    fn load(
        schema: &Schema,
        transaction: &Transaction<'_>,
        task_id: i64,
    ) -> Result<Self, ReadError> {
        let hours = SitePreferences::load(transaction)?
            .hours_per_day()
            .unwrap_or(super::computed::DEFAULT_HOURS_PER_DAY);
        let minutes = hours * 60.0;
        if !minutes.is_finite()
            || minutes <= 0.0
            || minutes.fract() != 0.0
            || minutes >= i64::MAX as f64
        {
            return Err(fault("Invalid cloned workday length"));
        }
        let rule_entity = schema
            .entities
            .get("WorkDayRule")
            .ok_or_else(|| fault("Task scheduling requires a WorkDayRule schema"))?;
        let (_, project) = rule_entity
            .fields
            .get("project")
            .and_then(|field| field.storage.entity_columns())
            .ok_or_else(|| fault("WorkDayRule project storage is unavailable"))?;
        let (_, user) = rule_entity
            .fields
            .get("user")
            .and_then(|field| field.storage.entity_columns())
            .ok_or_else(|| fault("WorkDayRule user storage is unavailable"))?;
        let user_rules: bool = transaction.query_row(
            &format!(
                "SELECT EXISTS(SELECT 1 FROM \"WorkDayRule\" w WHERE w.{} IS NOT NULL \
                 AND NOT EXISTS (SELECT 1 FROM _fake_sg_retired_entities r WHERE r.entity_type = 'WorkDayRule' AND r.entity_id = w.id))",
                schema::quote(user)
            ),
            [],
            |row| row.get(0),
        )?;
        let mut rules = Vec::new();
        load_global_rules(transaction, &mut rules)?;
        let task_entity = schema
            .entities
            .get("Task")
            .ok_or_else(|| fault("Task schema is unavailable"))?;
        let (_, task_project) = task_entity
            .fields
            .get("project")
            .and_then(|field| field.storage.entity_columns())
            .ok_or_else(|| fault("Task project storage is unavailable"))?;
        let project_id: Option<i64> = transaction.query_row(
            &format!(
                "SELECT {} FROM \"Task\" WHERE id = ?1",
                schema::quote(task_project)
            ),
            [task_id],
            |row| row.get(0),
        )?;
        let has_project_rules: bool = transaction.query_row(
            &format!(
                "SELECT EXISTS(SELECT 1 FROM \"WorkDayRule\" w JOIN \"Task\" t ON t.id = ?1 \
                 WHERE w.{} = t.{} \
                 AND NOT EXISTS (SELECT 1 FROM _fake_sg_retired_entities r WHERE r.entity_type = 'WorkDayRule' AND r.entity_id = w.id))",
                schema::quote(project), schema::quote(task_project)
            ),
            [task_id],
            |row| row.get(0),
        )?;
        if has_project_rules {
            scoped_rules(
                rule_entity,
                transaction,
                project,
                user,
                (
                    project_id.ok_or_else(|| fault("Task project is unavailable"))?,
                    None,
                ),
                1,
                &mut rules,
            )?;
        }
        let mut assignees = Vec::new();
        if user_rules {
            let field = task_entity
                .fields
                .get("task_assignees")
                .ok_or_else(|| fault("Task assignee routing is unavailable"))?;
            let route = super::read::multi_route(schema, "Task", "task_assignees", field)?;
            let mut statement = transaction.prepare(&format!(
                "SELECT DISTINCT c.{} FROM {} c WHERE c.{} = 'Task' AND c.{} = ?1 \
                 AND c.{} = 'HumanUser' AND NOT EXISTS \
                 (SELECT 1 FROM _fake_sg_retired_entities r WHERE r.entity_type = 'HumanUser' AND r.entity_id = c.{}) \
                 AND NOT EXISTS (SELECT 1 FROM _fake_sg_retired_entities r WHERE r.entity_type = ?2 AND r.entity_id = c.id)",
                schema::quote(route.target_id), super::read::route_source(&route),
                schema::quote(route.source_type), schema::quote(route.source_id),
                schema::quote(route.target_type), schema::quote(route.target_id),
            ))?;
            assignees = statement
                .query_map(params![task_id, route.join], |row| row.get(0))?
                .collect::<Result<Vec<i64>, _>>()?;
            for user_id in &assignees {
                scoped_rules(
                    rule_entity,
                    transaction,
                    user,
                    project,
                    (*user_id, project_id),
                    2,
                    &mut rules,
                )?;
            }
        }
        Ok(Self {
            minutes_per_day: minutes as i64,
            rules,
            assignees,
        })
    }

    /// A day is working if any assigned user can work, or the project calendar allows it.
    fn working(&self, day: i64) -> Result<bool, ReadError> {
        if self.assignees.is_empty() {
            return self.working_for(day, None);
        }
        for user in &self.assignees {
            if self.working_for(day, Some(*user))? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Resolve the winning rule using Shotgun's exact precedence and date-bound tie-breakers.
    fn resolve(&self, day: i64, user: Option<i64>) -> Result<&Rule, ReadError> {
        let weekday = (day + 1).rem_euclid(7);
        let mut matched: Option<(RulePriority, &Rule)> = None;
        for rule in &self.rules {
            if rule.user_id.is_some() && rule.user_id != user
                || rule.weekday != weekday
                || rule.start.is_some_and(|start| day < start)
                || rule.end.is_some_and(|end| day > end)
            {
                continue;
            }
            let priority = rule.priority();
            match matched {
                Some((best, _)) if best >= priority => {}
                _ => matched = Some((priority, rule)),
            }
        }
        match matched {
            Some((_, rule)) => Ok(rule),
            None => Err(fault("No workday rule for Task schedule date")),
        }
    }

    /// Resolve whether a given date is a working day for the optional user.
    fn working_for(&self, day: i64, user: Option<i64>) -> Result<bool, ReadError> {
        Ok(self.resolve(day, user)?.working)
    }

    /// Count working days inclusively between two dates.
    fn duration(&self, start: i64, due: i64) -> Result<i64, ReadError> {
        let mut days = 0i64;
        for day in start..=due {
            if self.working(day)? {
                days += 1;
            }
        }
        days.checked_mul(self.minutes_per_day)
            .ok_or_else(|| fault("Task duration is too large"))
    }

    /// Return how many days some minutes of work take, counting a part as a whole day.
    fn days(&self, minutes: i64) -> i64 {
        let minutes = minutes.max(0);
        minutes / self.minutes_per_day + i64::from(minutes % self.minutes_per_day != 0)
    }

    /// Find a date containing the requested number of working days in either direction.
    fn shift(&self, anchor: i64, duration: i64, direction: i64) -> Result<i64, ReadError> {
        if duration <= 0 {
            return Ok(anchor);
        }
        let first = self.nearest(anchor, direction)?;
        self.advance(first, self.days(duration) - 1, direction)
    }

    /// Find the closest working day at or beyond `day` in one direction.
    ///
    /// Shotgun looks no further than 112 days away, and then uses that day.
    fn nearest(&self, day: i64, direction: i64) -> Result<i64, ReadError> {
        let last = day + 112 * direction;
        let mut day = day;
        while day != last && !self.working(day)? {
            day += direction;
        }
        Ok(day)
    }

    /// Move past a number of working days in one direction.
    ///
    /// After 113 days in a row without work, Shotgun gives up on the calendar
    /// and counts every remaining day as a working day.
    fn advance(&self, day: i64, steps: i64, direction: i64) -> Result<i64, ReadError> {
        let (mut day, mut remaining, mut idle) = (day, steps, 0);
        while remaining > 0 {
            day += direction;
            if !(1_721_426..=5_373_484).contains(&day) {
                return Err(fault("Task schedule is outside the supported date range"));
            }
            if idle >= 113 {
                remaining -= 1;
            } else if self.working(day)? {
                remaining -= 1;
                idle = 0;
            } else {
                idle += 1;
            }
        }
        Ok(day)
    }

    /// Pass a number of working days in one direction, starting beyond `day`.
    ///
    /// Dependencies and split segments look for working days without a limit.
    /// Shotgun never finishes when there are none left; this returns a fault.
    fn walk(&self, day: i64, steps: i64, direction: i64) -> Result<i64, ReadError> {
        let (mut day, mut remaining) = (day, steps);
        while remaining > 0 {
            day += direction;
            if !(1_721_426..=5_373_484).contains(&day) {
                return Err(fault("Task schedule is outside the supported date range"));
            }
            remaining -= i64::from(self.working(day)?);
        }
        Ok(day)
    }
}

/// One Task's effective working-day calendar, used to place it after its dependencies.
///
/// Unlike a Task's own fields, dependencies look for working days without a limit.
pub(super) struct TaskCalendar(Calendar);

impl TaskCalendar {
    /// Load the site, project, and assignee calendar that applies to a Task.
    pub(super) fn load(
        schema: &Schema,
        transaction: &Transaction<'_>,
        task_id: i64,
    ) -> Result<Self, ReadError> {
        Calendar::load(schema, transaction, task_id).map(Self)
    }

    /// Move to the `steps`-th working day after (or, when negative, before) `day`.
    ///
    /// Zero steps return `day` when it is a working day, and otherwise the
    /// next working day.
    pub(super) fn step(&self, day: i64, steps: i64) -> Result<i64, ReadError> {
        if steps == 0 {
            self.0.walk(day - 1, 1, 1)
        } else {
            self.0.walk(day, steps.abs(), steps.signum())
        }
    }

    /// Return how many days some minutes of work take, counting a part as a whole day.
    pub(super) fn days(&self, minutes: i64) -> i64 {
        self.0.days(minutes)
    }

    /// Find the start day that ends a Task of `duration` minutes on `due`.
    pub(super) fn start_for_due(&self, due: i64, duration: i64) -> Result<i64, ReadError> {
        if duration <= 0 {
            return Ok(due);
        }
        self.0.walk(due + 1, self.0.days(duration), -1)
    }
}

/// Convert an ISO date to a whole day number for dependency calculations.
pub(super) fn date_day(connection: &Connection, date: &str) -> Result<i64, ReadError> {
    day_number(connection, date)
}

/// How a changed calendar rearranges a Task.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum RecalculateMode {
    /// Keep the working time and move the dates.
    DueDate,
    /// Keep the dates and measure the working time again.
    Duration,
}

impl RecalculateMode {
    /// Return the mode the site uses for a change that doesn't name one.
    pub(super) fn site_default(prefs: &SitePreferences) -> Self {
        match prefs.field_to_recalculate_on_task_schedule_changes() {
            "duration" => Self::Duration,
            _ => Self::DueDate,
        }
    }
}

/// Row data for a site-wide workday rule stored in `_fake_sg_global_workday_rules`.
struct GlobalRuleRow<'a> {
    weekday: i64,
    working: bool,
    start: Option<&'a str>,
    end: Option<&'a str>,
    precedence: i64,
    description: Option<&'a str>,
}

/// Insert or remove one site-wide rule in `_fake_sg_global_workday_rules`.
fn sync_global_rule(
    transaction: &Transaction<'_>,
    rule: &GlobalRuleRow<'_>,
    active: bool,
) -> Result<(), ReadError> {
    ensure_global_rules(transaction)?;
    let has_description = global_rules_has_description(transaction)?;
    if active {
        if has_description {
            transaction.execute(
                "INSERT INTO _fake_sg_global_workday_rules \
                 (day_of_week, working, start_date, end_date, precedence, description) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![
                    rule.weekday,
                    rule.working,
                    rule.start,
                    rule.end,
                    rule.precedence,
                    rule.description
                ],
            )?;
        } else {
            transaction.execute(
                "INSERT INTO _fake_sg_global_workday_rules \
                 (day_of_week, working, start_date, end_date, precedence) \
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![
                    rule.weekday,
                    rule.working,
                    rule.start,
                    rule.end,
                    rule.precedence
                ],
            )?;
        }
    } else {
        let removed = if has_description {
            transaction.execute(
                "DELETE FROM _fake_sg_global_workday_rules WHERE rowid = \
                 (SELECT rowid FROM _fake_sg_global_workday_rules WHERE day_of_week = ?1 \
                  AND working = ?2 AND start_date IS ?3 AND end_date IS ?4 \
                  AND precedence = ?5 AND description IS ?6 \
                  ORDER BY rowid LIMIT 1)",
                params![
                    rule.weekday,
                    rule.working,
                    rule.start,
                    rule.end,
                    rule.precedence,
                    rule.description
                ],
            )?
        } else {
            transaction.execute(
                "DELETE FROM _fake_sg_global_workday_rules WHERE rowid = \
                 (SELECT rowid FROM _fake_sg_global_workday_rules WHERE day_of_week = ?1 \
                  AND working = ?2 AND start_date IS ?3 AND end_date IS ?4 AND precedence = ?5 \
                  ORDER BY rowid LIMIT 1)",
                params![
                    rule.weekday,
                    rule.working,
                    rule.start,
                    rule.end,
                    rule.precedence
                ],
            )?
        };
        if removed != 1 {
            return Err(fault(
                "Site-wide workday rule is missing from the cloned calendar",
            ));
        }
    }
    Ok(())
}

/// Fit Tasks to a changed calendar one at a time, moving the Tasks around each.
///
/// Each Task is laid out again first, and then its dependencies place it, even
/// if it kept its dates. The Tasks that depend on it follow only if it moved. A
/// split Task's new duration alone doesn't count, because Shotgun writes it
/// without noticing the change.
///
/// Shotgun reads every Task before it starts and saves only the fields its own
/// turn changed. A Task that an earlier one already moved is therefore worked
/// out from its old schedule, and can keep a mixture of both results. Shotgun
/// takes the Tasks in no fixed order; this uses the order of `tasks`.
fn follow_calendar(
    schema: &Schema,
    entity: &Entity,
    transaction: &Transaction<'_>,
    tasks: Vec<(i64, Plan)>,
    how: RecalculateMode,
) -> Result<(), ReadError> {
    for (id, before) in tasks {
        let place = Place {
            schema,
            entity,
            transaction,
            id,
        };
        let (after, changed, unlogged) = plan::recalculate(place, before.clone(), how, false)?;
        if changed {
            super::write::touch_updated_at(entity, transaction, "Task", id)?;
        }
        let follow = unlogged.moves_followers(&after);
        let after = super::dependency::refresh_from(place, after, unlogged)?;
        if follow {
            super::dependency::cascade(schema, transaction, id, Some(&after))?;
        }
    }
    Ok(())
}

/// Recalculate active Tasks affected by a workday rule using the requested schedule mode.
///
pub(super) fn recalculate_rule_with_mode(
    schema: &Schema,
    transaction: &Transaction<'_>,
    rule_id: i64,
    active: bool,
    mode: RecalculateMode,
) -> Result<(), ReadError> {
    let rule = schema
        .entities
        .get("WorkDayRule")
        .ok_or_else(|| fault("WorkDayRule schema is unavailable"))?;
    let (_, project) = rule
        .fields
        .get("project")
        .and_then(|field| field.storage.entity_columns())
        .ok_or_else(|| fault("WorkDayRule project storage is unavailable"))?;
    let (_, user) = rule
        .fields
        .get("user")
        .and_then(|field| field.storage.entity_columns())
        .ok_or_else(|| fault("WorkDayRule user storage is unavailable"))?;
    let rule_column = |name| {
        rule.fields
            .get(name)
            .and_then(|field| field.storage.scalar_column())
            .ok_or_else(|| fault(&format!("WorkDayRule {name} storage is unavailable")))
    };
    let description_select = rule
        .fields
        .get("description")
        .and_then(|field| field.storage.scalar_column())
        .map(schema::quote)
        .unwrap_or_else(|| "NULL".to_owned());
    let (project_id, user_id, weekday, working, precedence, rule_start, rule_end, description) =
        transaction.query_row(
            &format!(
                "SELECT {}, {}, {}, {}, {}, {}, {}, {description_select} FROM \"WorkDayRule\" WHERE id = ?1",
                schema::quote(project),
                schema::quote(user),
                schema::quote(rule_column("day_of_week")?),
                schema::quote(rule_column("working")?),
                schema::quote(rule_column("precedence")?),
                schema::quote(rule_column("start_date")?),
                schema::quote(rule_column("end_date")?),
            ),
            [rule_id],
            |row| {
                Ok((
                    row.get::<_, Option<i64>>(0)?,
                    row.get::<_, Option<i64>>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, bool>(3)?,
                    row.get::<_, i64>(4)?,
                    row.get::<_, Option<String>>(5)?,
                    row.get::<_, Option<String>>(6)?,
                    row.get::<_, Option<String>>(7)?,
                ))
            },
        )?;
    if project_id.is_none() && user_id.is_none() {
        sync_global_rule(
            transaction,
            &GlobalRuleRow {
                weekday,
                working,
                start: rule_start.as_deref(),
                end: rule_end.as_deref(),
                precedence,
                description: description.as_deref(),
            },
            active,
        )?;
    }
    let task = schema
        .entities
        .get("Task")
        .ok_or_else(|| fault("Task schema is unavailable"))?;
    let [start, due, _, milestone] =
        columns(task).ok_or_else(|| fault("Task schedule storage is unavailable"))?;
    let (_, task_project) = task
        .fields
        .get("project")
        .and_then(|field| field.storage.entity_columns())
        .ok_or_else(|| fault("Task project storage is unavailable"))?;
    let assignee_filter = if user_id.is_some() {
        let field = task
            .fields
            .get("task_assignees")
            .ok_or_else(|| fault("Task assignee routing is unavailable"))?;
        let route = super::read::multi_route(schema, "Task", "task_assignees", field)?;
        format!(
            "EXISTS (SELECT 1 FROM {} c WHERE c.{} = 'Task' AND c.{} = t.id \
             AND c.{} = 'HumanUser' AND c.{} = ?2 AND NOT EXISTS \
             (SELECT 1 FROM _fake_sg_retired_entities r WHERE r.entity_type = '{}' AND r.entity_id = c.id))",
            super::read::route_source(&route),
            schema::quote(route.source_type),
            schema::quote(route.source_id),
            schema::quote(route.target_type),
            schema::quote(route.target_id),
            route.join.replace('\'', "''"),
        )
    } else {
        "?2 IS NULL".to_owned()
    };
    let rule_start = rule_start
        .as_deref()
        .map(|date| day_number(transaction, date))
        .transpose()?;
    let rule_end = rule_end
        .as_deref()
        .map(|date| day_number(transaction, date))
        .transpose()?;
    let mut statement = transaction.prepare(&format!(
        "SELECT t.id FROM \"Task\" t WHERE (?1 IS NULL OR t.{} = ?1) AND {assignee_filter} \
         AND t.{} IS NOT NULL AND t.{} IS NOT NULL AND t.{} IS NOT 1 \
         AND NOT EXISTS (SELECT 1 FROM _fake_sg_retired_entities r WHERE r.entity_type = 'Task' AND r.entity_id = t.id) \
         ORDER BY t.id",
        schema::quote(task_project), schema::quote(start), schema::quote(due), schema::quote(milestone)
    ))?;
    let tasks = statement
        .query_map(params![project_id, user_id], |row| row.get::<_, i64>(0))?
        .collect::<Result<Vec<i64>, _>>()?;
    let covers = |(start, due): (i64, i64)| {
        rule_start.is_none_or(|first| due >= first) && rule_end.is_none_or(|last| start <= last)
    };
    let mut affected = Vec::new();
    for id in tasks {
        if let Some(plan) = Plan::load(task, transaction, id)?
            && plan.span().is_none_or(covers)
            && (matches!(mode, RecalculateMode::Duration) || plan.has_working_time())
        {
            affected.push((id, plan));
        }
    }
    follow_calendar(schema, task, transaction, affected, mode)
}

/// List the active Tasks a person is assigned to, in ID order.
///
/// Deleting the person also retires their assignments, so ask before that.
pub(super) fn assigned_tasks(
    schema: &Schema,
    transaction: &Transaction<'_>,
    user_id: i64,
) -> Result<Vec<i64>, ReadError> {
    let Some(field) = schema
        .entities
        .get("Task")
        .and_then(|task| task.fields.get("task_assignees"))
    else {
        return Ok(Vec::new());
    };
    let route = super::read::multi_route(schema, "Task", "task_assignees", field)?;
    let mut statement = transaction.prepare(&format!(
        "SELECT DISTINCT t.id FROM \"Task\" t JOIN {} c
         ON c.{} = 'Task' AND c.{} = t.id
         WHERE c.{} = 'HumanUser' AND c.{} = ?1
         AND NOT EXISTS (SELECT 1 FROM _fake_sg_retired_entities r
             WHERE (r.entity_type = 'Task' AND r.entity_id = t.id)
                OR (r.entity_type = ?2 AND r.entity_id = c.id))
         ORDER BY t.id",
        super::read::route_source(&route),
        schema::quote(route.source_type),
        schema::quote(route.source_id),
        schema::quote(route.target_type),
        schema::quote(route.target_id),
    ))?;
    let ids = statement
        .query_map(params![user_id, route.join], |row| row.get::<_, i64>(0))?
        .collect::<Result<_, _>>()?;
    Ok(ids)
}

/// Rearrange a person's Tasks after the person was deleted or revived.
pub(super) fn recalculate_user(
    schema: &Schema,
    transaction: &Transaction<'_>,
    tasks: Vec<i64>,
    mode: RecalculateMode,
) -> Result<(), ReadError> {
    let Some(task) = schema.entities.get("Task") else {
        return Ok(());
    };
    let mut affected = Vec::new();
    for id in tasks {
        if let Some(plan) = Plan::load(task, transaction, id)?
            && plan.is_scheduled()
        {
            affected.push((id, plan));
        }
    }
    follow_calendar(schema, task, transaction, affected, mode)
}

/// Check whether a string matches the `YYYY-MM-DD` syntactic shape.
fn date_format_valid(text: &str) -> bool {
    let bytes = text.as_bytes();
    bytes.len() == 10
        && bytes[4] == b'-'
        && bytes[7] == b'-'
        && bytes
            .iter()
            .enumerate()
            .all(|(index, byte)| index == 4 || index == 7 || byte.is_ascii_digit())
}

/// Parse and validate a required `YYYY-MM-DD` schedule parameter with Shotgun-style faults.
fn parse_schedule_date<'a>(
    params: &'a Value,
    method: &str,
    field: &str,
) -> Result<&'a str, ReadError> {
    let Some(value) = params.get(field).filter(|value| !value.is_null()) else {
        return Err(ReadError::Fault(format!(
            "API {method}() '{field}' missing:\n{}",
            ruby_value(params)
        )));
    };
    let Some(text) = value.as_str().filter(|text| date_format_valid(text)) else {
        return Err(ReadError::Fault(format!(
            "API {method}() invalid format for '{field}'. Valid format 'YYYY-MM-DD':\n{}",
            ruby_value(params)
        )));
    };
    if !valid_date(text) {
        return Err(fault("Uncaught exception! invalid date"));
    }
    Ok(text)
}

/// Parse an optional `project` or `user` entity link in a work schedule RPC call.
fn parse_schedule_entity(
    params: &Value,
    method: &str,
    field: &str,
    expected_type: &str,
) -> Result<Option<i64>, ReadError> {
    let Some(value) = params.get(field).filter(|value| !value.is_null()) else {
        return Ok(None);
    };
    let Some(object) = value.as_object() else {
        return Err(ReadError::Fault(format!(
            "API {method}() invalid type for '{field}':\n{}",
            ruby_value(params)
        )));
    };
    if object.get("type").and_then(Value::as_str) != Some(expected_type) {
        return Err(ReadError::Fault(format!(
            "API {method}() '{field}' entity type must be '{expected_type}':\n{}",
            ruby_value(params)
        )));
    }
    let Some(id_value) = object.get("id").filter(|value| !value.is_null()) else {
        return Err(ReadError::Fault(format!(
            "API {method}() 'id' missing for '{field}':\n{}",
            ruby_value(params)
        )));
    };
    let Some(id) = id_value.as_i64() else {
        return Err(ReadError::Fault(format!(
            "Uncaught exception! invalid input syntax for type integer: {}",
            ruby_value(id_value)
        )));
    };
    Ok(Some(id))
}

/// Evaluate the effective workday schedule over an inclusive date range.
pub(super) fn work_schedule_read(
    schema: &Schema,
    database: &Database,
    params: Option<&Value>,
) -> Result<Value, ReadError> {
    let params = params.ok_or_else(|| fault("Missing work_schedule_read parameters"))?;
    let start_text = parse_schedule_date(params, "work_schedule_read", "start_date")?;
    let end_text = parse_schedule_date(params, "work_schedule_read", "end_date")?;
    let project_id = parse_schedule_entity(params, "work_schedule_read", "project", "Project")?;
    let user_id = parse_schedule_entity(params, "work_schedule_read", "user", "HumanUser")?;

    let connection = database.open_read_only()?;
    let start_day = day_number(&connection, start_text)?;
    let end_day = day_number(&connection, end_text)?;
    if end_day < start_day {
        return Err(ReadError::Fault(format!(
            "API work_schedule_read() 'end_date' must be greater than or equal to 'start_date':\n{}",
            ruby_value(params)
        )));
    }
    let mut rules = Vec::new();
    load_global_rules(&connection, &mut rules)?;
    if project_id.is_some() || user_id.is_some() {
        let rule_entity = schema
            .entities
            .get("WorkDayRule")
            .ok_or_else(|| fault("work_schedule_read requires a WorkDayRule schema"))?;
        let (_, project_col) = rule_entity
            .fields
            .get("project")
            .and_then(|field| field.storage.entity_columns())
            .ok_or_else(|| fault("WorkDayRule project storage is unavailable"))?;
        let (_, user_col) = rule_entity
            .fields
            .get("user")
            .and_then(|field| field.storage.entity_columns())
            .ok_or_else(|| fault("WorkDayRule user storage is unavailable"))?;
        if let Some(pid) = project_id {
            scoped_rules(
                rule_entity,
                &connection,
                project_col,
                user_col,
                (pid, None),
                1,
                &mut rules,
            )?;
        }
        if let Some(uid) = user_id {
            scoped_rules(
                rule_entity,
                &connection,
                user_col,
                project_col,
                (uid, project_id),
                2,
                &mut rules,
            )?;
        }
    }
    let calendar = Calendar {
        minutes_per_day: 480,
        rules,
        assignees: Vec::new(),
    };
    let mut output = Map::new();
    for day in start_day..=end_day {
        let rule = calendar.resolve(day, user_id)?;
        let date = day_text(&connection, day)?;
        output.insert(
            date,
            json!({
                "working": rule.working,
                "description": rule.description,
                "reason": rule.reason(),
            }),
        );
    }
    Ok(Value::Object(output))
}

/// Validated parameters for a `work_schedule_update` RPC call.
pub(super) struct WorkScheduleUpdateRequest<'a> {
    pub(super) date: &'a str,
    pub(super) working: bool,
    pub(super) description: Option<&'a str>,
    pub(super) project_id: Option<i64>,
    pub(super) user_id: Option<i64>,
    pub(super) mode: RecalculateMode,
}

/// Parse and validate parameters for `work_schedule_update`.
pub(super) fn parse_work_schedule_update<'a>(
    params: &'a Value,
    default_mode: RecalculateMode,
) -> Result<WorkScheduleUpdateRequest<'a>, ReadError> {
    let date = parse_schedule_date(params, "work_schedule_update", "date")?;
    let Some(working_value) = params.get("working").filter(|value| !value.is_null()) else {
        return Err(ReadError::Fault(format!(
            "API work_schedule_update() 'working' missing:\n{}",
            ruby_value(params)
        )));
    };
    let Some(working) = working_value.as_bool() else {
        return Err(ReadError::Fault(format!(
            "API work_schedule_update() invalid type for 'working' expected Bool:\n{}",
            ruby_value(params)
        )));
    };
    let project_id = parse_schedule_entity(params, "work_schedule_update", "project", "Project")?;
    let user_id = parse_schedule_entity(params, "work_schedule_update", "user", "HumanUser")?;
    if project_id.is_some() && user_id.is_some() {
        return Err(ReadError::Fault(format!(
            "API work_schedule_update() 'user' and 'project' can not be passed at the same time:\n{}",
            ruby_value(params)
        )));
    }
    let mode = match params.get("recalculate_field") {
        None | Some(Value::Null) => default_mode,
        Some(Value::String(text)) if text == "due_date" => RecalculateMode::DueDate,
        Some(Value::String(text)) if text == "duration" => RecalculateMode::Duration,
        _ => {
            return Err(ReadError::Fault(format!(
                "API work_schedule_update() invalid value for 'recalculate_field'. The valid values are 'duration' or 'due_date':\n{}",
                ruby_value(params)
            )));
        }
    };
    let description = match params.get("description") {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) => Some(text.as_str()),
        Some(other) => {
            return Err(ReadError::Fault(format!(
                "Create failed for [WorkDayRule]: no implicit conversion of {} into String",
                super::write::ruby_class(other)
            )));
        }
    };
    Ok(WorkScheduleUpdateRequest {
        date,
        working,
        description,
        project_id,
        user_id,
        mode,
    })
}

/// Compute Shotgun's weekday index (`0` = Sunday through `6` = Saturday) for a valid ISO date.
pub(super) fn weekday_of_date(transaction: &Transaction<'_>, date: &str) -> Result<i64, ReadError> {
    Ok((day_number(transaction, date)? + 1).rem_euclid(7))
}

/// Retire existing active precedence-1 rules starting on `date` for the same owner.
pub(super) fn retire_matching_schedule_rules(
    schema: &Schema,
    transaction: &Transaction<'_>,
    date: &str,
    project_id: Option<i64>,
    user_id: Option<i64>,
) -> Result<(), ReadError> {
    let rule = schema
        .entities
        .get("WorkDayRule")
        .ok_or_else(|| fault("WorkDayRule schema is unavailable"))?;
    let (_, project_col) = rule
        .fields
        .get("project")
        .and_then(|field| field.storage.entity_columns())
        .ok_or_else(|| fault("WorkDayRule project storage is unavailable"))?;
    let (_, user_col) = rule
        .fields
        .get("user")
        .and_then(|field| field.storage.entity_columns())
        .ok_or_else(|| fault("WorkDayRule user storage is unavailable"))?;
    let col = |name| {
        rule.fields
            .get(name)
            .and_then(|field| field.storage.scalar_column())
            .ok_or_else(|| fault(&format!("WorkDayRule {name} storage is unavailable")))
    };
    let start_col = col("start_date")?;
    let end_col = col("end_date")?;
    let prec_col = col("precedence")?;
    let dow_col = col("day_of_week")?;
    let work_col = col("working")?;
    let desc_select = rule
        .fields
        .get("description")
        .and_then(|field| field.storage.scalar_column())
        .map(|column| format!("w.{}", schema::quote(column)))
        .unwrap_or_else(|| "NULL".to_owned());
    let (owner_clause, query_params): (String, Vec<SqlValue>) = match (project_id, user_id) {
        (Some(pid), None) => (
            format!("w.{} = ?2", schema::quote(project_col)),
            vec![SqlValue::Text(date.to_owned()), SqlValue::Integer(pid)],
        ),
        (None, Some(uid)) => (
            format!("w.{} = ?2", schema::quote(user_col)),
            vec![SqlValue::Text(date.to_owned()), SqlValue::Integer(uid)],
        ),
        (None, None) => (
            format!(
                "w.{} IS NULL AND w.{} IS NULL",
                schema::quote(project_col),
                schema::quote(user_col)
            ),
            vec![SqlValue::Text(date.to_owned())],
        ),
        (Some(_), Some(_)) => {
            return Err(fault("Cannot specify both project and user"));
        }
    };
    let mut statement = transaction.prepare(&format!(
        "SELECT w.id, w.{}, w.{}, w.{}, w.{}, w.{}, {desc_select} FROM \"WorkDayRule\" w \
         WHERE w.{} = ?1 AND w.{} = 1 AND {owner_clause} \
         AND NOT EXISTS (SELECT 1 FROM _fake_sg_retired_entities r WHERE r.entity_type = 'WorkDayRule' AND r.entity_id = w.id) \
         ORDER BY w.id",
        schema::quote(dow_col),
        schema::quote(work_col),
        schema::quote(start_col),
        schema::quote(end_col),
        schema::quote(prec_col),
        schema::quote(start_col),
        schema::quote(prec_col),
    ))?;
    let rows = statement
        .query_map(rusqlite::params_from_iter(query_params), |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, bool>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, Option<String>>(4)?,
                row.get::<_, i64>(5)?,
                row.get::<_, Option<String>>(6)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    drop(statement);
    for (id, weekday, working, rule_start, rule_end, precedence, description) in rows {
        transaction.execute(
            "INSERT OR IGNORE INTO _fake_sg_retired_entities (entity_type, entity_id) VALUES ('WorkDayRule', ?1)",
            [id],
        )?;
        if project_id.is_none() && user_id.is_none() {
            sync_global_rule(
                transaction,
                &GlobalRuleRow {
                    weekday,
                    working,
                    start: rule_start.as_deref(),
                    end: rule_end.as_deref(),
                    precedence,
                    description: description.as_deref(),
                },
                false,
            )?;
        }
        let retirement_utc = super::event_log::now_retirement_utc();
        super::event_log::log_entity_retirement(
            schema,
            transaction,
            "WorkDayRule",
            id,
            &retirement_utc,
        )?;
    }
    Ok(())
}
