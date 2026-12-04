//! Calculate Task schedules and explicit splits using cloned site calendar settings.

use rusqlite::{OptionalExtension, Transaction, params, types::Value as SqlValue};
use serde_json::{Value, json};

use super::read::{ReadError, valid_date};
use crate::schema::{self, Entity, Schema};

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
}

/// Calendar configuration required for a schedule calculation.
struct Calendar {
    minutes_per_day: i64,
    rules: Vec<Rule>,
    assignees: Vec<i64>,
}

/// Convert an ISO date to a whole Julian day, rejecting invalid stored dates.
fn day_number(transaction: &Transaction<'_>, date: &str) -> Result<i64, ReadError> {
    if !valid_date(date) {
        return Err(fault("Invalid stored Task scheduling date"));
    }
    Ok(transaction.query_row(
        "SELECT CAST(julianday(?1) + 0.5 AS INTEGER)",
        [date],
        |row| row.get(0),
    )?)
}

/// Convert a whole Julian day back to the supported ISO date range.
fn day_text(transaction: &Transaction<'_>, day: i64) -> Result<String, ReadError> {
    let date: Option<String> =
        transaction.query_row("SELECT date(?1 - 0.5)", [day], |row| row.get(0))?;
    date.filter(|date| valid_date(date))
        .ok_or_else(|| fault("Task schedule is outside the supported date range"))
}

/// Load recurring and date-bounded rules for one project or user.
fn scoped_rules(
    entity: &Entity,
    transaction: &Transaction<'_>,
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
    let mut statement = transaction.prepare(&format!(
        "SELECT w.{}, w.{}, w.{}, w.{}, w.{}, w.{} IS NOT NULL FROM \"WorkDayRule\" w \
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
                .map(|date| day_number(transaction, date))
                .transpose()?,
            end: end
                .as_deref()
                .map(|date| day_number(transaction, date))
                .transpose()?,
            precedence: row.get(4)?,
            scope: if row.get::<_, bool>(5)? { 3 } else { scope },
            user_id: (scope == 2).then_some(owners.0),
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
        let mut statement = transaction.prepare(
            "SELECT day_of_week, working, start_date, end_date, precedence FROM _fake_sg_global_workday_rules",
        )?;
        let mut rows = statement.query([])?;
        let mut rules = Vec::new();
        while let Some(row) = rows.next()? {
            let start: Option<String> = row.get(2)?;
            let end: Option<String> = row.get(3)?;
            rules.push(Rule {
                weekday: row.get(0)?,
                working: row.get(1)?,
                start: start
                    .as_deref()
                    .map(|date| day_number(transaction, date))
                    .transpose()?,
                end: end
                    .as_deref()
                    .map(|date| day_number(transaction, date))
                    .transpose()?,
                precedence: row.get(4)?,
                scope: 0,
                user_id: None,
            });
        }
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

    /// Resolve the highest precedence, preferring user and project rules on ties.
    fn working_for(&self, day: i64, user: Option<i64>) -> Result<bool, ReadError> {
        let weekday = (day + 1).rem_euclid(7);
        let mut matched: Option<((i64, i64), bool)> = None;
        for rule in &self.rules {
            if rule.user_id.is_some() && rule.user_id != user
                || rule.weekday != weekday
                || rule.start.is_some_and(|start| day < start)
                || rule.end.is_some_and(|end| day > end)
            {
                continue;
            }
            let priority = (rule.precedence, rule.scope);
            match matched {
                Some((precedence, _)) if precedence >= priority => {}
                _ => matched = Some((priority, rule.working)),
            }
        }
        match matched {
            Some((_, working)) => Ok(working),
            None => Err(fault("No workday rule for Task schedule date")),
        }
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

/// Recalculate active tasks affected by a scoped rule after its visibility changes.
pub(super) fn recalculate_rule(
    schema: &Schema,
    transaction: &Transaction<'_>,
    rule_id: i64,
    active: bool,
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
    let (project_id, user_id, weekday, working, precedence, rule_start, rule_end) = transaction
        .query_row(
            &format!(
                "SELECT {}, {}, {}, {}, {}, {}, {} FROM \"WorkDayRule\" WHERE id = ?1",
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
                ))
            },
        )?;
    if project_id.is_none() && user_id.is_none() {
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
        if active {
            transaction.execute(
                "INSERT INTO _fake_sg_global_workday_rules (day_of_week, working, start_date, end_date, precedence) VALUES (?1, ?2, ?3, ?4, ?5)",
                params![weekday, working, rule_start, rule_end, precedence],
            )?;
        } else {
            let removed = transaction.execute(
                "DELETE FROM _fake_sg_global_workday_rules WHERE rowid = \
                 (SELECT rowid FROM _fake_sg_global_workday_rules WHERE day_of_week = ?1 \
                  AND working = ?2 AND start_date IS ?3 AND end_date IS ?4 AND precedence = ?5 \
                  ORDER BY rowid LIMIT 1)",
                params![weekday, working, rule_start, rule_end, precedence],
            )?;
            if removed != 1 {
                return Err(fault(
                    "Site-wide workday rule is missing from the cloned calendar",
                ));
            }
        }
    }
    let task = schema
        .entities
        .get("Task")
        .ok_or_else(|| fault("Task schema is unavailable"))?;
    let [start, _, duration, milestone] =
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
        schema::quote(task_project), schema::quote(start), schema::quote(duration), schema::quote(milestone)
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
        if recalculate_assigned_task(schema, task, transaction, id, before)? {
            changed.push(id);
        }
    }
    Ok(changed)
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
    if values.len() < 3
        || values.len().is_multiple_of(2)
        || values.iter().enumerate().any(|(index, count)| {
            if index % 2 == 0 {
                *count <= 0
            } else {
                *count < 0
            }
        })
    {
        return Err(fault("Invalid stored Task split durations"));
    }
    Ok(values)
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
            return Err(fault(
                "API update() CRUD ERROR #5: Update failed for [Task.splits]: no implicit conversion of String into Integer",
            ));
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
        let start_text = segment.get("start").and_then(Value::as_str)
            .ok_or_else(|| fault("API update() CRUD ERROR #5: Update failed for [Task.splits]: undefined method '<' for nil"))?;
        let end_text = segment.get("end").and_then(Value::as_str)
            .ok_or_else(|| fault("API update() CRUD ERROR #5: Update failed for [Task.splits]: undefined method '<' for nil"))?;
        if !valid_date(start_text) || !valid_date(end_text) {
            return Err(fault(
                "API update() CRUD ERROR #5: Update failed for [Task.splits]: invalid date",
            ));
        }
        let start_day = day_number(transaction, start_text)?;
        let end_day = day_number(transaction, end_text)?;
        if end_day < start_day {
            return Err(ReadError::Fault(format!(
                "API update() CRUD ERROR #5: Update failed for [Task.splits]: The end date in split date segment {} is earlier than it's start date. Task: {id}",
                index + 1
            )));
        }
        if let Some(previous) = previous_end {
            if start_day <= previous {
                return Err(ReadError::Fault(format!(
                    "API update() CRUD ERROR #5: Update failed for [Task.splits]: The start date in split segment {} comes before the end date of the previous segment. Task: {id}",
                    index + 1
                )));
            }
            if start_day == previous + 1 {
                return Err(ReadError::Fault(format!(
                    "API update() CRUD ERROR #5: Update failed for [Task.splits]: The start date in split segment {} is only one calendar day away from  the end date of the previous segment. There must be calendar days between split segments.  Task: {id}",
                    index + 1
                )));
            }
            split_days
                .push(calendar.duration(previous + 1, start_day - 1)? / calendar.minutes_per_day);
        }
        let minutes = calendar.duration(start_day, end_day)?;
        if minutes == 0 {
            return Err(ReadError::Fault(format!(
                "API update() CRUD ERROR #5: Update failed for [Task.splits]: The split date segment {} has 0 working days. Task: {id}",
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
        .map_err(|error| match error {
            ReadError::Fault(message) => {
                ReadError::Fault(message.replace("[Task.splits]", "[Task.due_date]"))
            }
            other => other,
        });
    }
    let values = split_counts(entity, transaction, id)?;
    let calendar = Calendar::load(schema, transaction, id)?;
    let (start, duration, remaining) = if name == "start_date" {
        let start = value
            .as_str()
            .ok_or_else(|| fault("Invalid Task start date"))?;
        let duration = original
            .duration
            .ok_or_else(|| fault("Moving splits without a duration is not implemented"))?;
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
            let gap_minutes = gap
                .checked_add(1)
                .and_then(|days| days.checked_mul(calendar.minutes_per_day))
                .ok_or_else(|| fault("Task duration is too large"))?;
            segment_start = calendar.shift(end + 1, gap_minutes, 1)?;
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
    .map_err(|error| match error {
        ReadError::Fault(message) => {
            ReadError::Fault(message.replace("[Task.splits]", &format!("[Task.{name}]")))
        }
        other => other,
    })?;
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
