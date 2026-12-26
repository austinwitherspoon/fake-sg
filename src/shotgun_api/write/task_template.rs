//! Apply a TaskTemplate to an entity, creating and refreshing its Tasks.
//!
//! Setting an entity's `task_template` to a new template, on create or
//! update, applies the template within the same write: every active Task of
//! the template (a Task whose own `task_template` names it) is copied onto
//! the entity, and the template's dependencies are recreated between the
//! copies. A copy links the entity and its project, records its template Task
//! in `template_task`, leaves `task_template` empty, and shares the template
//! Task's thumbnail. The reference copies every editable field, notes,
//! schedules, and custom fields included, and ignores the template's entity
//! type and projects.
//!
//! Setting the link to the value it already has does nothing. Setting it again
//! after another value (or none) re-applies the template: template Tasks with
//! an active copy (found by `template_task`) refresh that copy, and the rest
//! get new copies. A refresh copies only template values that are set (not
//! null, `false`, or empty), never status-list fields or thumbnails, adds
//! assignees only to a copy without any, and leaves dates and durations alone
//! on a copy that has a start or due date. The template's dependencies then
//! replace the upstream links of every copy whose links differ from them.
//! Copies of other templates and the entity's other Tasks are never touched, so
//! switching templates only adds Tasks.
//!
//! The reference reads template Tasks in an unspecified order, so copies of
//! Tasks with dependencies can be created in any order there; fake-sg always
//! works in template Task ID order.

use std::collections::BTreeMap;

use rusqlite::Transaction;
use serde_json::{Value, json};

use super::{create, fault, update};
use crate::schema::{self, FieldType, Schema};
use crate::shotgun_api::fault::{Fault, FaultKind};
use crate::shotgun_api::read::{ReadError, VisibilityMode, read_in_transaction};

/// Task fields a copy never takes from its template Task.
///
/// The copy gets its own links, identity, and timestamps; its dependencies
/// are recreated between copies, and its thumbnail is shared separately.
const NOT_COPIED: [&str; 14] = [
    "id",
    "project",
    "entity",
    "task_template",
    "template_task",
    "upstream_tasks",
    "downstream_tasks",
    "image",
    "filmstrip_image",
    "cached_display_name",
    "created_at",
    "created_by",
    "updated_at",
    "updated_by",
];

/// Schedule fields a refresh leaves alone when the copy already has dates.
const SCHEDULE_FIELDS: [&str; 3] = ["start_date", "due_date", "duration"];

/// Rows read in one page while collecting template Tasks and dependencies.
const PAGE_SIZE: i64 = 500;

/// Read the active `task_template` link of a record, if the type has one.
///
/// Tasks are skipped: their `task_template` makes them part of a template
/// rather than applying one.
pub(super) fn current_template(
    entity: &schema::Entity,
    transaction: &Transaction<'_>,
    name: &str,
    id: i64,
) -> Result<Option<i64>, ReadError> {
    if name == "Task" {
        return Ok(None);
    }
    let Some((type_column, id_column)) = entity
        .fields
        .get("task_template")
        .and_then(|field| field.storage.entity_columns())
    else {
        return Ok(None);
    };
    let link: Option<(Option<String>, Option<i64>)> = transaction
        .query_row(
            &format!(
                "SELECT {}, {} FROM {} WHERE id = ?1",
                schema::quote(type_column),
                schema::quote(id_column),
                schema::quote(name)
            ),
            [id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .map(Some)
        .or_else(|error| match error {
            rusqlite::Error::QueryReturnedNoRows => Ok(None),
            error => Err(error),
        })?;
    Ok(match link {
        Some((Some(kind), Some(template))) if kind == "TaskTemplate" => Some(template),
        _ => None,
    })
}

/// Apply a template after a write changed a record's `task_template` link.
///
/// `before` and `after` are the link's template IDs around the write; nothing
/// happens unless the link now names a different template than before.
pub(super) fn apply_if_changed(
    schema: &Schema,
    transaction: &Transaction<'_>,
    name: &str,
    id: i64,
    before: Option<i64>,
    after: Option<i64>,
) -> Result<(), ReadError> {
    match after {
        Some(template) if before != Some(template) => {
            apply(schema, transaction, name, id, template)
        }
        _ => Ok(()),
    }
}

/// Fault a Task create that puts a template Task in a project.
///
/// The REST API words the same validation fault "a task template" rather
/// than JSON-RPC's "a template task".
pub(super) fn check_template_task_create(name: &str, fields: &[Value]) -> Result<(), ReadError> {
    let has_value = |wanted: &str| {
        fields.iter().any(|entry| {
            entry.get("field_name").and_then(Value::as_str) == Some(wanted)
                && entry.get("value").is_some_and(|value| !value.is_null())
        })
    };
    if name == "Task" && has_value("task_template") && has_value("project") {
        return Err(ReadError::Structured(Box::new(Fault {
            code: 104,
            omit_rpc_code: false,
            message: "API create() Invalid Task: a template task may not have a project".to_owned(),
            summary: Some(
                "API create() Invalid Task: a task template may not have a project".to_owned(),
            ),
            field: None,
            detail: None,
            kind: FaultKind::Validation,
        })));
    }
    Ok(())
}

/// Copy or refresh every active Task of a template on one entity.
fn apply(
    schema: &Schema,
    transaction: &Transaction<'_>,
    name: &str,
    id: i64,
    template: i64,
) -> Result<(), ReadError> {
    let Some(task) = schema.entities.get("Task") else {
        return Ok(());
    };
    let copied = copied_fields(task);
    let mut read_fields = copied.clone();
    read_fields.push("image".to_owned());
    let template_link = json!({"type": "TaskTemplate", "id": template});
    let template_tasks = read_all(
        schema,
        transaction,
        "Task",
        vec![condition("task_template", template_link.clone())],
        &read_fields,
    )?;
    let owner = json!({"type": name, "id": id});
    let mut copies = BTreeMap::new();
    for row in read_all(
        schema,
        transaction,
        "Task",
        vec![condition("entity", owner.clone())],
        &["template_task", "start_date", "due_date", "task_assignees"].map(str::to_owned),
    )? {
        if let Some(source) = row.pointer("/template_task/id").and_then(Value::as_i64) {
            copies.entry(source).or_insert(row);
        }
    }
    let project = entity_project(schema, transaction, name, id)?;
    let mut created = BTreeMap::new();
    for source in &template_tasks {
        let Some(source_id) = source.get("id").and_then(Value::as_i64) else {
            continue;
        };
        if let Some(copy) = copies.get(&source_id) {
            refresh(schema, transaction, task, source, copy, &copied)?;
            if let Some(copy_id) = copy.get("id").and_then(Value::as_i64) {
                created.insert(source_id, copy_id);
            }
        } else {
            let copy_id = copy_task(
                schema,
                transaction,
                task,
                source,
                &copied,
                &owner,
                project.as_ref(),
            )?;
            created.insert(source_id, copy_id);
        }
    }
    copy_dependencies(schema, transaction, &template_link, &created)
}

/// List the Task fields a copy takes from its template Task, in schema order.
fn copied_fields(task: &schema::Entity) -> Vec<String> {
    task.fields
        .iter()
        .filter(|(field_name, field)| {
            !NOT_COPIED.contains(&field_name.as_str())
                && !super::rejects_as_read_only("Task", field_name, field, false)
                && field.official_schema().is_some()
        })
        .map(|(field_name, _)| field_name.clone())
        .collect()
}

/// Create one copy of a template Task on the entity and share its thumbnail.
fn copy_task(
    schema: &Schema,
    transaction: &Transaction<'_>,
    task: &schema::Entity,
    source: &Value,
    copied: &[String],
    owner: &Value,
    project: Option<&Value>,
) -> Result<i64, ReadError> {
    let mut fields = Vec::new();
    let mut push = |field_name: &str, value: Value| {
        fields.push(json!({"field_name": field_name, "value": value}));
    };
    for field_name in ["content", "sg_status_list"] {
        if copied.iter().any(|copied| copied == field_name) {
            push(
                field_name,
                source.get(field_name).cloned().unwrap_or(Value::Null),
            );
        }
    }
    push("entity", owner.clone());
    if let Some(project) = project {
        push("project", project.clone());
    }
    push(
        "template_task",
        json!({"type": "Task", "id": source.get("id").cloned().unwrap_or(Value::Null)}),
    );
    for field_name in copied {
        if matches!(field_name.as_str(), "content" | "sg_status_list") {
            continue;
        }
        if let Some(value) = source.get(field_name).filter(|value| is_set(value)) {
            push(field_name, link_values(value));
        }
    }
    let result = create(
        schema,
        transaction,
        &json!({"type": "Task", "fields": fields, "return_fields": ["id"]}),
        false,
    )?;
    let id = result
        .get("id")
        .and_then(Value::as_i64)
        .ok_or_else(|| fault("Copied Task has no ID"))?;
    share_image(task, transaction, source, id)?;
    Ok(id)
}

/// Refresh an existing copy from its template Task's set values.
fn refresh(
    schema: &Schema,
    transaction: &Transaction<'_>,
    task: &schema::Entity,
    source: &Value,
    copy: &Value,
    copied: &[String],
) -> Result<(), ReadError> {
    let Some(copy_id) = copy.get("id").and_then(Value::as_i64) else {
        return Ok(());
    };
    let dated = ["start_date", "due_date"]
        .iter()
        .any(|field_name| copy.get(*field_name).is_some_and(|value| !value.is_null()));
    let assigned = copy
        .get("task_assignees")
        .and_then(Value::as_array)
        .is_some_and(|assignees| !assignees.is_empty());
    let mut fields = Vec::new();
    for field_name in copied {
        let status = task
            .fields
            .get(field_name)
            .is_some_and(|field| matches!(field.data_type, FieldType::StatusList(_)));
        if status
            || (dated && SCHEDULE_FIELDS.contains(&field_name.as_str()))
            || (assigned && field_name == "task_assignees")
        {
            continue;
        }
        if let Some(value) = source.get(field_name).filter(|value| is_set(value)) {
            fields.push(json!({"field_name": field_name, "value": link_values(value)}));
        }
    }
    if fields.is_empty() {
        return Ok(());
    }
    update(
        schema,
        transaction,
        &json!({"type": "Task", "id": copy_id, "fields": fields}),
        false,
        false,
    )
    .map(|_| ())
}

/// Give the copies the same dependencies as their template Tasks.
///
/// A copy whose upstream links already match the template's, with their types
/// and offsets, keeps them. Any other copy loses all of its upstream links,
/// even those to Tasks outside the template, before the template's are added.
/// Links to other Tasks downstream stay.
fn copy_dependencies(
    schema: &Schema,
    transaction: &Transaction<'_>,
    template_link: &Value,
    copies: &BTreeMap<i64, i64>,
) -> Result<(), ReadError> {
    if !schema.entities.contains_key("TaskDependency") || copies.is_empty() {
        return Ok(());
    }
    let mut wanted: BTreeMap<i64, Vec<Link>> = BTreeMap::new();
    let mut order = Vec::new();
    for (task, link) in read_links(
        schema,
        transaction,
        condition("task.Task.task_template", template_link.clone()),
    )? {
        let (Some(task), Some(upstream)) = (copies.get(&task), copies.get(&link.upstream)) else {
            continue;
        };
        let link = Link {
            upstream: *upstream,
            ..link
        };
        wanted.entry(*task).or_default().push(link.clone());
        order.push((*task, link));
    }
    let copy_ids: Vec<Value> = copies.values().map(|id| json!(id)).collect();
    let mut existing: BTreeMap<i64, Vec<Link>> = BTreeMap::new();
    for (task, link) in read_links(
        schema,
        transaction,
        json!({"path": "task.Task.id", "relation": "in", "values": copy_ids}),
    )? {
        existing.entry(task).or_default().push(link);
    }
    let matches = |task: &i64| {
        let links = |all: &BTreeMap<i64, Vec<Link>>| all.get(task).cloned().unwrap_or_default();
        let (mine, theirs) = (links(&existing), links(&wanted));
        mine.len() == theirs.len() && theirs.iter().all(|link| mine.contains(link))
    };
    for task in copies.values() {
        if existing.contains_key(task) && !matches(task) {
            let fields = json!([{"field_name": "upstream_tasks", "value": []}]);
            update(
                schema,
                transaction,
                &json!({"type": "Task", "id": task, "fields": fields}),
                false,
                false,
            )?;
        }
    }
    for (task, link) in order {
        if matches(&task) {
            continue;
        }
        let mut fields = vec![
            json!({"field_name": "task", "value": {"type": "Task", "id": task}}),
            json!({"field_name": "dependent_task", "value": {"type": "Task", "id": link.upstream}}),
        ];
        for (field_name, value) in [
            ("offset_days", link.offset_days),
            ("dependency_type", link.dependency_type),
        ] {
            if !value.is_null() {
                fields.push(json!({"field_name": field_name, "value": value}));
            }
        }
        create(
            schema,
            transaction,
            &json!({"type": "TaskDependency", "fields": fields, "return_fields": ["id"]}),
            false,
        )?;
    }
    Ok(())
}

/// One upstream link of a Task, with the settings a template copies.
#[derive(Clone, PartialEq)]
struct Link {
    upstream: i64,
    dependency_type: Value,
    /// The offset, where null and zero count as different.
    offset_days: Value,
}

/// Read the active dependencies that match a condition, each with its downstream Task.
fn read_links(
    schema: &Schema,
    transaction: &Transaction<'_>,
    condition: Value,
) -> Result<Vec<(i64, Link)>, ReadError> {
    let fields = ["task", "dependent_task", "dependency_type", "offset_days"].map(str::to_owned);
    let rows = read_all(
        schema,
        transaction,
        "TaskDependency",
        vec![condition],
        &fields,
    )?;
    Ok(rows
        .iter()
        .filter_map(|row| {
            let id = |path| row.pointer(path).and_then(Value::as_i64);
            let value = |field| row.get(field).cloned().unwrap_or_default();
            Some((
                id("/task/id")?,
                Link {
                    upstream: id("/dependent_task/id")?,
                    dependency_type: value("dependency_type"),
                    offset_days: value("offset_days"),
                },
            ))
        })
        .collect())
}

/// Give a new copy the same stored thumbnail as its template Task.
fn share_image(
    task: &schema::Entity,
    transaction: &Transaction<'_>,
    source: &Value,
    copy_id: i64,
) -> Result<(), ReadError> {
    let Some(column) = task
        .fields
        .get("image")
        .filter(|field| matches!(field.data_type, FieldType::Image(_)))
        .and_then(|field| field.storage.scalar_column())
    else {
        return Ok(());
    };
    let Some(source_id) = source.get("id").and_then(Value::as_i64) else {
        return Ok(());
    };
    if source.get("image").is_none_or(Value::is_null) {
        return Ok(());
    }
    transaction.execute(
        &format!(
            "UPDATE \"Task\" SET {column} = (SELECT {column} FROM \"Task\" WHERE id = ?1) WHERE id = ?2",
            column = schema::quote(column)
        ),
        (source_id, copy_id),
    )?;
    Ok(())
}

/// Read the project of the entity a template is applied to.
fn entity_project(
    schema: &Schema,
    transaction: &Transaction<'_>,
    name: &str,
    id: i64,
) -> Result<Option<Value>, ReadError> {
    let has_project = schema
        .entities
        .get(name)
        .is_some_and(|entity| entity.fields.contains_key("project"));
    if !has_project {
        return Ok(None);
    }
    let rows = read_all(
        schema,
        transaction,
        name,
        vec![condition("id", json!(id))],
        &["project".to_owned()],
    )?;
    Ok(rows
        .first()
        .and_then(|row| row.get("project"))
        .filter(|project| !project.is_null())
        .map(link_values))
}

/// Tell whether a template value is set: not null, `false`, or an empty list.
fn is_set(value: &Value) -> bool {
    match value {
        Value::Null | Value::Bool(false) => false,
        Value::Array(items) => !items.is_empty(),
        _ => true,
    }
}

/// Reduce read links to the type and ID a write takes.
fn link_values(value: &Value) -> Value {
    match value {
        Value::Object(object) if object.contains_key("type") && object.contains_key("id") => {
            json!({"type": object["type"], "id": object["id"]})
        }
        Value::Array(items) => Value::Array(items.iter().map(link_values).collect()),
        other => other.clone(),
    }
}

/// Build one `is` filter condition.
fn condition(path: &str, value: Value) -> Value {
    json!({"path": path, "relation": "is", "values": [value]})
}

/// Read every active matching record in ID order, ignoring caller permissions.
fn read_all(
    schema: &Schema,
    transaction: &Transaction<'_>,
    entity_type: &str,
    conditions: Vec<Value>,
    fields: &[String],
) -> Result<Vec<Value>, ReadError> {
    let mut rows = Vec::new();
    for page in 1.. {
        let read = json!({
            "type": entity_type,
            "return_fields": fields,
            "filters": {"logical_operator": "and", "conditions": conditions},
            "sorts": [{"field_name": "id", "direction": "asc"}],
            "return_only": "active",
            "include_archived_projects": true,
            "_fake_sg_image_view": "stored",
            "paging": {"entities_per_page": PAGE_SIZE, "current_page": page},
        });
        let result =
            read_in_transaction(schema, transaction, Some(&read), VisibilityMode::Internal)?;
        let entities = result
            .get("entities")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let count = entities.len() as i64;
        rows.extend(entities);
        if count < PAGE_SIZE {
            break;
        }
    }
    Ok(rows)
}
