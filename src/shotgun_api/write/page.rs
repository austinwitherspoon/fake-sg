//! Finish creating a Page the way the reference server does.
//!
//! An API-created Page is always a `canvas` report (`page_type` and
//! `ui_category` are read-only), is named "New Report" unless a name is given,
//! and is shared whenever it belongs to a Project. The server also gives every
//! new Page a global PageSetting: a copy of the entity type's "Default
//! Layouts" List page tree, or a built-in generic tree when the type has none.
//! For a project Page, every query in the copy over a project-scoped entity
//! type is limited to that Project.

use std::collections::BTreeSet;

use rusqlite::{OptionalExtension, Transaction, types::Value as SqlValue};
use serde_json::{Value, json};

use crate::schema::{self, Entity, FieldType, Schema};
use crate::shotgun_api::read::{ReadError, VisibilityMode, read_in_transaction};

/// The tree the server copies for entity types without a Default Layouts List
/// page, with its body query's `entity_type` left blank.
const GENERIC_TEMPLATE: &str = include_str!("page_template.json");

/// Widget type of the query nodes whose filters are scoped to a project.
const QUERY_WIDGET: &str = "SG.Widget.EntityQuery.EntityQueryPage";

/// Apply Page creation defaults and create its global PageSetting.
///
/// Runs after the supplied fields are stored, inside the create transaction.
/// Faults like the source when the Page has no entity type, because the
/// server then has no template to copy.
pub(super) fn finish_create(
    schema: &Schema,
    transaction: &Transaction<'_>,
    page: &Entity,
    id: i64,
    supplied: &BTreeSet<&str>,
) -> Result<(), ReadError> {
    let entity_type: Option<String> = match scalar_column(page, "entity_type") {
        Some(column) => transaction.query_row(
            &format!(
                "SELECT {} FROM \"Page\" WHERE id = ?1",
                schema::quote(column)
            ),
            [id],
            |row| row.get(0),
        )?,
        None => None,
    };
    let Some(entity_type) = entity_type.filter(|kind| !kind.is_empty()) else {
        return Err(crate::shotgun_api::fault::crud_failure(
            "create",
            6,
            "Create failed for [Page]: The entity type [] does not have a default entity query page to use as a template. Please contact Shotgun Support.".to_owned(),
        ));
    };
    let project_id: Option<i64> = match page
        .fields
        .get("project")
        .and_then(|field| field.storage.entity_columns())
    {
        Some((_, id_column)) => transaction.query_row(
            &format!(
                "SELECT {} FROM \"Page\" WHERE id = ?1",
                schema::quote(id_column)
            ),
            [id],
            |row| row.get(0),
        )?,
        None => None,
    };

    let mut assignments = vec![("page_type", SqlValue::Text("canvas".to_owned()))];
    // A missing name becomes "New Report"; an explicit null or blank name is empty.
    let name = if supplied.contains("name") {
        let stored: Option<String> = match scalar_column(page, "name") {
            Some(column) => transaction.query_row(
                &format!(
                    "SELECT {} FROM \"Page\" WHERE id = ?1",
                    schema::quote(column)
                ),
                [id],
                |row| row.get(0),
            )?,
            None => None,
        };
        stored.unwrap_or_default()
    } else {
        "New Report".to_owned()
    };
    assignments.push(("name", SqlValue::Text(name.clone())));
    assignments.push(("cached_display_name", SqlValue::Text(name)));
    // Project pages are always shared, even when the request says otherwise.
    if project_id.is_some() {
        assignments.push(("shared", SqlValue::Integer(1)));
    }
    for (field_name, value) in assignments {
        if let Some(column) = scalar_column(page, field_name) {
            transaction.execute(
                &format!(
                    "UPDATE \"Page\" SET {} = ?1 WHERE id = ?2",
                    schema::quote(column)
                ),
                (value, id),
            )?;
        }
    }

    if page.fields.contains_key("page_type") {
        crate::shotgun_api::event_log::log_attribute_change(
            schema,
            transaction,
            "Page",
            id,
            "page_type",
            Some("text"),
            json!("entity_query"),
            json!("canvas"),
            true,
        )?;
    }
    record_first_visit(schema, transaction, id)?;

    // Schemas without PageSetting layouts get no template copy.
    if !schema.entities.get("PageSetting").is_some_and(|setting| {
        setting.fields.contains_key("page") && setting.fields.contains_key("settings_json")
    }) {
        return Ok(());
    }
    let mut tree = template(schema, transaction, &entity_type)?;
    if let Some(project_id) = project_id {
        let condition = project_condition(schema, transaction, project_id)?;
        scope_queries(schema, &mut tree, &condition);
    }
    super::create(
        schema,
        transaction,
        &json!({
            "type": "PageSetting",
            "fields": [
                {"field_name": "page", "value": {"type": "Page", "id": id}},
                {"field_name": "settings_json", "value": crate::shotgun_api::json_text::dump(&tree)},
            ],
        }),
        false,
    )?;
    Ok(())
}

/// Add the PageHit that counts creating a Page as its author's first visit.
///
/// PageHits only record people, so a script leaves none.
fn record_first_visit(
    schema: &Schema,
    transaction: &Transaction<'_>,
    id: i64,
) -> Result<(), ReadError> {
    let Some(hit) = schema.entities.get("PageHit") else {
        return Ok(());
    };
    let reference = |name: &str| {
        hit.fields
            .get(name)
            .and_then(|field| field.storage.entity_columns())
    };
    let (Some(page), Some(user), Some(at)) = (
        reference("page"),
        reference("user"),
        scalar_column(hit, "created_at"),
    ) else {
        return Ok(());
    };
    let Some((kind, user_id)) =
        super::current_actor(transaction)?.filter(|(kind, _)| kind == "HumanUser")
    else {
        return Ok(());
    };
    let hit_id = super::next_id(transaction, "PageHit")?;
    transaction.execute(
        &format!(
            "INSERT INTO \"PageHit\" (id, {}, {}, {}, {}, {}) VALUES (?1, 'Page', ?2, ?3, ?4, ?5)",
            schema::quote(page.0),
            schema::quote(page.1),
            schema::quote(user.0),
            schema::quote(user.1),
            schema::quote(at),
        ),
        (
            hit_id,
            id,
            kind,
            user_id,
            crate::shotgun_api::event_log::now_iso_utc(),
        ),
    )?;
    Ok(())
}

/// Return the scalar column that stores a Page field, if the schema has it.
fn scalar_column<'a>(page: &'a Entity, field_name: &str) -> Option<&'a str> {
    page.fields
        .get(field_name)
        .and_then(|field| field.storage.scalar_column())
}

/// Find the tree a new Page of an entity type starts from.
///
/// The template is the global PageSetting of the oldest active "Default
/// Layouts" List page (`ui_category` `defaults`, `default_type` `canvas`) for
/// the type. Without one, the generic tree is used with the type filled in.
fn template(
    schema: &Schema,
    transaction: &Transaction<'_>,
    entity_type: &str,
) -> Result<Value, ReadError> {
    let condition =
        |path: &str, value: Value| json!({"path": path, "relation": "is", "values": [value]});
    let first = |entity: &str, conditions: Vec<Value>, fields: &[&str]| {
        let read = json!({
            "type": entity,
            "return_fields": fields,
            "filters": {"logical_operator": "and", "conditions": conditions},
            "sorts": [{"field_name": "id", "direction": "asc"}],
            "return_only": "active",
            "paging": {"entities_per_page": 1, "current_page": 1},
        });
        read_in_transaction(schema, transaction, Some(&read), VisibilityMode::Internal).map(
            |result| {
                result
                    .get("entities")
                    .and_then(Value::as_array)
                    .and_then(|rows| rows.first())
                    .cloned()
            },
        )
    };
    // Schemas without the layout fields can't hold Default Layouts pages.
    let has_fields = |entity: &str, names: &[&str]| {
        schema
            .entities
            .get(entity)
            .is_some_and(|entity| names.iter().all(|name| entity.fields.contains_key(*name)))
    };
    let defaults_page = if has_fields("Page", &["ui_category", "default_type", "entity_type"])
        && has_fields("PageSetting", &["page", "user", "settings_json"])
    {
        first(
            "Page",
            vec![
                condition("ui_category", json!("defaults")),
                condition("default_type", json!("canvas")),
                condition("entity_type", json!(entity_type)),
            ],
            &["id"],
        )?
    } else {
        None
    };
    if let Some(page) = defaults_page
        && let Some(setting) = first(
            "PageSetting",
            vec![
                condition("page", json!({"type": "Page", "id": page["id"]})),
                condition("user", Value::Null),
            ],
            &["settings_json"],
        )?
        && let Some(tree) = setting.get("settings_json").filter(|tree| !tree.is_null())
    {
        return Ok(tree.clone());
    }
    let mut tree: Value = serde_json::from_str(GENERIC_TEMPLATE)
        .map_err(|error| ReadError::Internal(Box::new(error)))?;
    tree["children"]["body"]["settings"]["entity_type"] = json!(entity_type);
    Ok(tree)
}

/// Build the active `project is {Project}` condition the server writes into
/// project Page queries.
fn project_condition(
    schema: &Schema,
    transaction: &Transaction<'_>,
    project_id: i64,
) -> Result<Value, ReadError> {
    let name =
        crate::shotgun_api::read::lookup_display_name(schema, transaction, "Project", project_id)?;
    // The source's Project UUID is internal; read a stored one when the
    // schema has it, otherwise use fake-sg's stable generated UUID.
    let stored_uuid: Option<String> = match schema
        .entities
        .get("Project")
        .and_then(|project| scalar_column(project, "uuid"))
    {
        Some(column) => transaction
            .query_row(
                &format!(
                    "SELECT {} FROM \"Project\" WHERE id = ?1",
                    schema::quote(column)
                ),
                [project_id],
                |row| row.get(0),
            )
            .optional()?
            .flatten(),
        None => None,
    };
    let uuid = stored_uuid.unwrap_or_else(|| super::generated_uuid("Project", project_id));
    Ok(json!({
        "path": "project",
        "relation": "is",
        "values": [{"name": name, "type": "Project", "id": project_id, "valid": "valid", "uuid": uuid}],
        "active": "true",
    }))
}

/// Limit every project-scoped query in a widget tree to one Project.
///
/// A query over an entity type with a single-entity `project` field gets the
/// condition in place of the first condition of its first filter group when
/// that condition is on `project`; otherwise a new first group holds it.
/// Queries over other types are left alone.
fn scope_queries(schema: &Schema, node: &mut Value, condition: &Value) {
    if node.get("type").and_then(Value::as_str) == Some(QUERY_WIDGET)
        && let Some(settings) = node.get_mut("settings")
        && settings
            .get("entity_type")
            .and_then(Value::as_str)
            .and_then(|kind| schema.entities.get(kind))
            .and_then(|entity| entity.fields.get("project"))
            .is_some_and(|field| matches!(field.data_type, FieldType::Entity(_)))
        && let Some(groups) = settings
            .get_mut("filters")
            .and_then(|filters| filters.get_mut("conditions"))
            .and_then(Value::as_array_mut)
    {
        let project_slot = groups
            .first_mut()
            .and_then(|group| group.get_mut("conditions"))
            .and_then(Value::as_array_mut)
            .and_then(|conditions| conditions.first_mut())
            .filter(|first| first.get("path").and_then(Value::as_str) == Some("project"));
        match project_slot {
            Some(slot) => *slot = condition.clone(),
            None => groups.insert(
                0,
                json!({"logical_operator": "and", "conditions": [condition]}),
            ),
        }
    }
    if let Some(children) = node.get_mut("children").and_then(Value::as_object_mut) {
        for child in children.values_mut() {
            scope_queries(schema, child, condition);
        }
    }
}

#[cfg(test)]
mod tests {
    //! Check Page creation faults across transports.

    use super::*;

    /// Keep a missing template's REST title separate from the RPC prefix.
    #[test]
    fn missing_entity_type_has_structured_fault() {
        let mut connection = rusqlite::Connection::open_in_memory().unwrap();
        let transaction = connection.transaction().unwrap();
        let error = finish_create(
            &Schema::default(),
            &transaction,
            &Entity::default(),
            1,
            &BTreeSet::new(),
        )
        .unwrap_err();
        let ReadError::Structured(error) = error else {
            panic!("expected a structured fault");
        };
        let summary = "Create failed for [Page]: The entity type [] does not have a default entity query page to use as a template. Please contact Shotgun Support.";
        assert_eq!(
            error.message,
            format!("API create() CRUD ERROR #6: {summary}")
        );
        assert_eq!(error.summary.as_deref(), Some(summary));
    }
}
