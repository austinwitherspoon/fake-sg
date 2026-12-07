//! Calculate Task schedules and explicit splits using cloned site calendar settings.

use rusqlite::{Connection, OptionalExtension, Transaction, params, types::Value as SqlValue};
use serde_json::{Map, Value, json};

use super::read::{ReadError, ruby_value, valid_date};
use crate::{
    database::Database,
    schema::{self, Entity, Schema},
};

/// A task's scheduling values before an update applies its supplied fields.
pub(super) struct Snapshot {
    start: Option<String>,
    due: Option<String>,
    duration: Option<i64>,
    milestone: Option<bool>,
}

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

/// Save original values when a request changes an unsplit schedule field.
pub(super) fn snapshot(
    entity: &Entity,
    transaction: &Transaction<'_>,
    id: i64,
    fields: &[Value],
) -> Result<Option<Snapshot>, ReadError> {
    if !fields.iter().any(|entry| {
        matches!(
            entry.get("field_name").and_then(Value::as_str),
            Some("start_date" | "due_date" | "duration" | "splits" | "task_assignees")
        )
    }) {
        return Ok(None);
    }
    let Some([start, due, duration, milestone]) = columns(entity) else {
        return Ok(None);
    };
    let row = transaction.query_row(
        &format!(
            "SELECT {}, {}, {}, {} FROM \"Task\" WHERE id = ?1",
            schema::quote(start),
            schema::quote(due),
            schema::quote(duration),
            schema::quote(milestone)
        ),
        [id],
        |row| {
            Ok(Snapshot {
                start: row.get(0)?,
                due: row.get(1)?,
                duration: row.get(2)?,
                milestone: row.get(3)?,
            })
        },
    )?;
    Ok(Some(row))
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

#[cfg(test)]
mod tests {
    //! Check structured Task scheduling faults.

    use super::*;

    /// Validate split errors through the scheduling operation itself.
    #[test]
    fn invalid_splits_return_a_structured_crud_fault() {
        let mut connection = rusqlite::Connection::open_in_memory().unwrap();
        connection
            .execute_batch(
                "CREATE TABLE Task (id INTEGER, splits TEXT); INSERT INTO Task VALUES (1, NULL);",
            )
            .unwrap();
        let transaction = connection.transaction().unwrap();
        let mut entity = Entity::default();
        for name in [
            "start_date",
            "due_date",
            "duration",
            "milestone",
            "splits",
            "split_durations",
        ] {
            entity.fields.insert(
                name.into(),
                crate::schema::Field {
                    display_column_id: None,
                    data_type: crate::schema::FieldType::new(
                        "text",
                        crate::schema::Metadata::default(),
                    )
                    .unwrap(),
                    display_name: None,
                    description: None,
                    storage: crate::schema::FieldStorage::Scalar(name.into()),
                },
            );
        }
        let original = Snapshot {
            start: None,
            due: None,
            duration: None,
            milestone: None,
        };
        let Err(ReadError::Structured(fault)) = set_splits(
            &Schema::default(),
            &entity,
            &transaction,
            1,
            &original,
            &serde_json::json!({"bad": 1}),
        ) else {
            panic!("expected structured Task split fault");
        };
        let title =
            "Update failed for [Task.splits]: no implicit conversion of String into Integer";
        assert_eq!(fault.summary.as_deref(), Some(title));
        assert_eq!(
            fault.message,
            format!("API update() CRUD ERROR #5: {title}")
        );
        assert!(matches!(fault.kind, super::super::fault::FaultKind::Crud));
    }

    /// Attribute derived split errors to the field that triggered recalculation.
    #[test]
    fn split_recalculation_relabels_both_fault_messages() {
        let ReadError::Structured(fault) =
            relabel_split_fault(split_fault("invalid date"), "due_date")
        else {
            panic!("expected structured Task split fault");
        };
        assert_eq!(
            fault.message,
            "API update() CRUD ERROR #5: Update failed for [Task.due_date]: invalid date"
        );
        assert_eq!(
            fault.summary.as_deref(),
            Some("Update failed for [Task.due_date]: invalid date")
        );
    }
}

/// Load site-wide rules from `_fake_sg_global_workday_rules` with optional descriptions.
fn load_global_rules(connection: &Connection, rules: &mut Vec<Rule>) -> Result<(), ReadError> {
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
        let has_settings: bool = transaction.query_row(
            "SELECT COUNT(*) = 2 FROM sqlite_master WHERE type = 'table' AND name IN \
             ('_fake_sg_site_preferences', '_fake_sg_global_workday_rules')",
            [],
            |row| row.get(0),
        )?;
        if !has_settings {
            return Err(fault("Task scheduling requires cloned workday settings"));
        }
        let settings: Option<(f64, f64)> = transaction
            .query_row(
                "SELECT h.value, c.value FROM _fake_sg_site_preferences h \
                 JOIN _fake_sg_site_preferences c ON c.name = 'workday_rules_complete' \
                 WHERE h.name = 'hours_per_day'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        let (hours, complete) =
            settings.ok_or_else(|| fault("Task scheduling requires complete workday settings"))?;
        if complete != 1.0 {
            return Err(fault(
                "Task scheduling requires a full-data clone of workday rules",
            ));
        }
        let hours = crate::preferences::SitePreferences::load(transaction)?
            .hours_per_day()
            .unwrap_or(hours);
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

    /// Find a date containing the requested number of working days in either direction.
    fn shift(&self, anchor: i64, duration: i64, direction: i64) -> Result<i64, ReadError> {
        if duration <= 0 {
            return Ok(anchor);
        }
        let mut remaining =
            duration / self.minutes_per_day + i64::from(duration % self.minutes_per_day != 0);
        let mut day = anchor;
        while (1_721_426..=5_373_484).contains(&day) {
            if self.working(day)? {
                remaining -= 1;
                if remaining == 0 {
                    return Ok(day);
                }
            }
            day += direction;
        }
        Err(fault("Task schedule is outside the supported date range"))
    }
}

/// One Task's effective working-day calendar, used to place it after its dependencies.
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
            return if self.0.working(day)? {
                Ok(day)
            } else {
                self.step(day, 1)
            };
        }
        let direction = steps.signum();
        let mut day = day;
        for _ in 0..steps.unsigned_abs() {
            loop {
                day += direction;
                if !(1_721_426..=5_373_484).contains(&day) {
                    return Err(fault("Task schedule is outside the supported date range"));
                }
                if self.0.working(day)? {
                    break;
                }
            }
        }
        Ok(day)
    }

    /// Find the start day that ends a Task of `duration` minutes on `due`.
    pub(super) fn start_for_due(&self, due: i64, duration: i64) -> Result<i64, ReadError> {
        self.0.shift(due, duration, -1)
    }
}

/// Convert an ISO date to a whole day number for dependency calculations.
pub(super) fn date_day(connection: &Connection, date: &str) -> Result<i64, ReadError> {
    day_number(connection, date)
}

/// Convert a whole day number back to an ISO date for dependency calculations.
pub(super) fn day_date(connection: &Connection, day: i64) -> Result<String, ReadError> {
    day_text(connection, day)
}

/// Load calendar data only when a mutation actually needs date calculations.
fn calendar<'a>(
    cached: &'a mut Option<Calendar>,
    schema: &Schema,
    transaction: &Transaction<'_>,
    task_id: i64,
) -> Result<&'a Calendar, ReadError> {
    if cached.is_none() {
        *cached = Some(Calendar::load(schema, transaction, task_id)?);
    }
    cached
        .as_ref()
        .ok_or_else(|| fault("Task calendar could not be loaded"))
}

/// Which Task schedule field to recalculate when workday rules change.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum RecalculateMode {
    DueDate,
    Duration,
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
    let has_settings: bool = transaction.query_row(
        "SELECT COUNT(*) = 2 FROM sqlite_master WHERE type = 'table' AND name IN \
         ('_fake_sg_site_preferences', '_fake_sg_global_workday_rules')",
        [],
        |row| row.get(0),
    )?;
    if !has_settings {
        return Err(fault("Task scheduling requires cloned workday settings"));
    }
    let complete: bool = transaction
        .query_row(
            "SELECT value = 1 FROM _fake_sg_site_preferences WHERE name = 'workday_rules_complete'",
            [],
            |row| row.get(0),
        )
        .optional()?
        .ok_or_else(|| fault("Task scheduling requires complete workday settings"))?;
    if !complete {
        return Err(fault(
            "Task scheduling requires a full-data clone of workday rules",
        ));
    }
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

/// Recalculate active tasks affected by a workday rule using the requested schedule mode.
pub(super) fn recalculate_rule_with_mode(
    schema: &Schema,
    transaction: &Transaction<'_>,
    rule_id: i64,
    active: bool,
    mode: RecalculateMode,
) -> Result<Vec<i64>, ReadError> {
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
    let [start, due, duration, milestone] =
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
    let required_column = match mode {
        RecalculateMode::DueDate => duration,
        RecalculateMode::Duration => due,
    };
    let mut statement = transaction.prepare(&format!(
        "SELECT t.id FROM \"Task\" t WHERE (?1 IS NULL OR t.{} = ?1) AND {assignee_filter} \
         AND t.{} IS NOT NULL AND t.{} IS NOT NULL AND t.{} IS NOT 1 \
         AND NOT EXISTS (SELECT 1 FROM _fake_sg_retired_entities r WHERE r.entity_type = 'Task' AND r.entity_id = t.id) \
         ORDER BY t.id",
        schema::quote(task_project), schema::quote(start), schema::quote(required_column), schema::quote(milestone)
    ))?;
    let tasks = statement
        .query_map(params![project_id, user_id], |row| row.get::<_, i64>(0))?
        .collect::<Result<Vec<i64>, _>>()?;
    let mut changed = Vec::new();
    for id in tasks {
        let fields = [json!({"field_name": "task_assignees"})];
        let before = snapshot(task, transaction, id, &fields)?
            .ok_or_else(|| fault("Task schedule storage is unavailable"))?;
        let relevant = match (&before.start, &before.due) {
            (Some(start), Some(due)) => {
                (day_number(transaction, start)?..=day_number(transaction, due)?).any(|day| {
                    (day + 1).rem_euclid(7) == weekday
                        && rule_start.is_none_or(|start| day >= start)
                        && rule_end.is_none_or(|end| day <= end)
                })
            }
            _ => true,
        };
        if !relevant {
            continue;
        }
        let updated = match mode {
            RecalculateMode::DueDate => {
                recalculate_assigned_task(schema, task, transaction, id, before)?
            }
            RecalculateMode::Duration => {
                recalculate_duration_task(schema, task, transaction, id, &before)?
            }
        };
        if updated {
            changed.push(id);
        }
    }
    Ok(changed)
}

/// Recalculate a scheduled Task's duration (and splits, if any) while preserving its date span.
fn recalculate_duration_task(
    schema: &Schema,
    task: &Entity,
    transaction: &Transaction<'_>,
    id: i64,
    before: &Snapshot,
) -> Result<bool, ReadError> {
    let [start_col, due_col, duration_col, _] =
        columns(task).ok_or_else(|| fault("Task schedule storage is unavailable"))?;
    let split_col = task
        .fields
        .get("splits")
        .and_then(|field| field.storage.scalar_column())
        .ok_or_else(|| fault("Task split storage is unavailable"))?;
    let counts_col = task
        .fields
        .get("split_durations")
        .and_then(|field| field.storage.scalar_column())
        .ok_or_else(|| fault("Task split storage is unavailable"))?;
    let stored_splits: Option<String> = transaction.query_row(
        &format!(
            "SELECT {} FROM \"Task\" WHERE id = ?1",
            schema::quote(split_col)
        ),
        [id],
        |row| row.get(0),
    )?;
    let calendar = Calendar::load(schema, transaction, id)?;
    if let Some(stored) = stored_splits {
        let raw_segments: Vec<Value> =
            serde_json::from_str(&stored).map_err(|error| ReadError::Internal(Box::new(error)))?;
        let mut live: Vec<(i64, i64)> = Vec::new();
        for segment in &raw_segments {
            let start = segment
                .get("start")
                .and_then(Value::as_str)
                .ok_or_else(|| fault("Invalid stored Task splits"))?;
            let end = segment
                .get("end")
                .and_then(Value::as_str)
                .ok_or_else(|| fault("Invalid stored Task splits"))?;
            let start_day = day_number(transaction, start)?;
            let end_day = day_number(transaction, end)?;
            if calendar.duration(start_day, end_day)? > 0 {
                live.push((start_day, end_day));
            }
        }
        if live.is_empty() {
            return Ok(transaction.execute(
                &format!(
                    "UPDATE \"Task\" SET {} = NULL, {} = NULL, {} = 0 WHERE id = ?1",
                    schema::quote(split_col),
                    schema::quote(counts_col),
                    schema::quote(duration_col),
                ),
                [id],
            )? != 0);
        }
        let mut merged_segments: Vec<(i64, i64)> = Vec::new();
        let mut merged_any = false;
        for (seg_start, seg_end) in live {
            if let Some(prev) = merged_segments.last_mut()
                && calendar.duration(prev.1 + 1, seg_start - 1)? == 0
            {
                prev.1 = seg_end;
                merged_any = true;
                continue;
            }
            merged_segments.push((seg_start, seg_end));
        }
        if merged_segments.len() == 1 {
            let (s, e) = merged_segments[0];
            let start_text = day_text(transaction, s)?;
            let due_text = day_text(transaction, e)?;
            let duration = calendar.duration(s, e)?;
            return Ok(transaction.execute(
                &format!(
                    "UPDATE \"Task\" SET {} = NULL, {} = NULL, {} = ?1, {} = ?2, {} = ?3 WHERE id = ?4",
                    schema::quote(split_col),
                    schema::quote(counts_col),
                    schema::quote(start_col),
                    schema::quote(due_col),
                    schema::quote(duration_col),
                ),
                params![start_text, due_text, duration, id],
            )? != 0);
        }
        let mut counts = Vec::with_capacity(merged_segments.len() * 2 - 1);
        let mut total_minutes = 0i64;
        for (index, &(seg_start, seg_end)) in merged_segments.iter().enumerate() {
            if index > 0 {
                let prev_end = merged_segments[index - 1].1;
                let gap_days =
                    calendar.duration(prev_end + 1, seg_start - 1)? / calendar.minutes_per_day;
                counts.push(gap_days);
            }
            let seg_minutes = calendar.duration(seg_start, seg_end)?;
            total_minutes = total_minutes
                .checked_add(seg_minutes)
                .ok_or_else(|| fault("Task duration is too large"))?;
            counts.push(seg_minutes / calendar.minutes_per_day);
        }
        let final_segments = if merged_any {
            let mut rebuilt = Vec::with_capacity(merged_segments.len());
            let mut seg_start = merged_segments[0].0;
            for (index, days) in counts.iter().step_by(2).enumerate() {
                let minutes = days
                    .checked_mul(calendar.minutes_per_day)
                    .ok_or_else(|| fault("Task duration is too large"))?;
                let end = calendar.shift(seg_start, minutes, 1)?;
                rebuilt.push(json!({
                    "start": day_text(transaction, seg_start)?,
                    "end": day_text(transaction, end)?,
                }));
                if let Some(gap) = counts.get(index * 2 + 1) {
                    let gap_minutes = gap
                        .checked_mul(calendar.minutes_per_day)
                        .ok_or_else(|| fault("Task duration is too large"))?;
                    seg_start = if gap_minutes == 0 {
                        end + 1
                    } else {
                        calendar.shift(end + 1, gap_minutes, 1)? + 1
                    };
                }
            }
            rebuilt
        } else {
            let mut kept = Vec::with_capacity(merged_segments.len());
            for &(seg_start, seg_end) in &merged_segments {
                kept.push(json!({
                    "start": day_text(transaction, seg_start)?,
                    "end": day_text(transaction, seg_end)?,
                }));
            }
            kept
        };
        let first_date = final_segments
            .first()
            .and_then(|segment| segment.get("start"))
            .and_then(Value::as_str)
            .ok_or_else(|| fault("Task split start date is unavailable"))?;
        let last_date = final_segments
            .last()
            .and_then(|segment| segment.get("end"))
            .and_then(Value::as_str)
            .ok_or_else(|| fault("Task split end date is unavailable"))?;
        let serialized = serde_json::to_string(&final_segments)
            .map_err(|error| ReadError::Internal(Box::new(error)))?;
        let serialized_counts =
            serde_json::to_string(&counts).map_err(|error| ReadError::Internal(Box::new(error)))?;
        return Ok(transaction.execute(
            &format!(
                "UPDATE \"Task\" SET {splits} = ?1, {counts} = ?2, {start} = ?3, {due} = ?4, {duration} = ?5 \
                 WHERE id = ?6 AND ({splits} IS NOT ?1 OR {counts} IS NOT ?2 OR {start} IS NOT ?3 OR {due} IS NOT ?4 OR {duration} IS NOT ?5)",
                splits = schema::quote(split_col),
                counts = schema::quote(counts_col),
                start = schema::quote(start_col),
                due = schema::quote(due_col),
                duration = schema::quote(duration_col),
            ),
            params![serialized, serialized_counts, first_date, last_date, total_minutes, id],
        )? != 0);
    }
    let (Some(start), Some(due)) = (&before.start, &before.due) else {
        return Ok(false);
    };
    let start_day = day_number(transaction, start)?;
    let due_day = day_number(transaction, due)?;
    if due_day < start_day {
        return Ok(false);
    }
    let duration = calendar.duration(start_day, due_day)?;
    Ok(transaction.execute(
        &format!(
            "UPDATE \"Task\" SET {duration} = ?1 WHERE id = ?2 AND {duration} IS NOT ?1",
            duration = schema::quote(duration_col),
        ),
        params![duration, id],
    )? != 0)
}

/// Recalculate active Tasks linked to an assignee after their retirement state changes.
pub(super) fn recalculate_user(
    schema: &Schema,
    transaction: &Transaction<'_>,
    user_id: i64,
) -> Result<Vec<i64>, ReadError> {
    let Some(task) = schema.entities.get("Task") else {
        return Ok(Vec::new());
    };
    let Some(field) = task.fields.get("task_assignees") else {
        return Ok(Vec::new());
    };
    let route = super::read::multi_route(schema, "Task", "task_assignees", field)?;
    let mut statement = transaction.prepare(&format!(
        "SELECT DISTINCT t.id FROM \"Task\" t JOIN {} c
         ON c.{} = 'Task' AND c.{} = t.id
         WHERE c.{} = 'HumanUser' AND c.{} = ?1
         AND NOT EXISTS (SELECT 1 FROM _fake_sg_retired_entities r
             WHERE (r.entity_type = 'Task' AND r.entity_id = t.id)
                OR (r.entity_type = ?2 AND r.entity_id = c.id))",
        super::read::route_source(&route),
        schema::quote(route.source_type),
        schema::quote(route.source_id),
        schema::quote(route.target_type),
        schema::quote(route.target_id),
    ))?;
    let ids = statement
        .query_map(params![user_id, route.join], |row| row.get::<_, i64>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    drop(statement);
    let mut changed = Vec::new();
    for id in ids {
        let fields = [json!({"field_name": "task_assignees"})];
        let before = snapshot(task, transaction, id, &fields)?
            .ok_or_else(|| fault("Task schedule storage is unavailable"))?;
        if before.start.is_none() || before.duration.is_none() || before.milestone == Some(true) {
            continue;
        }
        if recalculate_assigned_task(schema, task, transaction, id, before)? {
            changed.push(id);
        }
    }
    Ok(changed)
}

/// Reflow one scheduled Task after its effective assignee calendar changes.
fn recalculate_assigned_task(
    schema: &Schema,
    task: &Entity,
    transaction: &Transaction<'_>,
    id: i64,
    before: Snapshot,
) -> Result<bool, ReadError> {
    let split_column = task
        .fields
        .get("splits")
        .and_then(|field| field.storage.scalar_column())
        .ok_or_else(|| fault("Task split storage is unavailable"))?;
    let split: bool = transaction.query_row(
        &format!(
            "SELECT {} IS NOT NULL FROM \"Task\" WHERE id = ?1",
            schema::quote(split_column)
        ),
        [id],
        |row| row.get(0),
    )?;
    if split {
        let current = Calendar::load(schema, transaction, id)?;
        reflow_rule_splits(schema, task, transaction, id, &before, &current)
    } else {
        let fields = [json!({"field_name": "task_assignees"})];
        apply(schema, task, transaction, id, &fields, before, true)
    }
}

/// Rebuild split dates from their working-day counts after a calendar change.
fn reflow_rule_splits(
    schema: &Schema,
    entity: &Entity,
    transaction: &Transaction<'_>,
    id: i64,
    before: &Snapshot,
    calendar: &Calendar,
) -> Result<bool, ReadError> {
    let counts = split_counts(entity, transaction, id)?;
    let start = before
        .start
        .as_deref()
        .ok_or_else(|| fault("Task split start date is unavailable"))?;
    let mut start = day_number(transaction, start)?;
    let mut segments = Vec::new();
    for (index, days) in counts.iter().step_by(2).enumerate() {
        let minutes = days
            .checked_mul(calendar.minutes_per_day)
            .ok_or_else(|| fault("Task duration is too large"))?;
        let end = calendar.shift(start, minutes, 1)?;
        segments.push(
            json!({"start": day_text(transaction, start)?, "end": day_text(transaction, end)?}),
        );
        if let Some(gap) = counts.get(index * 2 + 1) {
            let minutes = gap
                .checked_mul(calendar.minutes_per_day)
                .ok_or_else(|| fault("Task duration is too large"))?;
            start = if minutes == 0 {
                end + 1
            } else {
                calendar.shift(end + 1, minutes, 1)? + 1
            };
        }
    }
    set_splits(
        schema,
        entity,
        transaction,
        id,
        before,
        &Value::Array(segments),
    )
}

/// Shift a schedule date, avoiding calendar lookups for zero or negative durations.
fn shift(
    cached: &mut Option<Calendar>,
    schema: &Schema,
    transaction: &Transaction<'_>,
    task_id: i64,
    day: i64,
    duration: i64,
    direction: i64,
) -> Result<i64, ReadError> {
    if duration <= 0 {
        return Ok(day);
    }
    calendar(cached, schema, transaction, task_id)?.shift(day, duration, direction)
}

/// Read and validate alternating segment and gap lengths from a split Task.
fn split_counts(
    entity: &Entity,
    transaction: &Transaction<'_>,
    id: i64,
) -> Result<Vec<i64>, ReadError> {
    let column = entity
        .fields
        .get("split_durations")
        .and_then(|field| field.storage.scalar_column())
        .ok_or_else(|| fault("Task split storage is unavailable"))?;
    let stored: Option<String> = transaction.query_row(
        &format!(
            "SELECT {} FROM \"Task\" WHERE id = ?1",
            schema::quote(column)
        ),
        [id],
        |row| row.get(0),
    )?;
    let stored = stored.ok_or_else(|| fault("Task split durations are unavailable"))?;
    let values: Vec<i64> =
        serde_json::from_str(&stored).map_err(|error| ReadError::Internal(Box::new(error)))?;
    if values.len() < 3 || values.len().is_multiple_of(2) || values.iter().any(|count| *count < 0) {
        return Err(fault("Invalid stored Task split durations"));
    }
    Ok(values)
}

/// Preserve the update CRUD envelope for a rejected Task split.
fn split_fault(detail: impl std::fmt::Display) -> ReadError {
    super::fault::crud_failure(
        "update",
        5,
        format!("Update failed for [Task.splits]: {detail}"),
    )
}

/// Attribute split recalculation failures to the scheduling field being updated.
fn relabel_split_fault(error: ReadError, field: &str) -> ReadError {
    let replace = |text: &str| text.replace("[Task.splits]", &format!("[Task.{field}]"));
    match error {
        ReadError::Fault(message) => ReadError::Fault(replace(&message)),
        ReadError::Structured(mut fault) => {
            fault.message = replace(&fault.message);
            fault.summary = fault.summary.map(|summary| replace(&summary));
            ReadError::Structured(fault)
        }
        error => error,
    }
}

/// Apply explicit split segments or remove an existing split without guessing other updates.
fn set_splits(
    schema: &Schema,
    entity: &Entity,
    transaction: &Transaction<'_>,
    id: i64,
    original: &Snapshot,
    value: &Value,
) -> Result<bool, ReadError> {
    let columns = [
        "start_date",
        "due_date",
        "duration",
        "milestone",
        "splits",
        "split_durations",
    ]
    .map(|name| {
        entity
            .fields
            .get(name)
            .and_then(|field| field.storage.scalar_column())
    });
    let [
        Some(start),
        Some(due),
        Some(duration),
        Some(milestone),
        Some(splits),
        Some(split_durations),
    ] = columns
    else {
        return Err(fault("Task split storage is unavailable"));
    };
    let [start, due, duration, milestone, splits, split_durations] =
        [start, due, duration, milestone, splits, split_durations].map(schema::quote);
    let old_splits: Option<String> = transaction.query_row(
        &format!("SELECT {splits} FROM \"Task\" WHERE id = ?1"),
        [id],
        |row| row.get(0),
    )?;
    let segments = match value {
        Value::Null => &[][..],
        Value::Array(values) => values.as_slice(),
        Value::Object(object) if object.is_empty() => &[][..],
        Value::Object(_) => {
            return Err(split_fault("no implicit conversion of String into Integer"));
        }
        _ => {
            return Err(ReadError::Fault(format!(
                "API update() Task.splits expected [Hash,\n ActiveSupport::HashWithIndifferentAccess,\n ActionDispatch::Http::Parameters,\n ActionDispatch::Http::ParamsHashWithIndifferentAccess,\n Array,\n NilClass] data type(s) but got {}:\n{}",
                super::write::ruby_class(value),
                super::read::ruby_value(value)
            )));
        }
    };
    if original.milestone == Some(true) && !value.is_null() {
        return Ok(false);
    }
    if segments.len() < 2 {
        if old_splits.is_none() {
            return Ok(false);
        }
        let adjusted_due = match (&original.start, original.duration) {
            (Some(start), Some(duration)) => {
                let anchor = day_number(transaction, start)?;
                let target = shift(&mut None, schema, transaction, id, anchor, duration, 1)?;
                Some(day_text(transaction, target)?)
            }
            _ => original.due.clone(),
        };
        return Ok(transaction.execute(
            &format!("UPDATE \"Task\" SET {splits} = NULL, {split_durations} = NULL, {start} = ?1, {due} = ?2, {duration} = ?3 WHERE id = ?4"),
            params![original.start, adjusted_due, original.duration, id],
        )? != 0);
    }
    let calendar = Calendar::load(schema, transaction, id)?;
    let mut previous_end = None;
    let mut split_days = Vec::new();
    let mut total = 0i64;
    let mut first_date = None;
    let mut last_date = None;
    for (index, segment) in segments.iter().enumerate() {
        let start_text = segment
            .get("start")
            .and_then(Value::as_str)
            .ok_or_else(|| split_fault("undefined method '<' for nil"))?;
        let end_text = segment
            .get("end")
            .and_then(Value::as_str)
            .ok_or_else(|| split_fault("undefined method '<' for nil"))?;
        if !valid_date(start_text) || !valid_date(end_text) {
            return Err(split_fault("invalid date"));
        }
        let start_day = day_number(transaction, start_text)?;
        let end_day = day_number(transaction, end_text)?;
        if end_day < start_day {
            return Err(split_fault(format!(
                "The end date in split date segment {} is earlier than it's start date. Task: {id}",
                index + 1
            )));
        }
        if let Some(previous) = previous_end {
            if start_day <= previous {
                return Err(split_fault(format!(
                    "The start date in split segment {} comes before the end date of the previous segment. Task: {id}",
                    index + 1
                )));
            }
            if start_day == previous + 1 {
                return Err(split_fault(format!(
                    "The start date in split segment {} is only one calendar day away from  the end date of the previous segment. There must be calendar days between split segments.  Task: {id}",
                    index + 1
                )));
            }
            split_days
                .push(calendar.duration(previous + 1, start_day - 1)? / calendar.minutes_per_day);
        }
        let minutes = calendar.duration(start_day, end_day)?;
        if minutes == 0
            && !crate::preferences::SitePreferences::load(transaction)?
                .enable_task_splits_with_zero_duration()
        {
            return Err(split_fault(format!(
                "The split date segment {} has 0 working days. Task: {id}",
                index + 1
            )));
        }
        total = total
            .checked_add(minutes)
            .ok_or_else(|| fault("Task duration is too large"))?;
        split_days.push(minutes / calendar.minutes_per_day);
        first_date.get_or_insert(start_text);
        last_date = Some(end_text);
        previous_end = Some(end_day);
    }
    let serialized =
        serde_json::to_string(value).map_err(|error| ReadError::Internal(Box::new(error)))?;
    let durations =
        serde_json::to_string(&split_days).map_err(|error| ReadError::Internal(Box::new(error)))?;
    Ok(transaction.execute(
        &format!("UPDATE \"Task\" SET {splits} = ?1, {split_durations} = ?2, {start} = ?3, {due} = ?4, {duration} = ?5, {milestone} = 0 WHERE id = ?6 AND ({splits} IS NOT ?1 OR {split_durations} IS NOT ?2 OR {start} IS NOT ?3 OR {due} IS NOT ?4 OR {duration} IS NOT ?5 OR {milestone} IS NOT 0)"),
        params![serialized, durations, first_date, last_date, total, id],
    )? != 0)
}

/// Move or resize an existing split using its stored working-day segment counts.
fn edit_splits(
    schema: &Schema,
    entity: &Entity,
    transaction: &Transaction<'_>,
    id: i64,
    fields: &[Value],
    original: &Snapshot,
) -> Result<bool, ReadError> {
    let updates: Vec<_> = fields
        .iter()
        .filter(|field| {
            matches!(
                field.get("field_name").and_then(Value::as_str),
                Some("start_date" | "due_date" | "duration")
            )
        })
        .collect();
    if updates.len() > 1 {
        return edit_combined_splits(schema, entity, transaction, id, &updates, original);
    }
    if updates.len() != 1 {
        return Err(fault(
            "Combined Task scheduling with splits is not implemented",
        ));
    }
    let entry = updates[0];
    let name = entry
        .get("field_name")
        .and_then(Value::as_str)
        .ok_or_else(|| fault("Mutation field name is missing"))?;
    let value = entry
        .get("value")
        .ok_or_else(|| fault("Mutation field value is missing"))?;
    let split_column = entity
        .fields
        .get("splits")
        .and_then(|field| field.storage.scalar_column())
        .ok_or_else(|| fault("Task split storage is unavailable"))?;
    let counts_column = entity
        .fields
        .get("split_durations")
        .and_then(|field| field.storage.scalar_column())
        .ok_or_else(|| fault("Task split storage is unavailable"))?;
    let splits = schema::quote(split_column);
    let counts = schema::quote(counts_column);
    if value.is_null() {
        if name == "duration" {
            return Ok(false);
        }
        let duration_column = entity
            .fields
            .get("duration")
            .and_then(|field| field.storage.scalar_column())
            .ok_or_else(|| fault("Task duration storage is unavailable"))?;
        return Ok(transaction.execute(
            &format!(
                "UPDATE \"Task\" SET {splits} = NULL, {counts} = NULL, {} = ?1 WHERE id = ?2",
                schema::quote(duration_column)
            ),
            params![original.duration, id],
        )? != 0);
    }
    if name == "due_date" {
        let stored: String = transaction.query_row(
            &format!("SELECT {splits} FROM \"Task\" WHERE id = ?1"),
            [id],
            |row| row.get(0),
        )?;
        let mut segments: Vec<Value> =
            serde_json::from_str(&stored).map_err(|error| ReadError::Internal(Box::new(error)))?;
        let due = value
            .as_str()
            .ok_or_else(|| fault("Invalid Task due date"))?;
        let due_day = day_number(transaction, due)?;
        let mut last_index = None;
        let segment_count = segments.len();
        for (index, segment) in segments.iter_mut().enumerate() {
            let segment = segment
                .as_object_mut()
                .ok_or_else(|| fault("Invalid stored Task splits"))?;
            let start = segment
                .get("start")
                .and_then(Value::as_str)
                .ok_or_else(|| fault("Invalid stored Task splits"))?;
            let end = segment
                .get("end")
                .and_then(Value::as_str)
                .ok_or_else(|| fault("Invalid stored Task splits"))?;
            let start_day = day_number(transaction, start)?;
            let end_day = day_number(transaction, end)?;
            if due_day < start_day {
                if index == 0 {
                    last_index = Some(0);
                    break;
                }
                segment.insert("start".to_owned(), value.clone());
            }
            if due_day <= end_day || index + 1 == segment_count {
                segment.insert("end".to_owned(), value.clone());
                last_index = Some(index);
                break;
            }
        }
        let last_index = last_index.ok_or_else(|| fault("Invalid stored Task splits"))?;
        segments.truncate(last_index + 1);
        if segments.len() == 1 {
            let start = original
                .start
                .as_deref()
                .ok_or_else(|| fault("Task split start date is unavailable"))?;
            let start_day = day_number(transaction, start)?;
            let duration = Calendar::load(schema, transaction, id)?
                .duration(start_day.min(due_day), start_day.max(due_day))?;
            let duration_column = entity
                .fields
                .get("duration")
                .and_then(|field| field.storage.scalar_column())
                .ok_or_else(|| fault("Task duration storage is unavailable"))?;
            return Ok(transaction.execute(
                &format!(
                    "UPDATE \"Task\" SET {splits} = NULL, {counts} = NULL, {} = ?1 WHERE id = ?2",
                    schema::quote(duration_column)
                ),
                params![duration, id],
            )? != 0);
        }
        return set_splits(
            schema,
            entity,
            transaction,
            id,
            original,
            &Value::Array(segments),
        )
        .map_err(|error| relabel_split_fault(error, "due_date"));
    }
    let values = split_counts(entity, transaction, id)?;
    let calendar = Calendar::load(schema, transaction, id)?;
    let (start, duration, remaining) = if name == "start_date" {
        let start = value
            .as_str()
            .ok_or_else(|| fault("Invalid Task start date"))?;
        // A split without a stored duration still moves its stored working-day segments.
        let duration = match original.duration {
            Some(duration) => duration,
            None => values
                .iter()
                .step_by(2)
                .try_fold(0i64, |total, days| total.checked_add(*days))
                .and_then(|days| days.checked_mul(calendar.minutes_per_day))
                .ok_or_else(|| fault("Task duration is too large"))?,
        };
        (start, duration, None)
    } else {
        let start = original
            .start
            .as_deref()
            .ok_or_else(|| fault("Task split start date is unavailable"))?;
        let duration = value
            .as_i64()
            .or_else(|| value.as_f64().map(|number| number as i64))
            .ok_or_else(|| fault("Invalid Task duration"))?;
        let days = if duration <= 0 {
            0
        } else {
            duration / calendar.minutes_per_day
                + i64::from(duration % calendar.minutes_per_day != 0)
        };
        (start, duration, Some(days))
    };
    let start_day = day_number(transaction, start)?;
    if remaining.is_some_and(|days| days <= values[0]) {
        let end = calendar.shift(start_day, duration, 1)?;
        let due = day_text(transaction, end)?;
        let [start_column, due_column, duration_column, _] =
            columns(entity).ok_or_else(|| fault("Task schedule storage is unavailable"))?;
        return Ok(transaction.execute(
            &format!(
                "UPDATE \"Task\" SET {splits} = NULL, {counts} = NULL, {} = ?1, {} = ?2, {} = ?3 WHERE id = ?4",
                schema::quote(start_column),
                schema::quote(due_column),
                schema::quote(duration_column)
            ),
            params![start, due, duration, id],
        )? != 0);
    }
    let mut segments = Vec::new();
    let mut segment_start = start_day;
    let mut remaining = remaining;
    for (index, count) in values.iter().step_by(2).enumerate() {
        let days = match remaining {
            Some(left) if index == values.len() / 2 => left,
            Some(left) => left.min(*count),
            None => *count,
        };
        let minutes = days
            .checked_mul(calendar.minutes_per_day)
            .ok_or_else(|| fault("Task duration is too large"))?;
        let end = calendar.shift(segment_start, minutes, 1)?;
        segments.push(json!({
            "start": day_text(transaction, segment_start)?,
            "end": day_text(transaction, end)?,
        }));
        if let Some(left) = &mut remaining {
            *left -= days;
            if *left <= 0 {
                break;
            }
        }
        if let Some(gap) = values.get(index * 2 + 1) {
            segment_start = if *gap > 0 {
                // The next segment starts the calendar day after the gap's last
                // working day, even when that day is not a working day.
                let gap_minutes = gap
                    .checked_mul(calendar.minutes_per_day)
                    .ok_or_else(|| fault("Task duration is too large"))?;
                calendar.shift(end + 1, gap_minutes, 1)? + 1
            } else {
                calendar.shift(end + 1, calendar.minutes_per_day, 1)?
            };
        }
    }
    let changed = set_splits(
        schema,
        entity,
        transaction,
        id,
        original,
        &Value::Array(segments),
    )
    .map_err(|error| relabel_split_fault(error, name))?;
    let duration_column = entity
        .fields
        .get("duration")
        .and_then(|field| field.storage.scalar_column())
        .ok_or_else(|| fault("Task duration storage is unavailable"))?;
    Ok((transaction.execute(
        &format!(
            "UPDATE \"Task\" SET {} = ?1 WHERE id = ?2 AND {} IS NOT ?1",
            schema::quote(duration_column),
            schema::quote(duration_column)
        ),
        params![duration, id],
    )? != 0)
        || changed)
}

/// Apply combined split edits in source order; the source timestamps even no-op requests.
fn edit_combined_splits(
    schema: &Schema,
    entity: &Entity,
    transaction: &Transaction<'_>,
    id: i64,
    updates: &[&Value],
    original: &Snapshot,
) -> Result<bool, ReadError> {
    let [start, due, duration, _] =
        columns(entity).ok_or_else(|| fault("Task schedule storage is unavailable"))?;
    let (start, due, duration) = (
        schema::quote(start),
        schema::quote(due),
        schema::quote(duration),
    );
    let supplied = |name| {
        updates.iter().find_map(|entry| {
            (entry.get("field_name").and_then(Value::as_str) == Some(name))
                .then(|| entry.get("value"))
                .flatten()
        })
    };
    let start_value = supplied("start_date");
    let due_value = supplied("due_date");
    let duration_value = supplied("duration");
    if start_value.is_some_and(Value::is_null) || due_value.is_some_and(Value::is_null) {
        let mut start_date = start_value
            .map(|value| value.as_str().map(str::to_owned))
            .unwrap_or_else(|| original.start.clone());
        let due_date = due_value
            .map(|value| value.as_str().map(str::to_owned))
            .unwrap_or_else(|| original.due.clone());
        let duration_minutes = if start_value.is_some() && due_value.is_some() {
            original.duration
        } else if let Some(value) = duration_value {
            if value.is_null() {
                None
            } else {
                Some(
                    value
                        .as_i64()
                        .or_else(|| value.as_f64().map(|number| number as i64))
                        .ok_or_else(|| fault("Invalid Task duration"))?,
                )
            }
        } else {
            original.duration
        };
        if start_date.is_none()
            && (due_value.is_some() || duration_value.is_some())
            && let (Some(due_date), Some(duration)) = (&due_date, duration_minutes)
        {
            let day = day_number(transaction, due_date)?;
            let target = shift(&mut None, schema, transaction, id, day, duration, -1)?;
            start_date = Some(day_text(transaction, target)?);
        }
        let split_column = entity
            .fields
            .get("splits")
            .and_then(|field| field.storage.scalar_column())
            .ok_or_else(|| fault("Task split storage is unavailable"))?;
        let counts_column = entity
            .fields
            .get("split_durations")
            .and_then(|field| field.storage.scalar_column())
            .ok_or_else(|| fault("Task split storage is unavailable"))?;
        transaction.execute(
            &format!(
                "UPDATE \"Task\" SET {start} = ?1, {due} = ?2, {duration} = ?3, {} = NULL, {} = NULL WHERE id = ?4",
                schema::quote(split_column),
                schema::quote(counts_column)
            ),
            params![start_date, due_date, duration_minutes, id],
        )?;
        return Ok(true);
    }
    transaction.execute(
        &format!("UPDATE \"Task\" SET {start} = ?1, {due} = ?2, {duration} = ?3 WHERE id = ?4"),
        params![original.start, original.due, original.duration, id],
    )?;
    let due_supplied = updates
        .iter()
        .any(|entry| entry.get("field_name").and_then(Value::as_str) == Some("due_date"));
    let duration_null = updates.iter().any(|entry| {
        entry.get("field_name").and_then(Value::as_str) == Some("duration")
            && entry.get("value").is_some_and(Value::is_null)
    });
    let order = if duration_null {
        [
            ("start_date", &start),
            ("duration", &duration),
            ("due_date", &due),
        ]
    } else {
        [
            ("duration", &duration),
            ("start_date", &start),
            ("due_date", &due),
        ]
    };
    for (name, column) in order {
        if name == "duration" && due_supplied {
            continue;
        }
        let Some(entry) = updates
            .iter()
            .find(|entry| entry.get("field_name").and_then(Value::as_str) == Some(name))
        else {
            continue;
        };
        let value = entry
            .get("value")
            .ok_or_else(|| fault("Mutation field value is missing"))?;
        let value = if value.is_null() {
            SqlValue::Null
        } else if name == "duration" {
            SqlValue::Integer(
                value
                    .as_i64()
                    .or_else(|| value.as_f64().map(|number| number as i64))
                    .ok_or_else(|| fault("Invalid Task duration"))?,
            )
        } else {
            SqlValue::Text(
                value
                    .as_str()
                    .ok_or_else(|| fault("Invalid Task schedule date"))?
                    .to_owned(),
            )
        };
        let one = [(*entry).clone()];
        let before = snapshot(entity, transaction, id, &one)?
            .ok_or_else(|| fault("Task schedule storage is unavailable"))?;
        transaction.execute(
            &format!("UPDATE \"Task\" SET {column} = ?1 WHERE id = ?2 AND {column} IS NOT ?1"),
            params![value, id],
        )?;
        apply(schema, entity, transaction, id, &one, before, false)?;
    }
    if !due_supplied && let Some(value) = duration_value {
        let value = if value.is_null() {
            SqlValue::Null
        } else {
            SqlValue::Integer(
                value
                    .as_i64()
                    .or_else(|| value.as_f64().map(|number| number as i64))
                    .ok_or_else(|| fault("Invalid Task duration"))?,
            )
        };
        transaction.execute(
            &format!("UPDATE \"Task\" SET {duration} = ?1 WHERE id = ?2"),
            params![value, id],
        )?;
    }
    Ok(true)
}

/// Apply source scheduling precedence after ordinary fields and milestone handling.
pub(super) fn apply(
    schema: &Schema,
    entity: &Entity,
    transaction: &Transaction<'_>,
    id: i64,
    fields: &[Value],
    mut schedule: Snapshot,
    recalculate_assignees: bool,
) -> Result<bool, ReadError> {
    let Some([start_column, due_column, duration_column, milestone_column]) = columns(entity)
    else {
        return Ok(false);
    };
    let has_field = |name| {
        fields
            .iter()
            .any(|field| field.get("field_name").and_then(Value::as_str) == Some(name))
    };
    if recalculate_assignees
        && !["start_date", "due_date", "duration", "splits"]
            .iter()
            .any(|name| has_field(name))
        && let Some(start) = schedule.start.clone()
    {
        if let Some(column) = entity
            .fields
            .get("splits")
            .and_then(|field| field.storage.scalar_column())
        {
            let has_splits: bool = transaction.query_row(
                &format!(
                    "SELECT {} IS NOT NULL FROM \"Task\" WHERE id = ?1",
                    schema::quote(column)
                ),
                [id],
                |row| row.get(0),
            )?;
            if has_splits {
                let calendar = Calendar::load(schema, transaction, id)?;
                return reflow_rule_splits(schema, entity, transaction, id, &schedule, &calendar);
            }
        }
        let entry = json!({"field_name": "start_date", "value": start});
        return apply(schema, entity, transaction, id, &[entry], schedule, false);
    }
    if (has_field("start_date") || has_field("splits"))
        && (!has_field("duration") || (has_field("start_date") && has_field("due_date")))
        && let Some(column) = entity
            .fields
            .get("splits")
            .and_then(|field| field.storage.scalar_column())
    {
        let has_splits: bool = transaction.query_row(
            &format!(
                "SELECT {} IS NOT NULL FROM \"Task\" WHERE id = ?1",
                schema::quote(column)
            ),
            [id],
            |row| row.get(0),
        )?;
        if has_splits {
            let days = split_counts(entity, transaction, id)?
                .iter()
                .step_by(2)
                .try_fold(0i64, |total, days| total.checked_add(*days))
                .ok_or_else(|| fault("Task duration is too large"))?;
            schedule.duration = Some(
                days.checked_mul(Calendar::load(schema, transaction, id)?.minutes_per_day)
                    .ok_or_else(|| fault("Task duration is too large"))?,
            );
        }
    }
    let split_value = fields.iter().find_map(|field| {
        (field.get("field_name").and_then(Value::as_str) == Some("splits"))
            .then(|| field.get("value"))
            .flatten()
    });
    let mut split_changed = false;
    if let Some(value) = split_value {
        split_changed = set_splits(schema, entity, transaction, id, &schedule, value)?;
        if !value.is_null() {
            return Ok(split_changed);
        }
        if split_changed {
            schedule.due = transaction.query_row(
                &format!(
                    "SELECT {} FROM \"Task\" WHERE id = ?1",
                    schema::quote(due_column)
                ),
                [id],
                |row| row.get(0),
            )?;
        }
        split_changed |= super::write::apply_milestone_schedule(entity, transaction, id, fields)?;
    }
    let milestone: Option<bool> = transaction.query_row(
        &format!(
            "SELECT {} FROM \"Task\" WHERE id = ?1",
            schema::quote(milestone_column)
        ),
        [id],
        |row| row.get(0),
    )?;
    if milestone == Some(true) {
        return Ok(split_changed);
    }
    if let Some(column) = entity
        .fields
        .get("splits")
        .and_then(|field| field.storage.scalar_column())
    {
        let splits: Option<String> = transaction.query_row(
            &format!(
                "SELECT {} FROM \"Task\" WHERE id = ?1",
                schema::quote(column)
            ),
            [id],
            |row| row.get(0),
        )?;
        if splits.is_some() {
            return edit_splits(schema, entity, transaction, id, fields, &schedule);
        }
    }
    let supplied = |name| {
        fields.iter().find_map(|field| {
            (field.get("field_name").and_then(Value::as_str) == Some(name))
                .then(|| field.get("value"))
                .flatten()
        })
    };
    let start = supplied("start_date");
    let due = supplied("due_date");
    let duration = supplied("duration");
    let mut cached_calendar: Option<Calendar> = None;
    if let Some(value) = duration.filter(|_| !(start.is_some() && due.is_some())) {
        schedule.duration = if value.is_null() {
            None
        } else {
            value
                .as_i64()
                .or_else(|| value.as_f64().map(|value| value as i64))
        };
        if let Some(duration) = schedule.duration {
            if let Some(start) = &schedule.start {
                let day = day_number(transaction, start)?;
                let target = shift(
                    &mut cached_calendar,
                    schema,
                    transaction,
                    id,
                    day,
                    duration,
                    1,
                )?;
                schedule.due = Some(day_text(transaction, target)?);
            } else if let Some(due) = &schedule.due {
                let day = day_number(transaction, due)?;
                let target = shift(
                    &mut cached_calendar,
                    schema,
                    transaction,
                    id,
                    day,
                    duration,
                    -1,
                )?;
                schedule.start = Some(day_text(transaction, target)?);
            }
        }
    }
    if let Some(value) = start {
        schedule.start = value.as_str().map(str::to_owned);
        if let Some(start) = &schedule.start {
            let start_day = day_number(transaction, start)?;
            if let Some(duration) = schedule.duration {
                let target = shift(
                    &mut cached_calendar,
                    schema,
                    transaction,
                    id,
                    start_day,
                    duration,
                    1,
                )?;
                schedule.due = Some(day_text(transaction, target)?);
            } else if let Some(due) = &schedule.due {
                let due_day = day_number(transaction, due)?;
                if start_day > due_day {
                    schedule.due = Some(start.clone());
                    schedule.duration = Some(0);
                } else {
                    schedule.duration = Some(
                        calendar(&mut cached_calendar, schema, transaction, id)?
                            .duration(start_day, due_day)?,
                    );
                }
            }
        }
    }
    if let Some(value) = due {
        schedule.due = value.as_str().map(str::to_owned);
        if let Some(due) = &schedule.due {
            let due_day = day_number(transaction, due)?;
            if let Some(start) = &schedule.start {
                let start_day = day_number(transaction, start)?;
                if due_day < start_day {
                    if let Some(duration) = schedule.duration {
                        let target = shift(
                            &mut cached_calendar,
                            schema,
                            transaction,
                            id,
                            due_day,
                            duration,
                            -1,
                        )?;
                        schedule.start = Some(day_text(transaction, target)?);
                    } else {
                        schedule.start = Some(due.clone());
                        schedule.duration = Some(0);
                    }
                } else {
                    schedule.duration = Some(
                        calendar(&mut cached_calendar, schema, transaction, id)?
                            .duration(start_day, due_day)?,
                    );
                }
            } else if let Some(duration) = schedule.duration {
                let target = shift(
                    &mut cached_calendar,
                    schema,
                    transaction,
                    id,
                    due_day,
                    duration,
                    -1,
                )?;
                schedule.start = Some(day_text(transaction, target)?);
            }
        }
    }
    Ok((transaction.execute(
        &format!(
            "UPDATE \"Task\" SET {start} = ?1, {due} = ?2, {duration} = ?3 \
             WHERE id = ?4 AND ({start} IS NOT ?1 OR {due} IS NOT ?2 OR {duration} IS NOT ?3)",
            start = schema::quote(start_column),
            due = schema::quote(due_column),
            duration = schema::quote(duration_column),
        ),
        params![schedule.start, schedule.due, schedule.duration, id],
    )? != 0)
        || split_changed)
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
    let has_global: bool = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = '_fake_sg_global_workday_rules')",
        [],
        |row| row.get(0),
    )?;
    if !has_global {
        return Err(fault("work_schedule_read requires cloned workday settings"));
    }
    let mut rules = Vec::new();
    load_global_rules(&connection, &mut rules)?;
    if project_id.is_some() || user_id.is_some() {
        let complete: bool = connection
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = '_fake_sg_site_preferences') \
                 AND COALESCE((SELECT value = 1 FROM _fake_sg_site_preferences WHERE name = 'workday_rules_complete'), 0)",
                [],
                |row| row.get(0),
            )?;
        if !complete {
            return Err(fault(
                "work_schedule_read for a project or user requires a full-data clone of workday rules",
            ));
        }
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
    default_recalculate_field: &str,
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
        None | Some(Value::Null) => {
            if default_recalculate_field == "duration" {
                RecalculateMode::Duration
            } else {
                RecalculateMode::DueDate
            }
        }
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
    }
    Ok(())
}
