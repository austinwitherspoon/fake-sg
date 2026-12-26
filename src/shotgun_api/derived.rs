//! Work out scalar fields that look stored but that Shotgun computes on read.
//!
//! A few read-only fields hold ordinary types (numbers, dates, checkboxes)
//! yet follow other records: a Tag's `usage` counts what it tags, a Project's
//! dates span its Phases, a Page's visit figures count its PageHits, and
//! per-caller fields depend on who asks. This module gives the SQL that
//! computes each one, so returned values, dotted paths, filters, sorts, and
//! summaries all agree. [`scalar_sql`] is the single entry point: it returns
//! the computing SQL for these fields and the stored column for the rest.
//!
//! It also covers the multi-entity fields whose links are worked out on read:
//! [`route`] narrows or builds the links behind `open_notes`, `sibling_tasks`,
//! and pipeline step columns, and every reader follows it like a stored route.
//!
//! `MAGIC_FIELDS.md` describes each field and how the reference server was
//! seen to compute it.

use serde_json::{Value, json};

use crate::schema::{self, Entity, Field, FieldType, Schema};

use super::read::{
    MultiRoute, ReadResult, connection_visibility, fault, multi_route, route_source, scalar_column,
    stored_route,
};

/// Count the days a Project lasts the way the source does, both ends included.
///
/// PostgreSQL's `age` splits the span into years, months, and days, and turning
/// that back into days takes a year as 365.25 days and a month as 30, so long
/// Projects come out a little off the calendar. Missing or malformed dates
/// give `None`.
pub(super) fn project_days(start: &str, end: &str) -> Option<i64> {
    let parts = |date: &str| -> Option<(i64, i64, i64)> {
        let mut parts = date.splitn(3, '-').map(|part| part.parse().ok());
        Some((parts.next()??, parts.next()??, parts.next()??))
    };
    let (start_year, start_month, start_day) = parts(start)?;
    let (end_year, end_month, end_day) = parts(end)?;
    let mut months = (end_year - start_year) * 12 + end_month - start_month;
    let mut days = end_day - start_day;
    if days < 0 {
        // `age` borrows the length of the month the span starts in.
        months -= 1;
        days += match start_month {
            2 if start_year % 4 == 0 && (start_year % 100 != 0 || start_year % 400 == 0) => 29,
            2 => 28,
            4 | 6 | 9 | 11 => 30,
            _ => 31,
        };
    }
    let (years, months) = (months / 12, months % 12);
    Some(years * 1461 / 4 + months * 30 + days + 1)
}

/// Return SQL for one of a record's scalar fields, computed or stored.
///
/// `owner` names the entity type and `alias` is the SQL alias of its row.
pub(super) fn scalar_sql(
    schema: &Schema,
    owner: &str,
    entity: &Entity,
    name: &str,
    alias: &str,
) -> ReadResult<String> {
    if let Some(sql) = expression(schema, owner, name, alias)? {
        return Ok(sql);
    }
    Ok(format!(
        "{alias}.{}",
        schema::quote(scalar_column(entity, name)?)
    ))
}

/// Return the SQL that computes a field for the row aliased `alias`, or `None`
/// for fields with a stored value.
///
/// Fields that count records of a type this site's schema lacks read as if
/// there were none.
pub(super) fn expression(
    schema: &Schema,
    owner: &str,
    name: &str,
    alias: &str,
) -> ReadResult<Option<String>> {
    if let Some(sql) = super::user_state::expression(owner, name, alias) {
        return Ok(Some(sql));
    }
    Ok(Some(match (owner, name) {
        ("Project", "start_date") => phases(schema, alias, |start, _| format!("MIN({start})")),
        ("Project", "end_date") => phases(schema, alias, |_, end| format!("MAX({end})")),
        // There is no duration without Phases.
        ("Project", "duration") => phases(schema, alias, |start, end| {
            format!("fake_sg_project_days(MIN({start}), MAX({end}))")
        }),
        // A Project opens on its Tasks page unless the site picked another page.
        ("Project", "landing_page_url") => {
            let default =
                format!("'/page/project_default?entity_type=Task&project_id=' || {alias}.id");
            match stored(schema, owner, name) {
                Some(column) => format!("COALESCE({alias}.{column}, {default})"),
                None => format!("({default})"),
            }
        }
        ("Tag", "usage") => match schema.entities.get("Tagging") {
            Some(_) => tag_usage(schema, alias)?,
            None => "0".to_owned(),
        },
        ("Playlist", "external_share_count") => referencing(
            schema,
            "PlaylistShare",
            "playlist",
            owner,
            alias,
            "COUNT(*)",
        )
        .unwrap_or_else(|| "0".to_owned()),
        ("TaskTemplate", "task_count") => {
            referencing(schema, "Task", "task_template", owner, alias, "COUNT(*)")
                .unwrap_or_else(|| "0".to_owned())
        }
        ("Ticket", "time_logs_sum") => {
            let duration = stored(schema, "TimeLog", "duration");
            duration
                .and_then(|duration| {
                    let total = format!("COALESCE(SUM(r.{duration}), 0)");
                    referencing(schema, "TimeLog", "entity", owner, alias, &total)
                })
                .unwrap_or_else(|| "0".to_owned())
        }
        ("Task", "workload_assignee_count") => assignee_count(schema, alias)?,
        ("Page", "hits_last_month") => page_hits(
            schema,
            alias,
            "COUNT(*)",
            " AND r.{at} >= datetime('now', '-1 month')",
        )
        .unwrap_or_else(|| "0".to_owned()),
        ("Page", "last_accessed") => {
            page_hits(schema, alias, "MAX(r.{at})", "").unwrap_or_else(|| "NULL".to_owned())
        }
        ("Page", "accesses_by_current_user") => {
            page_hits(schema, alias, "COUNT(*)", BY_CALLER).unwrap_or_else(|| "0".to_owned())
        }
        ("Page", "last_accessed_by_current_user") => {
            page_hits(schema, alias, "MAX(r.{at})", BY_CALLER).unwrap_or_else(|| "NULL".to_owned())
        }
        ("Page", "current_user_can_see") => "1".to_owned(),
        // fake-sg has no Autodesk accounts, so nobody has been invited to one.
        ("HumanUser", "autodesk_account_status") => "'Not invited'".to_owned(),
        ("HumanUser", "autodesk_pat_assigned") => "0".to_owned(),
        _ => return Ok(None),
    }))
}

/// Return a value the way Shotgun writes a few computed fields.
///
/// It returns a TaskTemplate's `task_count` as text although the field is a
/// number, and a Project's landing page as a bare path although the field is
/// a URL. `None` means the value is decoded by its field type as usual.
pub(super) fn present(owner: &str, name: &str, value: &rusqlite::types::Value) -> Option<Value> {
    use rusqlite::types::Value as SqlValue;
    match (owner, name, value) {
        ("TaskTemplate", "task_count", SqlValue::Integer(count)) => Some(json!(count.to_string())),
        ("Project", "landing_page_url", SqlValue::Text(path)) => {
            // Clones keep the source's text as a JSON string.
            Some(serde_json::from_str(path).unwrap_or_else(|_| json!(path)))
        }
        _ => None,
    }
}

/// Tell whether Shotgun offers no summaries of a field because it works it out on read.
pub(super) fn unsummarizable(owner: &str, name: &str, field_type: Option<&FieldType>) -> bool {
    match (owner, name) {
        ("Playlist", "current_user_favorite") => false,
        (_, "image_source_entity" | "open_notes") | ("TaskTemplate", "task_count") => true,
        _ => field_type.is_some_and(|field_type| {
            field_type
                .metadata()
                .javascript
                .as_ref()
                .and_then(|javascript| javascript.get("is_aggregate"))
                == Some(&Value::Bool(true))
        }),
    }
}

/// Tell whether the reference server fails any read that follows a link further.
///
/// Its SQL for these computed links has no table to join, so dotted filters
/// through them fault and dotted returned fields are left out.
pub(super) fn unfollowable(owner: &str, name: &str) -> bool {
    matches!(
        (owner, name),
        ("Task", "sibling_tasks") | ("PublishedFile", "path_cache_storage")
    )
}

/// Return the pipeline Step ID a `step_<id>` column shows; 0 means any Step.
pub(super) fn step_column(name: &str) -> Option<i64> {
    let digits = name.strip_prefix("step_")?;
    digits
        .bytes()
        .all(|byte| byte.is_ascii_digit())
        .then(|| digits.parse().ok())
        .flatten()
}

/// Return the links of a multi-entity field that Shotgun works out on read.
///
/// `open_notes` keeps a record's Notes that aren't closed, `sibling_tasks`
/// finds every Task on the same entity (itself included), and pipeline step
/// columns, which only appear in dotted filters, hold the entity's Tasks on
/// that Step. `None` means the field shows its stored links.
pub(super) fn route<'a>(
    schema: &'a Schema,
    owner: &str,
    name: &str,
    link: &'a Field,
) -> ReadResult<Option<MultiRoute<'a>>> {
    if name == "open_notes" {
        let Some(status) = stored(schema, "Note", "sg_status_list") else {
            return Ok(None);
        };
        let mut route = stored_route(schema, owner, name, link)?;
        // A Note without a status is not open either.
        route.source = Some(format!(
            "(SELECT l.* FROM {} l WHERE EXISTS (SELECT 1 FROM \"Note\" n \
             WHERE n.id = l.{} AND n.{status} <> 'clsd'))",
            route_source(&route),
            schema::quote(route.target_id),
        ));
        return Ok(Some(route));
    }
    let step = match &link.data_type {
        FieldType::PivotColumn(_) => step_column(name),
        _ => None,
    };
    if step.is_none() && (owner, name) != ("Task", "sibling_tasks") {
        return Ok(None);
    }
    let (kind, id) = link_columns(schema, "Task", "entity")
        .ok_or_else(|| fault("Task entity storage is unavailable"))?;
    let source = if let Some(step) = step {
        let on_step = match link_columns(schema, "Task", "step") {
            Some((_, column)) if step != 0 => format!("o.{column} = {step}"),
            _ => "1".to_owned(),
        };
        format!(
            "(SELECT o.id AS id, o.{kind} AS source_type, o.{id} AS source_id, \
             'Task' AS target_type, o.id AS target_id FROM \"Task\" o WHERE {on_step})"
        )
    } else {
        format!(
            "(SELECT o.id AS id, 'Task' AS source_type, s.id AS source_id, \
             'Task' AS target_type, o.id AS target_id FROM \"Task\" s JOIN \"Task\" o \
             ON o.{kind} = s.{kind} AND o.{id} = s.{id})"
        )
    };
    Ok(Some(MultiRoute {
        join: "Task",
        symmetric: false,
        reverse_columns: Some(("source_type", "source_id")),
        source: Some(source),
        source_type: "source_type",
        source_id: "source_id",
        target_type: "target_type",
        target_id: "target_id",
    }))
}

/// Condition keeping only the calling user's PageHits.
const BY_CALLER: &str = " AND EXISTS (SELECT 1 FROM temp._fake_sg_actor a \
     WHERE a.entity_type = r.{user_type} AND a.entity_id = r.{user_id})";

/// Return a field's quoted scalar column when the schema stores one.
fn stored(schema: &Schema, owner: &str, name: &str) -> Option<String> {
    schema
        .entities
        .get(owner)?
        .fields
        .get(name)?
        .storage
        .scalar_column()
        .map(schema::quote)
}

/// Return a link field's quoted type and ID columns when the schema stores them.
fn link_columns(schema: &Schema, owner: &str, name: &str) -> Option<(String, String)> {
    schema
        .entities
        .get(owner)?
        .fields
        .get(name)?
        .storage
        .entity_columns()
        .map(|(kind, id)| (schema::quote(kind), schema::quote(id)))
}

/// Aggregate the active records of `kind` whose `link` field points at the row.
///
/// The records have the SQL alias `r`. Returns `None` when the schema has no
/// such type or link.
fn referencing(
    schema: &Schema,
    kind: &str,
    link: &str,
    owner: &str,
    alias: &str,
    aggregate: &str,
) -> Option<String> {
    let (type_column, id_column) = link_columns(schema, kind, link)?;
    Some(format!(
        "(SELECT {aggregate} FROM {} r WHERE r.{type_column} = '{owner}' AND r.{id_column} = {alias}.id{})",
        schema::quote(kind),
        active(&format!("'{kind}'"), "r.id"),
    ))
}

/// Return a condition that a record is not retired.
fn active(kind: &str, id: &str) -> String {
    format!(
        " AND NOT EXISTS (SELECT 1 FROM temp._fake_sg_retirement_state x \
         WHERE x.entity_type = {kind} AND x.entity_id = {id})"
    )
}

/// Aggregate the dates of a Project's active Phases; empty without any.
fn phases(schema: &Schema, alias: &str, aggregate: impl Fn(&str, &str) -> String) -> String {
    let columns = stored(schema, "Phase", "start_date").zip(stored(schema, "Phase", "end_date"));
    columns
        .and_then(|(start, end)| {
            let aggregate = aggregate(&format!("r.{start}"), &format!("r.{end}"));
            referencing(schema, "Phase", "project", "Project", alias, &aggregate)
        })
        .unwrap_or_else(|| "NULL".to_owned())
}

/// Aggregate a Page's PageHits.
///
/// `{at}`, `{user_type}`, and `{user_id}` in the aggregate and condition stand
/// for the PageHit's creation time and user columns.
fn page_hits(schema: &Schema, alias: &str, aggregate: &str, condition: &str) -> Option<String> {
    let at = stored(schema, "PageHit", "created_at")?;
    let (page_type, page_id) = link_columns(schema, "PageHit", "page")?;
    let (user_type, user_id) = link_columns(schema, "PageHit", "user")?;
    Some(
        format!(
            "(SELECT {aggregate} FROM \"PageHit\" r WHERE r.{page_type} = 'Page' \
             AND r.{page_id} = {alias}.id{condition})"
        )
        .replace("{at}", &at)
        .replace("{user_type}", &user_type)
        .replace("{user_id}", &user_id),
    )
}

/// Count the active records a Tag is on, across every tagged entity type.
fn tag_usage(schema: &Schema, alias: &str) -> ReadResult<String> {
    // Every `tags` field shares one connection, so any of them gives its columns.
    let route = schema.entities.iter().find_map(|(owner, entity)| {
        let field = entity.fields.get("tags")?;
        let route = multi_route(schema, owner, "tags", field).ok()?;
        (route.join == "Tagging").then_some(route)
    });
    Ok(match route {
        Some(route) => format!(
            "(SELECT COUNT(*) FROM {} c WHERE c.{} = 'Tag' AND c.{} = {alias}.id{}{})",
            schema::quote(route.join),
            schema::quote(route.target_type),
            schema::quote(route.target_id),
            active("'Tagging'", "c.id"),
            active(
                &format!("c.{}", schema::quote(route.source_type)),
                &format!("c.{}", schema::quote(route.source_id)),
            ),
        ),
        None => "0".to_owned(),
    })
}

/// Count the people assigned to a Task; Groups do not count, whoever is in them.
fn assignee_count(schema: &Schema, alias: &str) -> ReadResult<String> {
    let Some(field) = schema
        .entities
        .get("Task")
        .and_then(|task| task.fields.get("task_assignees"))
    else {
        return Ok("0".to_owned());
    };
    let route = multi_route(schema, "Task", "task_assignees", field)?;
    Ok(format!(
        "(SELECT COUNT(*) FROM {} c WHERE c.{} = 'Task' AND c.{} = {alias}.id AND c.{} = 'HumanUser'{})",
        route_source(&route),
        schema::quote(route.source_type),
        schema::quote(route.source_id),
        schema::quote(route.target_type),
        connection_visibility(&route, "c").replace(
            "_fake_sg_retired_entities",
            "temp._fake_sg_retirement_state"
        ),
    ))
}

#[cfg(test)]
mod tests {
    use super::project_days;

    /// Project durations match the reference server's for spans of every length.
    #[test]
    fn project_days_follow_postgres_age() {
        for (start, end, days) in [
            ("2026-12-06", "2026-12-22", 17),
            ("2026-12-06", "2027-02-01", 57),
            ("2026-11-20", "2027-02-01", 72),
            ("2026-12-06", "2027-11-01", 327),
            ("2020-01-01", "2022-01-01", 731),
            ("2020-01-01", "2023-01-05", 1100),
            ("2020-01-01", "2024-01-01", 1462),
            ("2020-01-01", "2026-01-01", 2192),
            ("2024-01-31", "2024-03-01", 32),
            ("2024-02-29", "2025-02-28", 359),
        ] {
            assert_eq!(project_days(start, end), Some(days), "{start} to {end}");
        }
    }
}
