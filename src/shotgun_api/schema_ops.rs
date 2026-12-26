//! Implement Shotgun schema read and schema modification JSON-RPC methods.
//!
//! Handles `schema_read`, `schema_entity_read`, `schema_field_read`,
//! `schema_field_create`, `schema_field_update`, and `schema_field_delete`.
//! Schema modifications update both the SQLite schema/catalog tables and the
//! in-memory `Schema` atomically.

use std::{
    collections::{BTreeMap, BTreeSet},
    time::Duration,
};

use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use serde_json::{Map, Value, json};

use super::{
    identity::Claim,
    permissions::ReadPermissions,
    read::{ReadError, ReadResult, fault, ruby_value},
};
use crate::{
    database::Database,
    preferences::SitePreferences,
    schema::{self, Entity, Field, FieldStorage, FieldType, Metadata, Schema},
};

/// Auxiliary SQLite table storing per-project field visibility overrides.
const PROJECT_VISIBILITY_TABLE: &str = "_fake_sg_project_field_visibility";
/// Auxiliary SQLite table recording deleted custom fields so recreating the same name faults.
const RETIRED_FIELDS_TABLE: &str = "_fake_sg_retired_fields";
/// Auxiliary SQLite table preserving retired custom field metadata so REST revival can restore it.
const RETIRED_FIELD_SNAPSHOTS_TABLE: &str = "_fake_sg_retired_field_snapshots";

/// Data types listed in Shotgun's `schema_field_create` valid-types fault.
const VALID_CREATABLE_TYPES: &[&str] = &[
    "calculated",
    "checkbox",
    "currency",
    "date",
    "date_time",
    "duration",
    "entity",
    "float",
    "footage",
    "list",
    "multi_entity",
    "number",
    "percent",
    "status_list",
    "text",
    "timecode",
    "url",
    "uuid",
];

/// Return the sorted list of enabled, API-visible entity type names.
fn valid_entity_types(schema: &Schema, prefs: &SitePreferences) -> Vec<Value> {
    schema
        .entities
        .iter()
        .filter(|(etype, entity)| {
            entity.official_schema.is_some() && prefs.is_entity_enabled(etype)
        })
        .map(|(etype, _)| Value::String(etype.clone()))
        .collect()
}

/// Resolve and validate the `type` parameter against enabled API-visible entities.
pub(super) fn require_entity_type<'a>(
    schema: &'a Schema,
    prefs: &SitePreferences,
    method: &str,
    params: &Value,
) -> ReadResult<&'a str> {
    params
        .get("type")
        .and_then(Value::as_str)
        .filter(|name| prefs.is_entity_enabled(name))
        .and_then(|name| schema.entities.get_key_value(name))
        .filter(|(_, entity)| entity.official_schema.is_some())
        .map(|(name, _)| name.as_str())
        .ok_or_else(|| {
            let valid = valid_entity_types(schema, prefs);
            fault(format!(
                "API {method}() invalid/missing string entity 'type':\n{}\nValid entity types:\n{}",
                ruby_value(params),
                ruby_value(&Value::Array(valid))
            ))
        })
}

/// Check whether a table exists in the given SQLite connection.
fn table_exists(conn: &Connection, name: &str) -> bool {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1)",
        [name],
        |row| row.get(0),
    )
    .unwrap_or(false)
}

/// Extract an active Project ID from an optional `project` parameter, ignoring invalid values.
fn resolve_project_id(conn: &Connection, params: Option<&Value>) -> Option<i64> {
    let project = params?.get("project")?.as_object()?;
    if project.get("type").and_then(Value::as_str) != Some("Project") {
        return None;
    }
    let id = project.get("id").and_then(Value::as_i64)?;
    if !table_exists(conn, "Project") {
        return None;
    }
    let exists: bool = if table_exists(conn, "_fake_sg_retired_entities") {
        conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM \"Project\" WHERE id = ?1 \
             AND NOT EXISTS(SELECT 1 FROM _fake_sg_retired_entities \
                            WHERE entity_type = 'Project' AND entity_id = ?1))",
            [id],
            |row| row.get(0),
        )
        .unwrap_or(false)
    } else {
        conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM \"Project\" WHERE id = ?1)",
            [id],
            |row| row.get(0),
        )
        .unwrap_or(false)
    };
    exists.then_some(id)
}

/// Load per-project field visibility overrides for one project.
fn load_project_field_visibility(
    conn: &Connection,
    project_id: i64,
    entity_filter: Option<&str>,
) -> ReadResult<BTreeMap<(String, String), bool>> {
    let mut map = BTreeMap::new();
    if !table_exists(conn, PROJECT_VISIBILITY_TABLE) {
        return Ok(map);
    }
    if let Some(entity_type) = entity_filter {
        let mut stmt = conn.prepare(&format!(
            "SELECT entity_type, field_name, visible FROM {PROJECT_VISIBILITY_TABLE} \
             WHERE project_id = ?1 AND entity_type = ?2"
        ))?;
        let rows = stmt.query_map(params![project_id, entity_type], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)? != 0,
            ))
        })?;
        for row in rows {
            let (et, fnm, vis) = row?;
            map.insert((et, fnm), vis);
        }
    } else {
        let mut stmt = conn.prepare(&format!(
            "SELECT entity_type, field_name, visible FROM {PROJECT_VISIBILITY_TABLE} \
             WHERE project_id = ?1"
        ))?;
        let rows = stmt.query_map(params![project_id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)? != 0,
            ))
        })?;
        for row in rows {
            let (et, fnm, vis) = row?;
            map.insert((et, fnm), vis);
        }
    }
    Ok(map)
}

/// Clone a field's official schema and apply any per-project visibility override.
fn field_schema_with_visibility(
    official: &Value,
    entity_type: &str,
    field_name: &str,
    visibility: Option<&BTreeMap<(String, String), bool>>,
) -> Value {
    let mut value = official.clone();
    if let Some(vis_map) = visibility
        && let Some(&vis) = vis_map.get(&(entity_type.to_owned(), field_name.to_owned()))
        && let Some(vis_obj) = value.get_mut("visible").and_then(Value::as_object_mut)
    {
        vis_obj.insert("value".to_owned(), Value::Bool(vis));
    }
    value
}

/// Return whether `field_name` is a pipeline step pivot column (`step_<digits>`).
fn is_step_pivot_field(field_name: &str) -> bool {
    field_name
        .strip_prefix("step_")
        .is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|byte| byte.is_ascii_digit()))
}

/// Return whether `entity_name` is listed in a configured `has_*` preference.
fn has_pref_includes(prefs: &SitePreferences, pref_key: &str, entity_name: &str) -> Option<bool> {
    prefs
        .has_feature_entities(pref_key)
        .map(|entities| entities.iter().any(|item| item == entity_name))
}

/// Return whether a field should be hidden from `schema_read` / `schema_field_read`
/// because its entity is excluded from `has_tasks`, `has_notes`, `has_versions`,
/// or `has_publishes`.
fn is_field_hidden_by_has_prefs(
    prefs: &SitePreferences,
    entity_name: &str,
    field_name: &str,
) -> bool {
    if field_name == "tasks" {
        if !matches!(entity_name, "Note" | "Version")
            && has_pref_includes(prefs, "has_tasks", entity_name) == Some(false)
        {
            return true;
        }
    } else if field_name == "task_template" {
        if !matches!(
            entity_name,
            "Attachment" | "ProjectTaskTemplateConnection" | "Task" | "Version"
        ) && has_pref_includes(prefs, "has_tasks", entity_name) == Some(false)
        {
            return true;
        }
    } else if is_step_pivot_field(field_name) {
        if has_pref_includes(prefs, "has_tasks", entity_name) == Some(false) {
            return true;
        }
    } else if matches!(field_name, "notes" | "open_notes" | "open_notes_count") {
        if !matches!(entity_name, "Attachment" | "Task")
            && has_pref_includes(prefs, "has_notes", entity_name) == Some(false)
        {
            return true;
        }
    } else if field_name == "sg_versions" {
        if entity_name != "Task"
            && has_pref_includes(prefs, "has_versions", entity_name) == Some(false)
        {
            return true;
        }
    } else if field_name == "sg_published_files"
        && has_pref_includes(prefs, "has_publishes", entity_name) == Some(false)
    {
        return true;
    }
    false
}

/// Build or clone a template official field schema for a field enabled via `has_*` preferences
/// when the entity did not have that field at clone time.
fn template_has_feature_field(schema: &Schema, field_name: &str) -> Value {
    for source_entity in ["Shot", "Asset"] {
        if let Some(official) = schema
            .entities
            .get(source_entity)
            .and_then(|entity| entity.fields.get(field_name))
            .and_then(Field::official_schema)
        {
            return official.clone();
        }
    }
    for entity in schema.entities.values() {
        if let Some(official) = entity
            .fields
            .get(field_name)
            .and_then(Field::official_schema)
        {
            return official.clone();
        }
    }
    match field_name {
        "tasks" => json!({
            "data_type": {"editable": false, "value": "multi_entity"},
            "description": {"editable": true, "value": ""},
            "editable": {"editable": false, "value": true},
            "entity_type": {"editable": false, "value": null},
            "mandatory": {"editable": false, "value": false},
            "name": {"editable": true, "value": "Tasks"},
            "properties": {"valid_types": {"editable": false, "value": ["Task"]}},
            "visible": {"editable": true, "value": true}
        }),
        "task_template" => json!({
            "data_type": {"editable": false, "value": "entity"},
            "description": {"editable": true, "value": ""},
            "editable": {"editable": false, "value": true},
            "entity_type": {"editable": false, "value": null},
            "mandatory": {"editable": false, "value": false},
            "name": {"editable": true, "value": "Task Template"},
            "properties": {"valid_types": {"editable": false, "value": ["TaskTemplate"]}},
            "visible": {"editable": true, "value": true}
        }),
        "step_0" => json!({
            "data_type": {"editable": false, "value": "pivot_column"},
            "description": {"editable": false, "value": ""},
            "editable": {"editable": false, "value": false},
            "entity_type": {"editable": false, "value": null},
            "mandatory": {"editable": false, "value": false},
            "name": {"editable": false, "value": "No Step"},
            "properties": {},
            "visible": {"editable": true, "value": true}
        }),
        "notes" => json!({
            "data_type": {"editable": false, "value": "multi_entity"},
            "description": {"editable": true, "value": ""},
            "editable": {"editable": false, "value": true},
            "entity_type": {"editable": false, "value": null},
            "mandatory": {"editable": false, "value": false},
            "name": {"editable": true, "value": "Notes"},
            "properties": {"valid_types": {"editable": false, "value": ["Note"]}},
            "visible": {"editable": true, "value": true}
        }),
        "open_notes" => json!({
            "data_type": {"editable": false, "value": "multi_entity"},
            "description": {"editable": true, "value": ""},
            "editable": {"editable": false, "value": false},
            "entity_type": {"editable": false, "value": null},
            "mandatory": {"editable": false, "value": false},
            "name": {"editable": true, "value": "Open Notes"},
            "properties": {"valid_types": {"editable": false, "value": ["Note"]}},
            "visible": {"editable": true, "value": true}
        }),
        "open_notes_count" => json!({
            "data_type": {"editable": false, "value": "summary"},
            "description": {"editable": true, "value": ""},
            "editable": {"editable": false, "value": false},
            "entity_type": {"editable": false, "value": null},
            "mandatory": {"editable": false, "value": false},
            "name": {"editable": true, "value": "Open Notes Count"},
            "properties": {},
            "visible": {"editable": true, "value": true}
        }),
        "sg_versions" => json!({
            "data_type": {"editable": false, "value": "multi_entity"},
            "description": {"editable": true, "value": ""},
            "editable": {"editable": false, "value": true},
            "entity_type": {"editable": false, "value": null},
            "mandatory": {"editable": false, "value": false},
            "name": {"editable": true, "value": "Versions"},
            "properties": {"valid_types": {"editable": false, "value": ["Version"]}},
            "visible": {"editable": true, "value": true}
        }),
        _ => json!({
            "data_type": {"editable": false, "value": "multi_entity"},
            "description": {"editable": true, "value": ""},
            "editable": {"editable": false, "value": true},
            "entity_type": {"editable": false, "value": null},
            "mandatory": {"editable": false, "value": false},
            "name": {"editable": true, "value": "Published Files"},
            "properties": {"valid_types": {"editable": false, "value": ["PublishedFile"]}},
            "visible": {"editable": true, "value": true}
        }),
    }
}

/// Return the synthetic field names enabled on `entity_name` by `has_*` preferences.
fn enabled_has_feature_fields(prefs: &SitePreferences, entity_name: &str) -> Vec<&'static str> {
    let mut fields = Vec::new();
    if has_pref_includes(prefs, "has_tasks", entity_name) == Some(true) {
        fields.extend(["tasks", "task_template", "step_0"]);
    }
    if has_pref_includes(prefs, "has_notes", entity_name) == Some(true) {
        fields.extend(["notes", "open_notes", "open_notes_count"]);
    }
    if has_pref_includes(prefs, "has_versions", entity_name) == Some(true) {
        fields.push("sg_versions");
    }
    if has_pref_includes(prefs, "has_publishes", entity_name) == Some(true) {
        fields.push("sg_published_files");
    }
    fields
}

/// Update `valid_types` on `Task.entity`, `Note.note_links`, `Version.entity`, and
/// `PublishedFile.entity` to match the corresponding `has_*` site preference.
fn apply_has_prefs_valid_types(
    schema: &Schema,
    prefs: &SitePreferences,
    entity_name: &str,
    field_name: &str,
    field_schema: &mut Value,
) {
    let pref_key = match (entity_name, field_name) {
        ("Task", "entity") => "has_tasks",
        ("Note", "note_links") => "has_notes",
        ("Version", "entity") => "has_versions",
        ("PublishedFile", "entity") => "has_publishes",
        _ => return,
    };
    let Some(configured) = prefs.has_feature_entities(pref_key) else {
        return;
    };
    let mut seen = BTreeSet::new();
    let valid_types: Vec<Value> = configured
        .into_iter()
        .filter(|etype| {
            seen.insert(etype.clone())
                && prefs.is_entity_enabled(etype)
                && schema
                    .entities
                    .get(etype)
                    .is_some_and(|entity| entity.official_schema.is_some())
        })
        .map(Value::String)
        .collect();
    if let Some(valid_types_obj) = field_schema
        .get_mut("properties")
        .and_then(Value::as_object_mut)
        .and_then(|props| props.get_mut("valid_types"))
        .and_then(Value::as_object_mut)
    {
        valid_types_obj.insert("value".to_owned(), Value::Array(valid_types));
    }
}

/// Narrow a field's stored `editable` value to what the caller's role allows.
///
/// Clones store whether anyone could edit a field; Shotgun reports a field as
/// editable only when the caller's role also lets them update it. Without
/// `permissions` (no cloned permission data, or an unchecked caller) the
/// stored value is reported unchanged. `field` is `None` for synthetic fields.
fn apply_caller_editable(
    value: &mut Value,
    permissions: Option<&ReadPermissions>,
    entity_name: &str,
    field_name: &str,
    field: Option<&Field>,
) {
    let Some(permissions) = permissions else {
        return;
    };
    let stored = value.pointer("/editable/value").and_then(Value::as_bool) == Some(true);
    if stored && !permissions.field_editable(entity_name, field_name, field) {
        schema::set_editable(value, false);
    }
}

/// Build the full official field map for one entity, applying visibility overrides,
/// `has_tasks` / `has_notes` / `has_versions` / `has_publishes` preferences, and
/// the caller's `editable` permissions.
fn build_entity_fields_schema(
    schema: &Schema,
    prefs: &SitePreferences,
    entity_name: &str,
    entity: &Entity,
    visibility: Option<&BTreeMap<(String, String), bool>>,
    permissions: Option<&ReadPermissions>,
) -> Map<String, Value> {
    let mut fields_map = Map::new();
    for (field_name, field) in &entity.fields {
        if is_field_hidden_by_has_prefs(prefs, entity_name, field_name) {
            continue;
        }
        if let Some(official) = field.official_schema() {
            let mut field_val =
                field_schema_with_visibility(official, entity_name, field_name, visibility);
            apply_has_prefs_valid_types(schema, prefs, entity_name, field_name, &mut field_val);
            apply_caller_editable(
                &mut field_val,
                permissions,
                entity_name,
                field_name,
                Some(field),
            );
            fields_map.insert(field_name.clone(), field_val);
        }
    }
    for field_name in enabled_has_feature_fields(prefs, entity_name) {
        if !fields_map.contains_key(field_name) {
            let template = template_has_feature_field(schema, field_name);
            let mut field_val =
                field_schema_with_visibility(&template, entity_name, field_name, visibility);
            apply_caller_editable(&mut field_val, permissions, entity_name, field_name, None);
            fields_map.insert(field_name.to_owned(), field_val);
        }
    }
    fields_map
}

/// Open a read transaction for a schema read and resolve the caller's role.
///
/// Returns `None` permissions when the site has no cloned permission data or
/// the caller was claimed without a user record, as entity reads do.
fn caller_permissions(
    schema: &Schema,
    transaction: &Transaction<'_>,
    claim: Option<&Claim>,
) -> ReadResult<Option<ReadPermissions>> {
    super::write::initialize_actor(schema, transaction, claim)?;
    ReadPermissions::load(schema, transaction)
}

/// Handle `schema_entity_read`: return all enabled API-visible entity types and display names.
pub(super) fn schema_entity_read(
    schema: &Schema,
    database: &Database,
    _params: Option<&Value>,
) -> ReadResult<Value> {
    let conn = database.open_read_only()?;
    let prefs = SitePreferences::load(&conn)?;
    let mut result = Map::new();
    for (name, entity) in &schema.entities {
        let Some(official) = &entity.official_schema else {
            continue;
        };
        if !prefs.is_entity_enabled(name) {
            continue;
        }
        let mut entry = official.clone();
        if let Some(custom_name) = prefs.entity_display_name(name)
            && let Some(name_obj) = entry.get_mut("name").and_then(Value::as_object_mut)
        {
            name_obj.insert("value".to_owned(), Value::String(custom_name.to_owned()));
        }
        result.insert(name.clone(), entry);
    }
    Ok(Value::Object(result))
}

/// Handle `schema_read`: return official field schemas for all enabled API-visible entity types.
///
/// Each field's `editable` value reflects `claim`'s permission role.
pub(super) fn schema_read(
    schema: &Schema,
    database: &Database,
    params: Option<&Value>,
    claim: Option<&Claim>,
) -> ReadResult<Value> {
    let mut conn = database.open_read_only()?;
    let conn = conn.transaction()?;
    let permissions = caller_permissions(schema, &conn, claim)?;
    let prefs = SitePreferences::load(&conn)?;
    let visibility = resolve_project_id(&conn, params)
        .map(|pid| load_project_field_visibility(&conn, pid, None))
        .transpose()?;
    let mut result = Map::new();
    for (entity_name, entity) in &schema.entities {
        if entity.official_schema.is_none() || !prefs.is_entity_enabled(entity_name) {
            continue;
        }
        let fields_map = build_entity_fields_schema(
            schema,
            &prefs,
            entity_name,
            entity,
            visibility.as_ref(),
            permissions.as_ref(),
        );
        result.insert(entity_name.clone(), Value::Object(fields_map));
    }
    Ok(Value::Object(result))
}

/// Handle `schema_field_read`: return official field schema(s) for one entity type.
///
/// Each field's `editable` value reflects `claim`'s permission role.
pub(super) fn schema_field_read(
    schema: &Schema,
    database: &Database,
    params: Option<&Value>,
    claim: Option<&Claim>,
) -> ReadResult<Value> {
    let mut conn = database.open_read_only()?;
    let conn = conn.transaction()?;
    let permissions = caller_permissions(schema, &conn, claim)?;
    let prefs = SitePreferences::load(&conn)?;
    let empty = json!({});
    let params = params.unwrap_or(&empty);
    let entity_name = require_entity_type(schema, &prefs, "schema_field_read", params)?;
    let entity = &schema.entities[entity_name];
    let visibility = resolve_project_id(&conn, Some(params))
        .map(|pid| load_project_field_visibility(&conn, pid, Some(entity_name)))
        .transpose()?;

    let mut all_fields = build_entity_fields_schema(
        schema,
        &prefs,
        entity_name,
        entity,
        visibility.as_ref(),
        permissions.as_ref(),
    );

    if let Some(field_name) = params
        .get("field_name")
        .and_then(Value::as_str)
        .filter(|name| !name.is_empty())
    {
        let Some(field_val) = all_fields.remove(field_name) else {
            return Err(fault(format!(
                "API schema_field_read() {entity_name}.{field_name} doesn't exist:\n{}",
                ruby_value(params)
            )));
        };
        let mut result = Map::new();
        result.insert(field_name.to_owned(), field_val);
        return Ok(Value::Object(result));
    }

    Ok(Value::Object(all_fields))
}

/// Return the list of valid property names accepted by Shotgun for a field data type.
fn valid_property_names(data_type: &str) -> &'static [&'static str] {
    match data_type {
        "calculated" => &[
            "name",
            "visible",
            "calculated_function",
            "renderer",
            "custom_metadata",
        ],
        "checkbox" => &[
            "name",
            "visible",
            "description",
            "summary_default",
            "default_value",
            "custom_metadata",
        ],
        "entity" | "multi_entity" => &[
            "name",
            "visible",
            "description",
            "summary_default",
            "valid_types",
            "custom_metadata",
        ],
        "list" => &[
            "name",
            "visible",
            "description",
            "summary_default",
            "valid_values",
            "default_value",
            "custom_metadata",
        ],
        "status_list" => &[
            "name",
            "visible",
            "description",
            "summary_default",
            "default_value",
            "valid_values",
            "custom_metadata",
        ],
        "text" => &[
            "name",
            "visible",
            "description",
            "summary_default",
            "custom_metadata",
            "unique",
        ],
        "url" => &[
            "name",
            "visible",
            "description",
            "summary_default",
            "open_in_new_window",
            "custom_metadata",
        ],
        _ => &[
            "name",
            "visible",
            "description",
            "summary_default",
            "custom_metadata",
        ],
    }
}

/// Return the valid `summary_default` values for a field data type.
fn valid_summaries(data_type: &str) -> &'static [&'static str] {
    match data_type {
        "checkbox" => &["none", "record_count", "checked", "unchecked"],
        "currency" | "float" | "footage" | "number" | "percent" | "timecode" => &[
            "none",
            "record_count",
            "count",
            "sum",
            "maximum",
            "minimum",
            "average",
        ],
        "duration" => &[
            "none",
            "record_count",
            "count",
            "sum",
            "minimum",
            "maximum",
            "average",
        ],
        "date" | "date_time" => &["none", "record_count", "count", "earliest", "latest"],
        "entity" | "multi_entity" | "text" => &["none", "record_count", "count"],
        "list" => &["none", "record_count", "count", "percentage"],
        "status_list" => &[
            "none",
            "record_count",
            "status_list",
            "status_percentage",
            "status_percentage_as_float",
        ],
        "url" => &["none", "record_count"],
        _ => &["none", "record_count"],
    }
}

/// Format a string slice slice as a Ruby array via `ruby_value`.
fn ruby_string_array(items: &[&str]) -> String {
    let arr: Vec<Value> = items
        .iter()
        .map(|s| Value::String((*s).to_owned()))
        .collect();
    ruby_value(&Value::Array(arr))
}

/// Parse the `properties` array of `{property_name, value}` items from RPC params.
fn parse_properties<'a>(
    method: &str,
    params: &'a Value,
) -> ReadResult<Vec<(&'a str, &'a Value, &'a Value)>> {
    let Some(items) = params.get("properties").and_then(Value::as_array) else {
        return Err(fault(format!(
            "API {method}() can't create/update with no 'properties':\n{}",
            ruby_value(params.get("properties").unwrap_or(&Value::Null))
        )));
    };
    if items.is_empty() {
        return Err(fault(format!(
            "API {method}() can't create/update with no 'properties':\n[]"
        )));
    }
    let mut parsed = Vec::with_capacity(items.len());
    for item in items {
        let Some(prop_name) = item.get("property_name").and_then(Value::as_str) else {
            return Err(fault(format!(
                "API {method}() invalid property:\n{}",
                ruby_value(item)
            )));
        };
        let value = item.get("value").unwrap_or(&Value::Null);
        parsed.push((prop_name, value, item));
    }
    Ok(parsed)
}

/// Validate a property name against the allowed property list for `data_type`.
fn check_property_name(
    method: &str,
    data_type: &str,
    prop_name: &str,
    raw_item: &Value,
) -> ReadResult<()> {
    let allowed = valid_property_names(data_type);
    if allowed.contains(&prop_name) {
        return Ok(());
    }
    if prop_name == "default_value" {
        return Err(fault(format!(
            "API {method}() invalid property 'default_value' \
             (default value is read-only for all data types except status_list, list, checkbox):\n\
             {}\nValid property names:\n{}",
            ruby_value(raw_item),
            ruby_string_array(allowed)
        )));
    }
    Err(fault(format!(
        "API {method}() invalid property '{prop_name}':\n{}\nValid property names:\n{}",
        ruby_value(raw_item),
        ruby_string_array(allowed)
    )))
}

/// Validate a `summary_default` value for `data_type`.
fn check_summary_default(
    method: &str,
    data_type: &str,
    value: &Value,
    raw_item: &Value,
) -> ReadResult<String> {
    let allowed = valid_summaries(data_type);
    match value.as_str() {
        Some(text) if allowed.contains(&text) => Ok(text.to_owned()),
        _ => Err(fault(format!(
            "API {method}() invalid/missing 'summary_default' value string:\n{}\nValid summaries:\n{}",
            ruby_value(raw_item),
            ruby_string_array(allowed)
        ))),
    }
}

/// Validate `valid_types` for `entity` (1+ valid types) or `multi_entity` (exactly 1 valid type).
fn check_valid_types(
    schema: &Schema,
    prefs: &SitePreferences,
    method: &str,
    data_type: &str,
    value: &Value,
    raw_item: &Value,
) -> ReadResult<Vec<String>> {
    let Some(items) = value.as_array() else {
        return Err(fault(format!(
            "API {method}() 'valid_types' value expected Array:\n{}",
            ruby_value(raw_item)
        )));
    };
    if data_type == "multi_entity" && items.len() != 1 {
        return Err(fault(format!(
            "API {method}() 'valid_types' value expected Array with one element:\n{}",
            ruby_value(raw_item)
        )));
    }
    if items.is_empty() {
        return Err(fault(format!(
            "API {method}() 'valid_types' value expected non-empty Array:\n{}",
            ruby_value(raw_item)
        )));
    }
    let mut types = Vec::with_capacity(items.len());
    for item in items {
        let Some(name) = item.as_str() else {
            return Err(fault(format!(
                "API {method}() invalid entity type in 'valid_types':\n{}",
                ruby_value(raw_item)
            )));
        };
        let is_valid = prefs.is_entity_enabled(name)
            && schema
                .entities
                .get(name)
                .is_some_and(|entity| entity.official_schema.is_some());
        if !is_valid {
            return Err(fault(format!(
                "API {method}() invalid entity type '{name}' in 'valid_types':\n{}",
                ruby_value(raw_item)
            )));
        }
        if !types.iter().any(|existing| existing == name) {
            types.push(name.to_owned());
        }
    }
    Ok(types)
}

/// Look up active `Status` records to validate `status_list` codes and build `display_values`.
fn resolve_status_display_values(
    conn: &Connection,
    method: &str,
    codes: &[String],
) -> ReadResult<Map<String, Value>> {
    let mut status_names = BTreeMap::new();
    if table_exists(conn, "Status") {
        let sql = if table_exists(conn, "_fake_sg_retired_entities") {
            "SELECT code, name FROM \"Status\" s \
             WHERE code IS NOT NULL \
             AND NOT EXISTS(SELECT 1 FROM _fake_sg_retired_entities r \
                            WHERE r.entity_type = 'Status' AND r.entity_id = s.id)"
        } else {
            "SELECT code, name FROM \"Status\" WHERE code IS NOT NULL"
        };
        if let Ok(mut stmt) = conn.prepare(sql)
            && let Ok(rows) = stmt.query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
            })
        {
            for row in rows.flatten() {
                status_names.insert(row.0.clone(), row.1.unwrap_or(row.0));
            }
        }
    }
    let mut display_values = Map::new();
    for code in codes {
        if !status_names.is_empty() {
            let Some(name) = status_names.get(code) else {
                return Err(fault(format!(
                    "API {method}() invalid/missing 'status_list' string"
                )));
            };
            display_values.insert(code.clone(), Value::String(name.clone()));
        } else {
            if code.trim().is_empty() {
                return Err(fault(format!(
                    "API {method}() invalid/missing 'status_list' string"
                )));
            }
            display_values.insert(code.clone(), Value::String(code.clone()));
        }
    }
    Ok(display_values)
}

/// Convert a display name into Shotgun's base `sg_<name>` internal field name.
fn base_custom_field_name(display_name: &str) -> String {
    let mut name = String::with_capacity(display_name.len() + 3);
    name.push_str("sg_");
    for ch in display_name.chars() {
        let lower = ch.to_ascii_lowercase();
        if lower.is_ascii_alphanumeric() || lower == '_' {
            name.push(lower);
        } else {
            name.push('_');
        }
    }
    name
}

/// Convert a PascalCase entity type name (e.g. `CustomEntity01`) to `snake_case`.
fn pascal_to_snake(name: &str) -> String {
    let mut out = String::with_capacity(name.len() + 4);
    for (idx, ch) in name.chars().enumerate() {
        if ch.is_ascii_uppercase() {
            if idx > 0 {
                out.push('_');
            }
            out.push(ch.to_ascii_lowercase());
        } else {
            out.push(ch);
        }
    }
    out
}

/// Pluralize a snake_case entity name the way Shotgun names reverse fields.
fn plural_snake(entity_type: &str) -> String {
    let snake = pascal_to_snake(entity_type);
    if let Some(stem) = snake.strip_suffix('y') {
        format!("{stem}ies")
    } else if snake.ends_with('s')
        || snake.ends_with('x')
        || snake.ends_with("ch")
        || snake.ends_with("sh")
    {
        format!("{snake}es")
    } else {
        format!("{snake}s")
    }
}

/// Format an internal connection name into title-cased display text.
fn title_case_connection(name: &str) -> String {
    name.split('_')
        .filter(|part| !part.is_empty())
        .map(|part| {
            let mut chars = part.chars();
            match chars.next() {
                Some(first) => {
                    let mut word = first.to_uppercase().to_string();
                    word.push_str(&chars.as_str().to_ascii_lowercase());
                    word
                }
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Pick the first available field name on `entity` starting with `base`, then `base_1`, `base_2`, ...
fn next_available_field_name(entity: &Entity, base: &str) -> String {
    if !entity.fields.contains_key(base) {
        return base.to_owned();
    }
    let mut suffix = 1u64;
    loop {
        let candidate = format!("{base}_{suffix}");
        if !entity.fields.contains_key(&candidate) {
            return candidate;
        }
        suffix += 1;
    }
}

/// Collect all physical column names (lowercased) currently used on an entity table.
fn used_columns(entity: &Entity) -> BTreeSet<String> {
    let mut used = BTreeSet::from(["id".to_owned()]);
    for field in entity.fields.values() {
        match &field.storage {
            FieldStorage::None => {}
            FieldStorage::Scalar(col) => {
                used.insert(col.to_ascii_lowercase());
            }
            FieldStorage::EntityRef {
                type_column,
                id_column,
            } => {
                used.insert(type_column.to_ascii_lowercase());
                used.insert(id_column.to_ascii_lowercase());
            }
        }
    }
    used
}

/// Choose a unique physical column name using SQLite's case-insensitive column rules.
fn unique_column(preferred: &str, used: &mut BTreeSet<String>) -> String {
    let mut name = preferred.to_owned();
    while !used.insert(name.to_ascii_lowercase()) {
        name.push('_');
    }
    name
}

/// Ensure auxiliary schema-change tables exist in the active SQLite transaction.
fn ensure_auxiliary_tables(tx: &Transaction<'_>) -> rusqlite::Result<()> {
    tx.execute_batch(&format!(
        "CREATE TABLE IF NOT EXISTS {PROJECT_VISIBILITY_TABLE} (
            project_id INTEGER NOT NULL,
            entity_type TEXT NOT NULL,
            field_name TEXT NOT NULL,
            visible INTEGER NOT NULL,
            PRIMARY KEY (project_id, entity_type, field_name)
        );
        CREATE TABLE IF NOT EXISTS {RETIRED_FIELDS_TABLE} (
            entity_type TEXT NOT NULL,
            field_name TEXT NOT NULL,
            PRIMARY KEY (entity_type, field_name)
        );
        CREATE TABLE IF NOT EXISTS {RETIRED_FIELD_SNAPSHOTS_TABLE} (
            entity_type TEXT NOT NULL,
            field_name TEXT NOT NULL,
            display_column_id INTEGER,
            data_type TEXT NOT NULL,
            display_name TEXT,
            description TEXT,
            value_column TEXT,
            entity_type_column TEXT,
            entity_id_column TEXT,
            official_schema TEXT,
            javascript_schema TEXT,
            inferred_schema TEXT,
            PRIMARY KEY (entity_type, field_name)
        );"
    ))
}

/// Persist a single field row into `_fake_sg_display_columns`.
fn upsert_display_column(
    tx: &Transaction<'_>,
    entity_type: &str,
    field_name: &str,
    field: &Field,
) -> rusqlite::Result<()> {
    let (value_column, entity_type_column, entity_id_column) = field.storage.to_columns();
    tx.execute(
        "INSERT OR REPLACE INTO _fake_sg_display_columns \
         (entity_type, name, display_column_id, data_type, display_name, description, \
          value_column, entity_type_column, entity_id_column, \
          official_schema, javascript_schema, inferred_schema) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
        params![
            entity_type,
            field_name,
            field.display_column_id,
            field.data_type.as_str(),
            field.display_name,
            field.description,
            value_column,
            entity_type_column,
            entity_id_column,
            field.official_schema().map(Value::to_string),
            field.javascript_schema().map(Value::to_string),
            field.inferred_schema().map(Value::to_string),
        ],
    )?;
    Ok(())
}

/// Return the display name for an entity type from its official schema, falling back to its code name.
fn entity_display_label(schema: &Schema, entity_type: &str) -> String {
    schema
        .entities
        .get(entity_type)
        .and_then(|e| e.official_schema.as_ref())
        .and_then(|v| v.pointer("/name/value"))
        .and_then(Value::as_str)
        .unwrap_or(entity_type)
        .to_owned()
}

/// Construct a reverse `multi_entity` field on `target_entity` for a custom single-entity field.
fn build_single_entity_reverse_field(
    source_entity: &str,
    source_display_label: &str,
    source_field: &str,
    source_field_display_name: &str,
    target_entity: &str,
    rev_field_name: &str,
) -> ReadResult<Field> {
    let rev_display_name = format!("{source_display_label} <-> {source_field_display_name}");
    let official = json!({
        "name": {"value": rev_display_name, "editable": true},
        "description": {"value": "", "editable": true},
        "custom_metadata": {"value": "", "editable": true},
        "entity_type": {"value": target_entity, "editable": false},
        "data_type": {"value": "multi_entity", "editable": false},
        "editable": {"value": true, "editable": false},
        "mandatory": {"value": false, "editable": false},
        "unique": {"value": false, "editable": false},
        "properties": {
            "default_value": {"value": Value::Null, "editable": false},
            "summary_default": {"value": "none", "editable": true},
            "valid_types": {"value": [source_entity], "editable": false}
        },
        "visible": {"value": true, "editable": true},
        "ui_value_displayable": {"value": false, "editable": false}
    });
    let javascript = json!({
        "data_type": "multi_entity",
        "entity_type": target_entity,
        "field_type": "dynamic",
        "name": rev_field_name,
        "display_name": rev_display_name,
        "allowed_entity_types": [source_entity],
        "inverse_association": format!("{source_entity}.{source_field}"),
        "reverse_of": {"entity_type": source_entity, "name": source_field}
    });
    Ok(Field {
        display_column_id: None,
        data_type: FieldType::new(
            "multi_entity",
            Metadata::new(Some(official), Some(javascript), None),
        )?,
        display_name: Some(rev_display_name),
        description: Some(String::new()),
        storage: FieldStorage::None,
    })
}

/// Look up or allocate a stable synthetic `DisplayColumn` ID for `(entity_type, field_name)`.
pub(super) fn display_column_id(
    tx: &Transaction<'_>,
    entity_type: &str,
    field_name: &str,
) -> ReadResult<i64> {
    tx.execute_batch(
        "CREATE TABLE IF NOT EXISTS _fake_sg_display_column_ids (
            entity_type TEXT NOT NULL,
            field_name TEXT NOT NULL,
            display_column_id INTEGER NOT NULL,
            PRIMARY KEY (entity_type, field_name)
        )",
    )?;
    if let Some(existing) = tx
        .query_row(
            "SELECT display_column_id FROM _fake_sg_display_column_ids \
             WHERE entity_type = ?1 AND field_name = ?2",
            params![entity_type, field_name],
            |row| row.get::<_, i64>(0),
        )
        .optional()?
    {
        return Ok(existing);
    }
    let allocated = super::event_log::next_sequence_id(tx, "DisplayColumn")?;
    tx.execute(
        "INSERT INTO _fake_sg_display_column_ids (entity_type, field_name, display_column_id) \
         VALUES (?1, ?2, ?3)",
        params![entity_type, field_name, allocated],
    )?;
    Ok(allocated)
}

/// Refuse a schema field edit when the caller's role lacks the governing
/// `DisplayColumn` rule: `create_entity` to create, the generic `update_field`
/// to update, and `retire_entity` to delete, as observed on the source. Its
/// fault for deletes also carries a Ruby backtrace, which fake-sg leaves out.
fn check_field_permission(
    schema: &Schema,
    transaction: &Transaction<'_>,
    rule_type: &str,
    method: &str,
    action: &str,
) -> ReadResult<()> {
    if let Some(permissions) = super::permissions::ReadPermissions::load(schema, transaction)?
        && !permissions.entity_allows(rule_type, "DisplayColumn")?
    {
        return Err(fault(format!(
            "API {method}() RuntimeError: User doesn't have permission to {action}"
        )));
    }
    Ok(())
}

/// Handle `schema_field_create`: validate parameters, alter SQLite, and update schema metadata.
pub(super) fn schema_field_create(
    schema: &mut Schema,
    database: &Database,
    params: Option<&Value>,
    claim: Option<&Claim>,
    session_uuid: Option<&str>,
) -> ReadResult<Value> {
    let mut conn = database.open_read_write()?;
    conn.busy_timeout(Duration::from_secs(5))?;
    let prefs = SitePreferences::load(&conn)?;
    let empty = json!({});
    let params = params.unwrap_or(&empty);

    let entity_type =
        require_entity_type(schema, &prefs, "schema_field_create", params)?.to_owned();

    let data_type = params
        .get("data_type")
        .and_then(Value::as_str)
        .unwrap_or("");
    if !VALID_CREATABLE_TYPES.contains(&data_type) {
        return Err(fault(format!(
            "API schema_field_create() can't create '{data_type}' data type.  Valid data types:\n{}",
            ruby_string_array(VALID_CREATABLE_TYPES)
        )));
    }
    if data_type == "uuid" {
        return Err(fault(
            "API schema_field_create() NoMethodError: undefined method '[]' for nil",
        ));
    }

    let props = parse_properties("schema_field_create", params)?;

    let mut display_name: Option<String> = None;
    let mut description = String::new();
    let mut custom_metadata = String::new();
    let mut summary_default = "none".to_owned();
    let mut default_value: Option<Value> = None;
    let mut default_value_raw: Option<&Value> = None;
    let mut valid_values: Option<Vec<String>> = None;
    let mut valid_types: Option<Vec<String>> = None;
    let mut unique = false;
    let mut open_in_new_window = true;
    let mut calculated_function: Option<String> = None;
    let mut renderer: Option<String> = None;

    for (prop_name, value, raw_item) in &props {
        check_property_name("schema_field_create", data_type, prop_name, raw_item)?;
        match *prop_name {
            "name" => {
                let Some(text) = value.as_str().filter(|s| !s.trim().is_empty()) else {
                    return Err(fault(format!(
                        "API schema_field_create() invalid/missing 'name' value string:\n{}",
                        ruby_value(raw_item)
                    )));
                };
                display_name = Some(text.to_owned());
            }
            "description" => {
                description = value.as_str().unwrap_or("").to_owned();
            }
            "custom_metadata" => {
                custom_metadata = value.as_str().unwrap_or("").to_owned();
            }
            "summary_default" => {
                summary_default =
                    check_summary_default("schema_field_create", data_type, value, raw_item)?;
            }
            "default_value" => {
                default_value = Some((*value).clone());
                default_value_raw = Some(*raw_item);
            }
            "valid_values" => {
                let Some(arr) = value.as_array() else {
                    return Err(fault(format!(
                        "API schema_field_create() 'valid_values' value expected Array:\n{}",
                        ruby_value(raw_item)
                    )));
                };
                let mut vals = Vec::with_capacity(arr.len());
                for item in arr {
                    let Some(s) = item.as_str() else {
                        return Err(fault(format!(
                            "API schema_field_create() invalid 'valid_values' element:\n{}",
                            ruby_value(raw_item)
                        )));
                    };
                    vals.push(s.to_owned());
                }
                valid_values = Some(vals);
            }
            "valid_types" => {
                valid_types = Some(check_valid_types(
                    schema,
                    &prefs,
                    "schema_field_create",
                    data_type,
                    value,
                    raw_item,
                )?);
            }
            "unique" => {
                unique = value.as_bool().unwrap_or(false);
            }
            "open_in_new_window" => {
                open_in_new_window = value.as_bool().unwrap_or(true);
            }
            "calculated_function" => {
                calculated_function = value.as_str().map(str::to_owned);
            }
            "renderer" => {
                renderer = value.as_str().map(str::to_owned);
            }
            "visible" => {
                // Accepted in property list during creation; global visibility is always true.
            }
            _ => {}
        }
    }

    let Some(display_name) = display_name else {
        return Err(fault(
            "API schema_field_create() missing required 'properties' [\"name\"]",
        ));
    };

    // Type-specific required property and value checks matching Shotgun.
    let mut official_props = Map::new();
    let mut status_display_values: Option<Map<String, Value>> = None;

    match data_type {
        "checkbox" => {
            let Some(Value::Bool(flag)) = default_value else {
                return Err(fault(
                    "API schema_field_create() Crud::ParameterError: Only true or false allowed in checkbox",
                ));
            };
            official_props.insert(
                "default_value".to_owned(),
                json!({"value": flag, "editable": true}),
            );
            official_props.insert(
                "summary_default".to_owned(),
                json!({"value": summary_default, "editable": true}),
            );
        }
        "list" => {
            let Some(vals) = &valid_values else {
                return Err(fault(
                    "API schema_field_create() missing required 'properties' [\"valid_values\"]",
                ));
            };
            let def_val = match &default_value {
                None | Some(Value::Null) => Value::Null,
                Some(Value::String(s)) if vals.contains(s) => Value::String(s.clone()),
                _ => {
                    return Err(fault(format!(
                        "API schema_field_create() 'default_value' not in valid_values :\n{}",
                        ruby_value(default_value_raw.unwrap_or(&Value::Null))
                    )));
                }
            };
            official_props.insert(
                "default_value".to_owned(),
                json!({"value": def_val, "editable": true}),
            );
            official_props.insert(
                "summary_default".to_owned(),
                json!({"value": summary_default, "editable": true}),
            );
            official_props.insert(
                "valid_values".to_owned(),
                json!({"value": vals, "editable": true}),
            );
        }
        "status_list" => {
            let Some(vals) = &valid_values else {
                return Err(fault(
                    "API schema_field_create() missing required 'properties' [\"valid_values\"]",
                ));
            };
            let display_map = resolve_status_display_values(&conn, "schema_field_create", vals)?;
            let def_val = match &default_value {
                None | Some(Value::Null) => String::new(),
                Some(Value::String(s)) if s.is_empty() || vals.contains(s) => s.clone(),
                _ => {
                    return Err(fault(format!(
                        "API schema_field_create() 'default_value' not in valid_values :\n{}",
                        ruby_value(default_value_raw.unwrap_or(&Value::Null))
                    )));
                }
            };
            status_display_values = Some(display_map.clone());
            official_props.insert(
                "default_value".to_owned(),
                json!({"value": def_val, "editable": true}),
            );
            official_props.insert(
                "summary_default".to_owned(),
                json!({"value": summary_default, "editable": true}),
            );
            official_props.insert(
                "valid_values".to_owned(),
                json!({"value": vals, "editable": true}),
            );
            official_props.insert(
                "display_values".to_owned(),
                json!({"value": Value::Object(display_map), "editable": false}),
            );
            official_props.insert(
                "hidden_values".to_owned(),
                json!({"value": [], "editable": false}),
            );
        }
        "entity" => {
            let Some(types) = &valid_types else {
                return Err(fault(
                    "API schema_field_create() missing required 'properties' [\"valid_types\"]",
                ));
            };
            official_props.insert(
                "default_value".to_owned(),
                json!({"value": Value::Null, "editable": false}),
            );
            official_props.insert(
                "summary_default".to_owned(),
                json!({"value": summary_default, "editable": true}),
            );
            official_props.insert(
                "valid_types".to_owned(),
                json!({"value": types, "editable": true}),
            );
        }
        "multi_entity" => {
            let Some(types) = &valid_types else {
                return Err(fault(
                    "API schema_field_create() missing required 'properties' [\"valid_types\"]",
                ));
            };
            official_props.insert(
                "default_value".to_owned(),
                json!({"value": Value::Null, "editable": false}),
            );
            official_props.insert(
                "summary_default".to_owned(),
                json!({"value": summary_default, "editable": true}),
            );
            official_props.insert(
                "valid_types".to_owned(),
                json!({"value": types, "editable": false}),
            );
        }
        "url" => {
            official_props.insert(
                "default_value".to_owned(),
                json!({"value": Value::Null, "editable": false}),
            );
            official_props.insert(
                "summary_default".to_owned(),
                json!({"value": summary_default, "editable": true}),
            );
            official_props.insert(
                "open_in_new_window".to_owned(),
                json!({"value": open_in_new_window, "editable": true}),
            );
        }
        "calculated" => {
            let Some(func) = calculated_function.filter(|f| !f.trim().is_empty()) else {
                return Err(fault(
                    "API schema_field_create() NoMethodError: undefined method 'strip' for nil",
                ));
            };
            let rend = match renderer.as_deref() {
                Some("number") => "float".to_owned(),
                Some(other) => other.to_owned(),
                None => super::computed::infer_calculated_renderer(
                    schema,
                    &schema.entities[&entity_type],
                    &func,
                )?
                .to_owned(),
            };
            official_props.insert(
                "default_value".to_owned(),
                json!({"value": Value::Null, "editable": false}),
            );
            official_props.insert(
                "summary_default".to_owned(),
                json!({"value": "none", "editable": true}),
            );
            official_props.insert(
                "calculated_function".to_owned(),
                json!({"value": func, "editable": true}),
            );
            official_props.insert(
                "renderer".to_owned(),
                json!({"value": rend, "editable": true}),
            );
        }
        _ => {
            official_props.insert(
                "default_value".to_owned(),
                json!({"value": Value::Null, "editable": false}),
            );
            official_props.insert(
                "summary_default".to_owned(),
                json!({"value": summary_default, "editable": true}),
            );
        }
    }

    let base_name = base_custom_field_name(&display_name);
    let field_name = next_available_field_name(&schema.entities[&entity_type], &base_name);

    // Check retired fields tombstone before altering the database.
    if table_exists(&conn, RETIRED_FIELDS_TABLE) {
        let is_retired: bool = conn.query_row(
            &format!(
                "SELECT EXISTS(SELECT 1 FROM {RETIRED_FIELDS_TABLE} \
                 WHERE entity_type = ?1 AND field_name = ?2)"
            ),
            params![&entity_type, &field_name],
            |row| row.get(0),
        )?;
        if is_retired {
            return Err(fault(format!(
                "API schema_field_create() failed, there is a retired field with the same \
                 field_name: {field_name}. Delete the retired field forever from the Trash Page \
                 in Shotgun and try again."
            )));
        }
    }

    let official_schema = json!({
        "name": {"value": display_name, "editable": true},
        "description": {"value": description, "editable": true},
        "custom_metadata": {"value": custom_metadata, "editable": true},
        "entity_type": {"value": entity_type, "editable": false},
        "data_type": {"value": data_type, "editable": false},
        "editable": {"value": data_type != "calculated", "editable": false},
        "mandatory": {"value": false, "editable": false},
        "unique": {"value": unique, "editable": false},
        "properties": Value::Object(official_props),
        "visible": {"value": true, "editable": true},
        "ui_value_displayable": {"value": true, "editable": false}
    });

    let mut js_meta = json!({
        "data_type": data_type,
        "entity_type": entity_type,
        "field_type": "dynamic",
        "name": field_name,
        "display_name": display_name,
        "description": description,
    });
    if let Some(vals) = &valid_values {
        if data_type == "list" {
            js_meta["values"] = json!(vals);
        } else if data_type == "status_list" {
            js_meta["status_list_subset"] = json!(vals);
        }
    }
    if let Some(types) = &valid_types {
        js_meta["allowed_entity_types"] = json!(types);
    }
    let _ = status_display_values;

    // Prepare storage, reverse fields, and optional connection entity.
    let mut used = used_columns(&schema.entities[&entity_type]);
    let mut reverse_additions: Vec<(String, String, Field)> = Vec::new();
    let mut new_connection_entity: Option<(String, Entity)> = None;
    let mut inferred_meta: Option<Value> = None;

    let storage = match data_type {
        "calculated" => FieldStorage::None,
        "entity" => {
            let type_column = unique_column(&format!("{field_name}__type"), &mut used);
            let id_column = unique_column(&format!("{field_name}__id"), &mut used);
            let source_label = entity_display_label(schema, &entity_type);
            let rev_base = format!("sg_{}", plural_snake(&entity_type));
            let mut inverse_list = Vec::new();
            let mut reverse_fields_map = Map::new();
            for target in valid_types.as_deref().unwrap_or(&[]) {
                let rev_name = next_available_field_name(&schema.entities[target], &rev_base);
                let rev_field = build_single_entity_reverse_field(
                    &entity_type,
                    &source_label,
                    &field_name,
                    &display_name,
                    target,
                    &rev_name,
                )?;
                inverse_list.push(Value::String(format!("{target}.{rev_name}")));
                reverse_fields_map.insert(target.clone(), Value::String(rev_name.clone()));
                reverse_additions.push((target.clone(), rev_name, rev_field));
            }
            js_meta["inverse_association"] = Value::Array(inverse_list);
            js_meta["reverse_fields"] = Value::Object(reverse_fields_map);
            FieldStorage::EntityRef {
                type_column,
                id_column,
            }
        }
        "multi_entity" => {
            let target = valid_types
                .as_deref()
                .and_then(|t| t.first())
                .cloned()
                .ok_or_else(|| {
                    fault(
                        "API schema_field_create() missing required 'properties' [\"valid_types\"]",
                    )
                })?;
            let conn_entity_name = format!("{entity_type}_{field_name}_Connection");
            let src_field_name = pascal_to_snake(&entity_type);
            let dst_field_name = if target == entity_type {
                format!("parent_{}", pascal_to_snake(&target))
            } else {
                pascal_to_snake(&target)
            };
            let rev_base = format!(
                "{}_{field_name}_{}",
                pascal_to_snake(&entity_type),
                plural_snake(&entity_type)
            );
            let rev_name = if target == entity_type {
                // Avoid colliding with the forward field itself on self-referencing links.
                let mut candidate = next_available_field_name(&schema.entities[&target], &rev_base);
                if candidate == field_name {
                    candidate = format!("{rev_base}_1");
                }
                candidate
            } else {
                next_available_field_name(&schema.entities[&target], &rev_base)
            };

            let conn_display = title_case_connection(&conn_entity_name);
            let mut conn_fields = BTreeMap::new();
            conn_fields.insert(
                "id".to_owned(),
                Field {
                    display_column_id: None,
                    data_type: FieldType::new(
                        "number",
                        Metadata::new(
                            Some(json!({
                                "name": {"value": "Id", "editable": false},
                                "description": {"value": "", "editable": true},
                                "custom_metadata": {"value": "", "editable": true},
                                "entity_type": {"value": conn_entity_name, "editable": false},
                                "data_type": {"value": "number", "editable": false},
                                "editable": {"value": false, "editable": false},
                                "mandatory": {"value": false, "editable": false},
                                "unique": {"value": false, "editable": false},
                                "properties": {
                                    "default_value": {"value": Value::Null, "editable": false},
                                    "summary_default": {"value": "none", "editable": false}
                                },
                                "visible": {"value": true, "editable": false},
                                "ui_value_displayable": {"value": true, "editable": false}
                            })),
                            None,
                            None,
                        ),
                    )?,
                    display_name: Some("Id".to_owned()),
                    description: Some(String::new()),
                    storage: FieldStorage::Scalar("id".to_owned()),
                },
            );
            for (ep_name, ep_target) in
                [(&src_field_name, &entity_type), (&dst_field_name, &target)]
            {
                let ep_label = entity_display_label(schema, ep_target);
                conn_fields.insert(
                    ep_name.clone(),
                    Field {
                        display_column_id: None,
                        data_type: FieldType::new(
                            "entity",
                            Metadata::new(
                                Some(json!({
                                    "name": {"value": ep_label, "editable": true},
                                    "description": {"value": "", "editable": true},
                                    "custom_metadata": {"value": "", "editable": true},
                                    "entity_type": {"value": conn_entity_name, "editable": false},
                                    "data_type": {"value": "entity", "editable": false},
                                    "editable": {"value": true, "editable": false},
                                    "mandatory": {"value": false, "editable": false},
                                    "unique": {"value": false, "editable": false},
                                    "properties": {
                                        "default_value": {"value": Value::Null, "editable": false},
                                        "summary_default": {"value": "none", "editable": true},
                                        "valid_types": {"value": [ep_target], "editable": false}
                                    },
                                    "visible": {"value": true, "editable": false},
                                    "ui_value_displayable": {"value": false, "editable": false}
                                })),
                                Some(json!({
                                    "data_type": "entity",
                                    "entity_type": conn_entity_name,
                                    "name": ep_name,
                                    "allowed_entity_types": [ep_target]
                                })),
                                None,
                            ),
                        )?,
                        display_name: Some(ep_label),
                        description: Some(String::new()),
                        storage: FieldStorage::EntityRef {
                            type_column: format!("{ep_name}__type"),
                            id_column: format!("{ep_name}__id"),
                        },
                    },
                );
            }
            new_connection_entity = Some((
                conn_entity_name.clone(),
                Entity {
                    official_schema: Some(json!({
                        "name": {"value": conn_display, "editable": false},
                        "visible": {"value": true, "editable": false}
                    })),
                    javascript_schema: Some(json!({"name": conn_display})),
                    inferred_schema: None,
                    fields: conn_fields,
                },
            ));

            let source_plural_label = format!("{}s", entity_display_label(schema, &entity_type));
            let rev_display = format!("{source_plural_label} <-> {display_name}");
            let rev_official = json!({
                "name": {"value": rev_display, "editable": true},
                "description": {"value": "", "editable": true},
                "custom_metadata": {"value": "", "editable": true},
                "entity_type": {"value": target, "editable": false},
                "data_type": {"value": "multi_entity", "editable": false},
                "editable": {"value": true, "editable": false},
                "mandatory": {"value": false, "editable": false},
                "unique": {"value": false, "editable": false},
                "properties": {
                    "default_value": {"value": Value::Null, "editable": false},
                    "summary_default": {"value": "none", "editable": true},
                    "valid_types": {"value": [entity_type], "editable": false}
                },
                "visible": {"value": true, "editable": true},
                "ui_value_displayable": {"value": false, "editable": false}
            });
            let rev_js = json!({
                "data_type": "multi_entity",
                "entity_type": target,
                "field_type": "dynamic",
                "name": rev_name,
                "display_name": rev_display,
                "allowed_entity_types": [entity_type],
                "through_join_entity_type": conn_entity_name,
                "inverse_association": format!("{entity_type}.{field_name}")
            });
            let rev_inferred = json!({
                "through_join_entity_type": conn_entity_name,
                "fake_sg_source_field": dst_field_name,
                "fake_sg_target_field": src_field_name,
                "allowed_entity_types": [entity_type],
                "inverse_association": format!("{entity_type}.{field_name}")
            });
            reverse_additions.push((
                target.clone(),
                rev_name.clone(),
                Field {
                    display_column_id: None,
                    data_type: FieldType::new(
                        "multi_entity",
                        Metadata::new(Some(rev_official), Some(rev_js), Some(rev_inferred)),
                    )?,
                    display_name: Some(rev_display),
                    description: Some(String::new()),
                    storage: FieldStorage::None,
                },
            ));

            js_meta["through_join_entity_type"] = Value::String(conn_entity_name.clone());
            js_meta["inverse_association"] = Value::String(format!("{target}.{rev_name}"));
            inferred_meta = Some(json!({
                "through_join_entity_type": conn_entity_name,
                "fake_sg_source_field": src_field_name,
                "fake_sg_target_field": dst_field_name,
                "allowed_entity_types": [target],
                "inverse_association": format!("{target}.{rev_name}")
            }));
            FieldStorage::None
        }
        _ => FieldStorage::Scalar(unique_column(&field_name, &mut used)),
    };

    let new_field = Field {
        display_column_id: None,
        data_type: FieldType::new(
            data_type,
            Metadata::new(Some(official_schema), Some(js_meta), inferred_meta),
        )?,
        display_name: Some(display_name),
        description: Some(description),
        storage,
    };

    // Execute SQLite DDL and catalog inserts in one atomic transaction.
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    ensure_auxiliary_tables(&tx)?;

    match &new_field.storage {
        FieldStorage::None => {}
        FieldStorage::Scalar(col) => {
            let sql_type = schema::scalar_type(&new_field.data_type).unwrap_or("TEXT");
            tx.execute_batch(&format!(
                "ALTER TABLE {} ADD COLUMN {} {sql_type}",
                schema::quote(&entity_type),
                schema::quote(col)
            ))?;
        }
        FieldStorage::EntityRef {
            type_column,
            id_column,
        } => {
            tx.execute_batch(&format!(
                "ALTER TABLE {} ADD COLUMN {} TEXT; \
                 ALTER TABLE {} ADD COLUMN {} INTEGER;",
                schema::quote(&entity_type),
                schema::quote(type_column),
                schema::quote(&entity_type),
                schema::quote(id_column),
            ))?;
        }
    }

    if let Some((conn_name, conn_entity)) = &new_connection_entity {
        let mut defs = vec!["\"id\" INTEGER PRIMARY KEY".to_owned()];
        for field in conn_entity.fields.values() {
            if let FieldStorage::EntityRef {
                type_column,
                id_column,
            } = &field.storage
            {
                defs.push(format!("{} TEXT", schema::quote(type_column)));
                defs.push(format!("{} INTEGER", schema::quote(id_column)));
            }
        }
        tx.execute_batch(&format!(
            "CREATE TABLE {} ({})",
            schema::quote(conn_name),
            defs.join(", ")
        ))?;
        tx.execute(
            "INSERT INTO _fake_sg_entities (name, official_schema, javascript_schema, inferred_schema) \
             VALUES (?1, ?2, ?3, ?4)",
            params![
                conn_name,
                conn_entity.official_schema.as_ref().map(Value::to_string),
                conn_entity.javascript_schema.as_ref().map(Value::to_string),
                conn_entity.inferred_schema.as_ref().map(Value::to_string),
            ],
        )?;
        for (cf_name, cf) in &conn_entity.fields {
            upsert_display_column(&tx, conn_name, cf_name, cf)?;
        }
    }

    upsert_display_column(&tx, &entity_type, &field_name, &new_field)?;
    for (rev_entity, rev_name, rev_field) in &reverse_additions {
        upsert_display_column(&tx, rev_entity, rev_name, rev_field)?;
    }

    super::write::initialize_actor(schema, &tx, claim)?;
    check_field_permission(
        schema,
        &tx,
        "create_entity",
        "schema_field_create",
        "create a Field",
    )?;
    super::event_log::initialize_session(&tx, session_uuid)?;
    let dc_id = display_column_id(&tx, &entity_type, &field_name)?;
    super::event_log::log_display_column_new(schema, &tx, dc_id, &field_name)?;

    tx.commit()?;

    // Update the in-memory schema only after SQLite commits.
    if let Some((conn_name, conn_entity)) = new_connection_entity {
        schema.entities.insert(conn_name, conn_entity);
    }
    schema
        .entities
        .get_mut(&entity_type)
        .expect("validated entity exists")
        .fields
        .insert(field_name.clone(), new_field);
    for (rev_entity, rev_name, rev_field) in reverse_additions {
        if let Some(ent) = schema.entities.get_mut(&rev_entity) {
            ent.fields.insert(rev_name, rev_field);
        }
    }

    Ok(Value::String(field_name))
}

/// Return whether a field is user-defined (custom) and therefore eligible for visibility edits or deletion.
fn is_custom_field(field: &Field) -> bool {
    field
        .official_schema()
        .and_then(|v| v.pointer("/visible/editable"))
        .and_then(Value::as_bool)
        == Some(true)
        || field
            .javascript_schema()
            .and_then(|v| v.get("field_type"))
            .and_then(Value::as_str)
            == Some("dynamic")
}

/// Handle `schema_field_update`: validate property edits, persist to SQLite, and update schema.
pub(super) fn schema_field_update(
    schema: &mut Schema,
    database: &Database,
    params: Option<&Value>,
    claim: Option<&Claim>,
    session_uuid: Option<&str>,
) -> ReadResult<Value> {
    let mut conn = database.open_read_write()?;
    conn.busy_timeout(Duration::from_secs(5))?;
    let prefs = SitePreferences::load(&conn)?;
    let empty = json!({});
    let params = params.unwrap_or(&empty);

    let entity_type =
        require_entity_type(schema, &prefs, "schema_field_update", params)?.to_owned();
    let field_name = params
        .get("field_name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let Some(existing_field) = schema.entities[&entity_type]
        .fields
        .get(&field_name)
        .filter(|f| f.official_schema().is_some())
        .cloned()
    else {
        return Err(fault(format!(
            "API schema_field_update() {entity_type}.{field_name} doesn't exist:\n{}",
            ruby_value(params)
        )));
    };

    let props = parse_properties("schema_field_update", params)?;
    let data_type = existing_field.data_type.as_str().to_owned();
    let project_id = resolve_project_id(&conn, Some(params));

    let mut updated_field = existing_field.clone();
    let mut official = updated_field
        .official_schema()
        .cloned()
        .unwrap_or_else(|| json!({}));
    let mut javascript = updated_field.javascript_schema().cloned();
    let mut visibility_update: Option<(i64, bool)> = None;
    let mut pending_default_value: Option<(Value, &Value)> = None;
    let mut updated_valid_values: Option<Vec<String>> = None;
    let mut updated_valid_types: Option<Vec<String>> = None;
    let mut updated_formula: Option<String> = None;
    let mut renderer_given = false;

    for (prop_name, value, raw_item) in &props {
        if *prop_name == "unique" {
            return Err(fault(
                "API schema_field_update() does not support updating 'unique'.",
            ));
        }
        check_property_name("schema_field_update", &data_type, prop_name, raw_item)?;
        match *prop_name {
            "visible" => {
                if params.get("project").is_none_or(Value::is_null) {
                    return Err(fault(
                        "API schema_field_update(): The 'visible' property requires a project to be updated.",
                    ));
                }
                if !is_custom_field(&existing_field) {
                    return Err(fault(
                        "API schema_field_update(): The 'visible' property can only be edited for user-defined fields.",
                    ));
                }
                let Some(flag) = value.as_bool() else {
                    return Err(fault(format!(
                        "API schema_field_update() invalid 'visible' value:\n{}",
                        ruby_value(raw_item)
                    )));
                };
                if let Some(pid) = project_id {
                    visibility_update = Some((pid, flag));
                }
            }
            "name" => {
                let Some(text) = value.as_str().filter(|s| !s.trim().is_empty()) else {
                    return Err(fault(format!(
                        "API schema_field_update() invalid/missing 'name' value string:\n{}",
                        ruby_value(raw_item)
                    )));
                };
                if let Some(obj) = official.get_mut("name").and_then(Value::as_object_mut) {
                    obj.insert("value".to_owned(), Value::String(text.to_owned()));
                }
                if let Some(js) = javascript.as_mut().and_then(Value::as_object_mut) {
                    js.insert("display_name".to_owned(), Value::String(text.to_owned()));
                }
                updated_field.display_name = Some(text.to_owned());
            }
            "description" => {
                let text = value.as_str().unwrap_or("").to_owned();
                if let Some(obj) = official
                    .get_mut("description")
                    .and_then(Value::as_object_mut)
                {
                    obj.insert("value".to_owned(), Value::String(text.clone()));
                }
                if let Some(js) = javascript.as_mut().and_then(Value::as_object_mut) {
                    js.insert("description".to_owned(), Value::String(text.clone()));
                }
                updated_field.description = Some(text);
            }
            "custom_metadata" => {
                let text = value.as_str().unwrap_or("").to_owned();
                if let Some(obj) = official
                    .get_mut("custom_metadata")
                    .and_then(Value::as_object_mut)
                {
                    obj.insert("value".to_owned(), Value::String(text));
                } else if let Some(root) = official.as_object_mut() {
                    root.insert(
                        "custom_metadata".to_owned(),
                        json!({"value": text, "editable": true}),
                    );
                }
            }
            "summary_default" => {
                let summary =
                    check_summary_default("schema_field_update", &data_type, value, raw_item)?;
                if let Some(prop) = official
                    .pointer_mut("/properties/summary_default")
                    .and_then(Value::as_object_mut)
                {
                    prop.insert("value".to_owned(), Value::String(summary));
                }
            }
            "open_in_new_window" => {
                let Some(flag) = value.as_bool() else {
                    return Err(fault(format!(
                        "API schema_field_update() invalid 'open_in_new_window' value:\n{}",
                        ruby_value(raw_item)
                    )));
                };
                if let Some(prop) = official
                    .pointer_mut("/properties/open_in_new_window")
                    .and_then(Value::as_object_mut)
                {
                    prop.insert("value".to_owned(), Value::Bool(flag));
                }
            }
            "valid_values" => {
                let Some(arr) = value.as_array() else {
                    return Err(fault(format!(
                        "API schema_field_update() 'valid_values' value expected Array:\n{}",
                        ruby_value(raw_item)
                    )));
                };
                let mut vals = Vec::with_capacity(arr.len());
                for item in arr {
                    let Some(s) = item.as_str() else {
                        return Err(fault(format!(
                            "API schema_field_update() invalid 'valid_values' element:\n{}",
                            ruby_value(raw_item)
                        )));
                    };
                    vals.push(s.to_owned());
                }
                if data_type == "status_list" {
                    let display_map =
                        resolve_status_display_values(&conn, "schema_field_update", &vals)?;
                    if let Some(prop) = official
                        .pointer_mut("/properties/display_values")
                        .and_then(Value::as_object_mut)
                    {
                        prop.insert("value".to_owned(), Value::Object(display_map));
                    }
                    if let Some(js) = javascript.as_mut().and_then(Value::as_object_mut) {
                        js.insert("status_list_subset".to_owned(), json!(vals));
                    }
                } else if let Some(js) = javascript.as_mut().and_then(Value::as_object_mut) {
                    js.insert("values".to_owned(), json!(vals));
                }
                if let Some(prop) = official
                    .pointer_mut("/properties/valid_values")
                    .and_then(Value::as_object_mut)
                {
                    prop.insert("value".to_owned(), json!(vals));
                }
                updated_valid_values = Some(vals);
            }
            "default_value" => {
                pending_default_value = Some(((*value).clone(), *raw_item));
            }
            "valid_types" => {
                let editable = official
                    .pointer("/properties/valid_types/editable")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                if !editable {
                    return Err(fault(format!(
                        "API schema_field_update() can't update 'valid_types' on this field:\n{}",
                        ruby_value(raw_item)
                    )));
                }
                let types = check_valid_types(
                    schema,
                    &prefs,
                    "schema_field_update",
                    &data_type,
                    value,
                    raw_item,
                )?;
                if let Some(prop) = official
                    .pointer_mut("/properties/valid_types")
                    .and_then(Value::as_object_mut)
                {
                    prop.insert("value".to_owned(), json!(types));
                }
                if let Some(js) = javascript.as_mut().and_then(Value::as_object_mut) {
                    js.insert("allowed_entity_types".to_owned(), json!(types));
                }
                updated_valid_types = Some(types);
            }
            "calculated_function" => {
                let Some(text) = value.as_str().filter(|s| !s.trim().is_empty()) else {
                    return Err(fault(format!(
                        "API schema_field_update() invalid 'calculated_function' value:\n{}",
                        ruby_value(raw_item)
                    )));
                };
                if let Some(prop) = official
                    .pointer_mut("/properties/calculated_function")
                    .and_then(Value::as_object_mut)
                {
                    prop.insert("value".to_owned(), Value::String(text.to_owned()));
                }
                updated_formula = Some(text.to_owned());
            }
            "renderer" => {
                renderer_given = true;
                let Some(text) = value.as_str() else {
                    return Err(fault(format!(
                        "API schema_field_update() invalid 'renderer' value:\n{}",
                        ruby_value(raw_item)
                    )));
                };
                if let Some(prop) = official
                    .pointer_mut("/properties/renderer")
                    .and_then(Value::as_object_mut)
                {
                    prop.insert("value".to_owned(), Value::String(text.to_owned()));
                }
            }
            _ => {}
        }
    }

    // A new formula gets the renderer of its result type unless the request names one.
    if let Some(formula) = updated_formula.filter(|_| !renderer_given) {
        let renderer = super::computed::infer_calculated_renderer(
            schema,
            &schema.entities[&entity_type],
            &formula,
        )?;
        if let Some(prop) = official
            .pointer_mut("/properties/renderer")
            .and_then(Value::as_object_mut)
        {
            prop.insert("value".to_owned(), Value::String(renderer.to_owned()));
        }
    }

    // Validate `default_value` after any `valid_values` update in the same request.
    if let Some((def_val, raw_item)) = pending_default_value {
        match data_type.as_str() {
            "checkbox" => {
                let Some(flag) = def_val.as_bool() else {
                    return Err(fault(
                        "API schema_field_update() Crud::ParameterError: Only true or false allowed in checkbox",
                    ));
                };
                if let Some(prop) = official
                    .pointer_mut("/properties/default_value")
                    .and_then(Value::as_object_mut)
                {
                    prop.insert("value".to_owned(), Value::Bool(flag));
                }
            }
            "list" | "status_list" => {
                let effective_vals: Vec<String> = if let Some(vals) = &updated_valid_values {
                    vals.clone()
                } else {
                    official
                        .pointer("/properties/valid_values/value")
                        .and_then(Value::as_array)
                        .map(|arr| {
                            arr.iter()
                                .filter_map(Value::as_str)
                                .map(str::to_owned)
                                .collect()
                        })
                        .unwrap_or_default()
                };
                let normalized = match &def_val {
                    Value::Null => {
                        if data_type == "status_list" {
                            Value::String(String::new())
                        } else {
                            Value::Null
                        }
                    }
                    Value::String(s) if s.is_empty() && data_type == "status_list" => {
                        Value::String(String::new())
                    }
                    Value::String(s) if effective_vals.contains(s) => Value::String(s.clone()),
                    _ => {
                        return Err(fault(format!(
                            "API schema_field_update() 'default_value' not in valid_values :\n{}",
                            ruby_value(raw_item)
                        )));
                    }
                };
                if let Some(prop) = official
                    .pointer_mut("/properties/default_value")
                    .and_then(Value::as_object_mut)
                {
                    prop.insert("value".to_owned(), normalized);
                }
            }
            _ => {}
        }
    }

    // Sync reverse fields when `valid_types` changes on a custom single-entity field.
    let mut reverse_additions: Vec<(String, String, Field)> = Vec::new();
    let mut reverse_removals: Vec<(String, String)> = Vec::new();
    if let Some(new_types) = &updated_valid_types
        && data_type == "entity"
        && is_custom_field(&existing_field)
    {
        let existing_reverse = collect_single_entity_reverses(schema, &entity_type, &field_name);
        let new_set: BTreeSet<&str> = new_types.iter().map(String::as_str).collect();
        let mut final_reverse_map = Map::new();
        let mut final_inverse_list = Vec::new();

        for (target, rev_name) in &existing_reverse {
            if new_set.contains(target.as_str()) {
                final_reverse_map.insert(target.clone(), Value::String(rev_name.clone()));
                final_inverse_list.push(Value::String(format!("{target}.{rev_name}")));
            } else {
                reverse_removals.push((target.clone(), rev_name.clone()));
            }
        }

        let source_label = entity_display_label(schema, &entity_type);
        let field_display = updated_field
            .display_name
            .clone()
            .unwrap_or_else(|| field_name.clone());
        let rev_base = format!("sg_{}", plural_snake(&entity_type));
        for target in new_types {
            if !existing_reverse.contains_key(target) {
                let rev_name = next_available_field_name(&schema.entities[target], &rev_base);
                let rev_field = build_single_entity_reverse_field(
                    &entity_type,
                    &source_label,
                    &field_name,
                    &field_display,
                    target,
                    &rev_name,
                )?;
                final_reverse_map.insert(target.clone(), Value::String(rev_name.clone()));
                final_inverse_list.push(Value::String(format!("{target}.{rev_name}")));
                reverse_additions.push((target.clone(), rev_name, rev_field));
            }
        }
        if let Some(js) = javascript.as_mut().and_then(Value::as_object_mut) {
            js.insert(
                "inverse_association".to_owned(),
                Value::Array(final_inverse_list),
            );
            js.insert(
                "reverse_fields".to_owned(),
                Value::Object(final_reverse_map),
            );
        }
    }

    updated_field.data_type.metadata_mut().official = Some(official);
    updated_field.data_type.metadata_mut().javascript = javascript;

    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    ensure_auxiliary_tables(&tx)?;

    upsert_display_column(&tx, &entity_type, &field_name, &updated_field)?;

    if let Some((pid, vis)) = visibility_update {
        tx.execute(
            &format!(
                "INSERT OR REPLACE INTO {PROJECT_VISIBILITY_TABLE} \
                 (project_id, entity_type, field_name, visible) VALUES (?1, ?2, ?3, ?4)"
            ),
            params![pid, &entity_type, &field_name, i64::from(vis)],
        )?;
    }

    for (rev_entity, rev_name, rev_field) in &reverse_additions {
        upsert_display_column(&tx, rev_entity, rev_name, rev_field)?;
    }
    for (rev_entity, rev_name) in &reverse_removals {
        tx.execute(
            "DELETE FROM _fake_sg_display_columns WHERE entity_type = ?1 AND name = ?2",
            params![rev_entity, rev_name],
        )?;
        tx.execute(
            &format!(
                "DELETE FROM {PROJECT_VISIBILITY_TABLE} WHERE entity_type = ?1 AND field_name = ?2"
            ),
            params![rev_entity, rev_name],
        )?;
    }

    super::write::initialize_actor(schema, &tx, claim)?;
    check_field_permission(
        schema,
        &tx,
        "update_field",
        "schema_field_update",
        "configure Field properties.",
    )?;
    super::event_log::initialize_session(&tx, session_uuid)?;
    let dc_id = display_column_id(&tx, &entity_type, &field_name)?;
    let old_name = existing_field
        .official_schema()
        .and_then(|v| v.pointer("/name/value"))
        .cloned()
        .unwrap_or(Value::Null);
    let new_name = updated_field
        .official_schema()
        .and_then(|v| v.pointer("/name/value"))
        .cloned()
        .unwrap_or(Value::Null);
    super::event_log::log_display_column_change(
        schema,
        &tx,
        dc_id,
        &field_name,
        "name",
        old_name,
        new_name,
    )?;
    let old_desc = existing_field
        .official_schema()
        .and_then(|v| v.pointer("/description/value"))
        .cloned()
        .unwrap_or(Value::Null);
    let new_desc = updated_field
        .official_schema()
        .and_then(|v| v.pointer("/description/value"))
        .cloned()
        .unwrap_or(Value::Null);
    super::event_log::log_display_column_change(
        schema,
        &tx,
        dc_id,
        &field_name,
        "description",
        old_desc,
        new_desc,
    )?;

    tx.commit()?;

    // Update in-memory schema after commit.
    schema
        .entities
        .get_mut(&entity_type)
        .expect("validated entity exists")
        .fields
        .insert(field_name, updated_field);
    for (rev_entity, rev_name, rev_field) in reverse_additions {
        if let Some(ent) = schema.entities.get_mut(&rev_entity) {
            ent.fields.insert(rev_name, rev_field);
        }
    }
    for (rev_entity, rev_name) in reverse_removals {
        if let Some(ent) = schema.entities.get_mut(&rev_entity) {
            ent.fields.remove(&rev_name);
        }
    }

    Ok(Value::Bool(true))
}

/// Find all reverse `multi_entity` fields pointing back to a single-entity field.
fn collect_single_entity_reverses(
    schema: &Schema,
    source_entity: &str,
    source_field: &str,
) -> BTreeMap<String, String> {
    let mut found = BTreeMap::new();
    let needle = format!("{source_entity}.{source_field}");
    if let Some(field) = schema
        .entities
        .get(source_entity)
        .and_then(|e| e.fields.get(source_field))
        && let Some(rev_map) = field
            .javascript_schema()
            .and_then(|js| js.get("reverse_fields"))
            .and_then(Value::as_object)
    {
        for (target, rev_name) in rev_map {
            if let Some(name) = rev_name.as_str()
                && schema
                    .entities
                    .get(target)
                    .is_some_and(|e| e.fields.contains_key(name))
            {
                found.insert(target.clone(), name.to_owned());
            }
        }
    }
    for (target, entity) in &schema.entities {
        for (fname, f) in &entity.fields {
            if found.contains_key(target) {
                break;
            }
            let matches_inverse = f
                .javascript_schema()
                .and_then(|js| js.get("inverse_association"))
                .and_then(Value::as_str)
                == Some(needle.as_str());
            if matches_inverse {
                found.insert(target.clone(), fname.clone());
            }
        }
    }
    found
}

/// Handle `schema_field_delete`: retire a custom field, drop its SQLite column(s), and clean up metadata.
pub(super) fn schema_field_delete(
    schema: &mut Schema,
    database: &Database,
    params: Option<&Value>,
    claim: Option<&Claim>,
    session_uuid: Option<&str>,
) -> ReadResult<Value> {
    let mut conn = database.open_read_write()?;
    conn.busy_timeout(Duration::from_secs(5))?;
    let prefs = SitePreferences::load(&conn)?;
    let empty = json!({});
    let params = params.unwrap_or(&empty);

    let entity_type =
        require_entity_type(schema, &prefs, "schema_field_delete", params)?.to_owned();
    let field_name = params
        .get("field_name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let Some(field) = schema.entities[&entity_type]
        .fields
        .get(&field_name)
        .filter(|f| f.official_schema().is_some())
        .cloned()
    else {
        return Err(fault(format!(
            "API schema_field_delete() {entity_type}.{field_name} doesn't exist:\n{}",
            ruby_value(params)
        )));
    };

    if !is_custom_field(&field) {
        let label = field.display_name.as_deref().unwrap_or(&field_name);
        return Err(fault(format!(
            "API schema_field_delete() RuntimeError: Can't retire permanent field {entity_type}.{field_name} ({label})."
        )));
    }

    // Collect related reverse fields and dedicated connection entity (if any).
    let mut reverse_removals: Vec<(String, String)> = Vec::new();
    let mut connection_to_drop: Option<String> = None;

    match &field.data_type {
        FieldType::Entity(_) => {
            for (target, rev_name) in
                collect_single_entity_reverses(schema, &entity_type, &field_name)
            {
                reverse_removals.push((target, rev_name));
            }
        }
        FieldType::MultiEntity(meta) => {
            let expected_conn = format!("{entity_type}_{field_name}_Connection");
            let join = meta
                .inferred_connection()
                .ok()
                .flatten()
                .or_else(|| meta.javascript_connection().ok().flatten())
                .map(str::to_owned);
            if let Some(conn_name) = join
                && conn_name == expected_conn
                && schema.entities.contains_key(&conn_name)
            {
                connection_to_drop = Some(conn_name);
            }
            if let Some(inv) = field
                .inferred_schema()
                .and_then(|v| v.get("inverse_association"))
                .and_then(Value::as_str)
                .or_else(|| {
                    field
                        .javascript_schema()
                        .and_then(|v| v.get("inverse_association"))
                        .and_then(Value::as_str)
                })
                && let Some((target, rev_name)) = inv.split_once('.')
                && schema
                    .entities
                    .get(target)
                    .is_some_and(|e| e.fields.contains_key(rev_name))
            {
                reverse_removals.push((target.to_owned(), rev_name.to_owned()));
            }
        }
        _ => {}
    }

    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    ensure_auxiliary_tables(&tx)?;

    tx.execute(
        &format!(
            "INSERT OR IGNORE INTO {RETIRED_FIELDS_TABLE} (entity_type, field_name) VALUES (?1, ?2)"
        ),
        params![&entity_type, &field_name],
    )?;
    let (value_column, entity_type_column, entity_id_column) = field.storage.to_columns();
    tx.execute(
        &format!(
            "INSERT OR REPLACE INTO {RETIRED_FIELD_SNAPSHOTS_TABLE} \
             (entity_type, field_name, display_column_id, data_type, display_name, description, \
              value_column, entity_type_column, entity_id_column, \
              official_schema, javascript_schema, inferred_schema) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)"
        ),
        params![
            &entity_type,
            &field_name,
            field.display_column_id,
            field.data_type.as_str(),
            &field.display_name,
            &field.description,
            value_column,
            entity_type_column,
            entity_id_column,
            field.official_schema().map(Value::to_string),
            field.javascript_schema().map(Value::to_string),
            field.inferred_schema().map(Value::to_string),
        ],
    )?;

    tx.execute(
        "DELETE FROM _fake_sg_display_columns WHERE entity_type = ?1 AND name = ?2",
        params![&entity_type, &field_name],
    )?;
    tx.execute(
        &format!(
            "DELETE FROM {PROJECT_VISIBILITY_TABLE} WHERE entity_type = ?1 AND field_name = ?2"
        ),
        params![&entity_type, &field_name],
    )?;

    match &field.storage {
        FieldStorage::None => {}
        FieldStorage::Scalar(col) => {
            tx.execute_batch(&format!(
                "ALTER TABLE {} DROP COLUMN {}",
                schema::quote(&entity_type),
                schema::quote(col)
            ))?;
        }
        FieldStorage::EntityRef {
            type_column,
            id_column,
        } => {
            tx.execute_batch(&format!(
                "ALTER TABLE {} DROP COLUMN {}; \
                 ALTER TABLE {} DROP COLUMN {};",
                schema::quote(&entity_type),
                schema::quote(type_column),
                schema::quote(&entity_type),
                schema::quote(id_column),
            ))?;
        }
    }

    for (rev_entity, rev_name) in &reverse_removals {
        tx.execute(
            "DELETE FROM _fake_sg_display_columns WHERE entity_type = ?1 AND name = ?2",
            params![rev_entity, rev_name],
        )?;
        tx.execute(
            &format!(
                "DELETE FROM {PROJECT_VISIBILITY_TABLE} WHERE entity_type = ?1 AND field_name = ?2"
            ),
            params![rev_entity, rev_name],
        )?;
    }

    if let Some(conn_name) = &connection_to_drop {
        tx.execute_batch(&format!(
            "DROP TABLE IF EXISTS {}",
            schema::quote(conn_name)
        ))?;
        tx.execute(
            "DELETE FROM _fake_sg_display_columns WHERE entity_type = ?1",
            [conn_name],
        )?;
        tx.execute("DELETE FROM _fake_sg_entities WHERE name = ?1", [conn_name])?;
    }

    super::write::initialize_actor(schema, &tx, claim)?;
    check_field_permission(
        schema,
        &tx,
        "retire_entity",
        "schema_field_delete",
        "retire a Field",
    )?;
    super::event_log::initialize_session(&tx, session_uuid)?;
    let dc_id = display_column_id(&tx, &entity_type, &field_name)?;
    tx.execute_batch(
        "CREATE TABLE IF NOT EXISTS _fake_sg_retired_entities (
            entity_type TEXT NOT NULL, entity_id INTEGER NOT NULL,
            PRIMARY KEY (entity_type, entity_id)
        )",
    )?;
    tx.execute(
        "INSERT OR IGNORE INTO _fake_sg_retired_entities (entity_type, entity_id) VALUES ('DisplayColumn', ?1)",
        [dc_id],
    )?;
    let ret_utc = super::event_log::now_retirement_utc();
    super::event_log::log_display_column_retirement(schema, &tx, dc_id, &field_name, &ret_utc)?;

    tx.commit()?;

    // Apply removals to the in-memory schema after commit.
    if let Some(ent) = schema.entities.get_mut(&entity_type) {
        ent.fields.remove(&field_name);
    }
    for (rev_entity, rev_name) in reverse_removals {
        if let Some(ent) = schema.entities.get_mut(&rev_entity) {
            ent.fields.remove(&rev_name);
        }
    }
    if let Some(conn_name) = connection_to_drop {
        schema.entities.remove(&conn_name);
    }

    Ok(Value::Bool(true))
}

/// Revive a previously deleted custom field, restoring its SQLite column(s) and schema metadata.
pub(super) fn schema_field_revive(
    schema: &mut Schema,
    database: &Database,
    entity_type: &str,
    field_name: &str,
) -> ReadResult<Value> {
    if schema
        .entities
        .get(entity_type)
        .is_some_and(|entity| entity.fields.contains_key(field_name))
    {
        return Ok(Value::Bool(false));
    }
    let mut conn = database.open_read_write()?;
    conn.busy_timeout(std::time::Duration::from_secs(5))?;
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    ensure_auxiliary_tables(&tx)?;

    type SnapshotRow = (
        Option<i64>,
        String,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
    );
    let snapshot: Option<SnapshotRow> = tx
        .query_row(
            &format!(
                "SELECT display_column_id, data_type, display_name, description, \
                        value_column, entity_type_column, entity_id_column, \
                        official_schema, javascript_schema, inferred_schema \
                 FROM {RETIRED_FIELD_SNAPSHOTS_TABLE} \
                 WHERE entity_type = ?1 AND field_name = ?2"
            ),
            params![entity_type, field_name],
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
                    row.get(9)?,
                ))
            },
        )
        .optional()?;
    let Some((
        display_column_id,
        data_type,
        display_name,
        description,
        value_column,
        entity_type_column,
        entity_id_column,
        official_json,
        javascript_json,
        inferred_json,
    )) = snapshot
    else {
        let detail = format!("Field '{entity_type}.{field_name}' does not exist.");
        return Err(ReadError::Structured(Box::new(super::fault::Fault {
            code: 103,
            omit_rpc_code: false,
            message: detail.clone(),
            summary: Some("Not Found".into()),
            field: None,
            detail: Some(detail),
            kind: super::fault::FaultKind::NotFound,
        })));
    };
    let parse_json = |raw: Option<String>| -> ReadResult<Option<Value>> {
        match raw {
            Some(text) => Ok(Some(
                serde_json::from_str(&text).map_err(|e| ReadError::Internal(Box::new(e)))?,
            )),
            None => Ok(None),
        }
    };
    let metadata = crate::schema::Metadata {
        official: parse_json(official_json)?,
        javascript: parse_json(javascript_json)?,
        inferred: parse_json(inferred_json)?,
    };
    let field_type = FieldType::new(&data_type, metadata).map_err(ReadError::Internal)?;
    let storage = match (value_column, entity_type_column, entity_id_column) {
        (Some(col), None, None) => FieldStorage::Scalar(col),
        (None, Some(type_col), Some(id_col)) => FieldStorage::EntityRef {
            type_column: type_col,
            id_column: id_col,
        },
        _ => FieldStorage::None,
    };
    let restored = Field {
        display_column_id,
        data_type: field_type,
        display_name,
        description,
        storage: storage.clone(),
    };

    match &storage {
        FieldStorage::None => {}
        FieldStorage::Scalar(col) => {
            tx.execute_batch(&format!(
                "ALTER TABLE {} ADD COLUMN {}",
                schema::quote(entity_type),
                schema::quote(col)
            ))?;
        }
        FieldStorage::EntityRef {
            type_column,
            id_column,
        } => {
            tx.execute_batch(&format!(
                "ALTER TABLE {} ADD COLUMN {}; \
                 ALTER TABLE {} ADD COLUMN {};",
                schema::quote(entity_type),
                schema::quote(type_column),
                schema::quote(entity_type),
                schema::quote(id_column),
            ))?;
        }
    }

    upsert_display_column(&tx, entity_type, field_name, &restored)?;
    tx.execute(
        &format!("DELETE FROM {RETIRED_FIELDS_TABLE} WHERE entity_type = ?1 AND field_name = ?2"),
        params![entity_type, field_name],
    )?;
    tx.execute(
        &format!(
            "DELETE FROM {RETIRED_FIELD_SNAPSHOTS_TABLE} WHERE entity_type = ?1 AND field_name = ?2"
        ),
        params![entity_type, field_name],
    )?;
    tx.commit()?;

    if let Some(ent) = schema.entities.get_mut(entity_type) {
        ent.fields.insert(field_name.to_owned(), restored);
    }
    Ok(Value::Bool(true))
}
