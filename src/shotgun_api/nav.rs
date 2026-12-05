//! Build Shotgun navigation trees and search their project entries.
//!
//! Navigation categories come from each Project's tracking settings. Entity
//! groups follow the configured flat, list, or single-entity chain, while
//! seed fields restrict which categories can appear in the tree.

use std::{collections::BTreeMap, path::Path};

use rusqlite::{Connection, OpenFlags};
use serde_json::{Map, Value, json};

use crate::schema::{FieldType, Schema};

use super::{
    identity::Claim,
    read::{self, ReadResult, VisibilityMode},
};

/// One seed field and the entity types it allows the navigation tree to show.
#[derive(Clone)]
struct Seed {
    entity_type: String,
    field: String,
    target_types: Vec<String>,
    is_multi: bool,
}

/// Name a group field by the final word of its schema field name.
fn group_field_label(field_name: &str) -> String {
    title_case(field_name.rsplit('_').next().unwrap_or(field_name))
}

/// One project included in a navigation response.
#[derive(Clone)]
struct Project {
    id: i64,
    name: String,
    tracking_settings: Value,
}

/// Read a seed field from the request or use the standard Version entity link.
fn parse_seed(schema: &Schema, value: Option<&Value>) -> Result<Seed, &'static str> {
    let value = match value {
        None | Some(Value::Null) => "Version.entity",
        Some(Value::String(value)) => value,
        Some(Value::Object(_)) => {
            return Err("Uncaught exception! undefined method 'split' for an instance of Hash");
        }
        Some(_) => return Err("Invalid seed entity type field provided."),
    };
    let mut parts = value.split('.');
    let Some(entity_type) = parts.next() else {
        return Err("Invalid seed entity type field provided.");
    };
    let Some(field_name) = parts.next() else {
        return Err("Invalid seed entity type field provided.");
    };
    let Some(field) = schema
        .entities
        .get(entity_type)
        .and_then(|entity| entity.fields.get(field_name))
    else {
        return Err("Invalid seed entity type field provided.");
    };
    let (target_types, is_multi) = match &field.data_type {
        FieldType::Entity(metadata) => (
            metadata
                .allowed_types()
                .ok()
                .flatten()
                .unwrap_or_default()
                .into_iter()
                .map(str::to_owned)
                .collect(),
            false,
        ),
        FieldType::MultiEntity(metadata) => (
            metadata
                .allowed_types()
                .ok()
                .flatten()
                .unwrap_or_default()
                .into_iter()
                .map(str::to_owned)
                .collect(),
            true,
        ),
        FieldType::Addressing(metadata) => (
            metadata
                .allowed_types()
                .ok()
                .flatten()
                .unwrap_or_default()
                .into_iter()
                .map(str::to_owned)
                .collect(),
            true,
        ),
        _ => return Err("Invalid seed entity type field provided."),
    };
    Ok(Seed {
        entity_type: entity_type.to_owned(),
        field: field_name.to_owned(),
        target_types,
        is_multi,
    })
}

/// Parse the entity fields object used to add data to navigation references.
fn parse_entity_fields(
    value: Option<&Value>,
) -> Result<BTreeMap<String, Vec<String>>, &'static str> {
    let mut fields = BTreeMap::new();
    let Some(value) = value.filter(|value| !value.is_null()) else {
        return Ok(fields);
    };
    let Some(object) = value.as_object() else {
        return Err("Uncaught exception! undefined method 'has_key?' for an instance of Array");
    };
    for (entity_type, value) in object {
        let Some(names) = value.as_array() else {
            continue;
        };
        let mut requested = Vec::new();
        for name in names {
            let Some(name) = name.as_str() else {
                return Err("Uncaught exception! undefined method '[]' for nil");
            };
            requested.push(name.to_owned());
        }
        fields.insert(entity_type.clone(), requested);
    }
    Ok(fields)
}

/// Build a fault body with the source error code when one is known.
fn fault_body(message: impl Into<String>, code: Option<u8>) -> Value {
    let mut body = json!({"exception": true, "message": message.into()});
    if let Some(code) = code {
        body["error_code"] = json!(code);
    }
    body
}

/// Handle `nav_expand` and return the complete navigation node response.
pub(super) fn nav_expand(
    schema: &Schema,
    path: &std::path::Path,
    params: Option<&Value>,
    claim: Option<&Claim>,
) -> ReadResult<Value> {
    let empty = Value::Object(Map::new());
    let params = params.unwrap_or(&empty);
    let Some(object) = params.as_object() else {
        return Ok(fault_body(
            "Uncaught exception! no implicit conversion of String into Integer",
            None,
        ));
    };
    let seed = match parse_seed(schema, object.get("seed_entity_field")) {
        Ok(seed) => seed,
        Err(message) => {
            return Ok(fault_body(
                message,
                if message.starts_with("Uncaught") {
                    None
                } else {
                    Some(107)
                },
            ));
        }
    };
    let fields = match parse_entity_fields(object.get("entity_fields")) {
        Ok(fields) => fields,
        Err(message) => return Ok(fault_body(message, None)),
    };
    let path_value = object.get("path").and_then(Value::as_str);
    if path_value.is_none_or(|value| value.is_empty() || value.ends_with('/')) {
        return open_and_build_root(schema, path, claim, &seed, &fields);
    }
    let path_value = path_value.unwrap_or_default();
    let parts: Vec<&str> = path_value
        .split('/')
        .filter(|part| !part.is_empty())
        .collect();
    if parts.first() != Some(&"Project") {
        return Ok(fault_body(
            format!("Only 'Project' nav paths are currently supported: {path_value}"),
            Some(107),
        ));
    }
    let Some(project_id) = parts.get(1).and_then(|value| value.parse::<i64>().ok()) else {
        return Ok(fault_body(
            format!("No project code in path: {path_value}"),
            Some(107),
        ));
    };
    let mut database = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let transaction = database.transaction()?;
    super::write::initialize_actor(schema, &transaction, claim)?;
    let Some(project) = load_project(schema, &transaction, project_id, false)? else {
        return Ok(fault_body(
            format!("Unexpected result looking for project: {project_id}: 0 found."),
            Some(107),
        ));
    };
    let result = if parts.len() == 2 {
        project_node(schema, &project, &seed, true)?
    } else {
        expand_project_path(schema, &transaction, &project, &seed, &fields, &parts[2..])?
    };
    transaction.commit()?;
    Ok(result)
}

/// Open the database and build the root node with eligible Projects.
fn open_and_build_root(
    schema: &Schema,
    path: &Path,
    claim: Option<&Claim>,
    seed: &Seed,
    fields: &BTreeMap<String, Vec<String>>,
) -> ReadResult<Value> {
    let mut database = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let transaction = database.transaction()?;
    super::write::initialize_actor(schema, &transaction, claim)?;
    let projects = load_projects(schema, &transaction, false)?;
    let children: Vec<Value> = projects
        .iter()
        .map(|project| project_root_node(project, seed))
        .collect();
    let response = json!({
        "label": "root",
        "ref": {"kind": "root", "value": null},
        "path": "/",
        "target_entities": target_entities(seed, ""),
        "has_children": true,
        "children": children
    });
    let _ = fields;
    transaction.commit()?;
    Ok(response)
}

/// Load visible Projects and order their names case-insensitively.
fn load_projects(
    schema: &Schema,
    connection: &Connection,
    include_templates: bool,
) -> ReadResult<Vec<Project>> {
    let fields = ["name", "archived", "is_template", "tracking_settings"];
    let records = read::read_all(
        schema,
        connection,
        json!({
            "type": "Project",
            "return_fields": fields,
            "filters": [],
            "include_archived_projects": true,
            "_fake_sg_include_drafts": true
        }),
        VisibilityMode::Read,
    )?;
    let mut projects = records
        .into_iter()
        .filter_map(|record| {
            let id = record.get("id").and_then(Value::as_i64)?;
            let name = record.get("name").and_then(Value::as_str)?.to_owned();
            if record.get("archived").and_then(Value::as_bool) == Some(true)
                || (!include_templates
                    && record.get("is_template").and_then(Value::as_bool) == Some(true))
            {
                return None;
            }
            Some(Project {
                id,
                name,
                tracking_settings: record
                    .get("tracking_settings")
                    .cloned()
                    .unwrap_or(Value::Null),
            })
        })
        .collect::<Vec<_>>();
    projects.sort_by(|left, right| {
        left.name
            .to_lowercase()
            .cmp(&right.name.to_lowercase())
            .then_with(|| left.name.cmp(&right.name))
    });
    Ok(projects)
}

/// Find one visible project, optionally allowing templates.
fn load_project(
    schema: &Schema,
    connection: &Connection,
    id: i64,
    include_templates: bool,
) -> ReadResult<Option<Project>> {
    Ok(load_projects(schema, connection, include_templates)?
        .into_iter()
        .find(|project| project.id == id))
}

/// Build the unexpanded project node included beneath the root.
fn project_root_node(project: &Project, seed: &Seed) -> Value {
    let path = project_path(project.id);
    json!({
        "label": project.name,
        "ref": {"kind": "entity", "value": {"type": "Project", "id": project.id}},
        "parent_path": "/",
        "path": path,
        "target_entities": target_entities(seed, &path),
        "has_children": true
    })
}

/// Build an expanded Project node and its category children.
fn project_node(
    schema: &Schema,
    project: &Project,
    seed: &Seed,
    expanded: bool,
) -> ReadResult<Value> {
    let path = project_path(project.id);
    let children = if expanded {
        category_types(schema, project, seed)
            .into_iter()
            .map(|(entity_type, chain)| category_node(&entity_type, &chain, &path, seed))
            .collect::<Vec<_>>()
    } else {
        Vec::new()
    };
    let project_ref = json!({"type": "Project", "id": project.id});
    let mut node = json!({
        "label": project.name,
        "ref": {"kind": "entity", "value": project_ref},
        "parent_path": "/",
        "path": path,
        "target_entities": target_entities(seed, &path),
        "has_children": true
    });
    if expanded {
        node["children"] = json!(children);
    }
    Ok(node)
}

/// Return Project navchains in the order used by the stock site schema.
fn category_types(schema: &Schema, project: &Project, seed: &Seed) -> Vec<(String, String)> {
    if seed.is_multi && seed.entity_type == "Note" {
        return Vec::new();
    }
    let configured = project
        .tracking_settings
        .get("navchains")
        .and_then(Value::as_object);
    let mut chains = Vec::new();
    let preferred = ["Asset", "Shot", "Cut", "CutItem"];
    if let Some(configured) = configured {
        for entity_type in preferred {
            if let Some(chain) = configured.get(entity_type).and_then(Value::as_str)
                && schema.entities.contains_key(entity_type)
                && seed.target_types.iter().any(|target| target == entity_type)
            {
                chains.push((entity_type.to_owned(), chain.to_owned()));
            }
        }
        for (entity_type, chain) in configured {
            if preferred.contains(&entity_type.as_str())
                || !schema.entities.contains_key(entity_type)
                || !seed.target_types.iter().any(|target| target == entity_type)
            {
                continue;
            }
            if let Some(chain) = chain.as_str() {
                chains.push((entity_type.clone(), chain.to_owned()));
            }
        }
    } else {
        for (entity_type, chain) in [
            ("Asset", "__flat__"),
            ("Shot", "Shot.sg_sequence"),
            ("Cut", "Cut.entity"),
            ("CutItem", "CutItem.cut.entity"),
        ] {
            if schema.entities.contains_key(entity_type)
                && seed.target_types.iter().any(|target| target == entity_type)
            {
                chains.push((entity_type.to_owned(), chain.to_owned()));
            }
        }
    }
    chains
}

/// Build one category node with the stock label and target seed.
fn category_node(entity_type: &str, _chain: &str, project_path: &str, seed: &Seed) -> Value {
    let path = format!("{project_path}/{entity_type}");
    json!({
        "label": plural_label(entity_type),
        "ref": {"kind": "entity_type", "value": entity_type},
        "path": path,
        "target_entities": target_entities(seed, &path),
        "has_children": true
    })
}

/// Add expanded children to a project category or return a fault for an invalid path.
fn expand_project_path(
    schema: &Schema,
    connection: &Connection,
    project: &Project,
    seed: &Seed,
    fields: &BTreeMap<String, Vec<String>>,
    parts: &[&str],
) -> ReadResult<Value> {
    let project_path = project_path(project.id);
    let Some((entity_type, chain)) = category_types(schema, project, seed)
        .into_iter()
        .find(|(kind, _)| kind == parts.first().unwrap_or(&""))
    else {
        return Ok(fault_body(
            format!(
                "Entity type provided is not part of the tree: {}",
                parts.first().copied().unwrap_or_default()
            ),
            Some(107),
        ));
    };
    let category_path = format!("{project_path}/{entity_type}");
    let rest = &parts[1..];
    if rest.is_empty() {
        return category_expanded(
            schema,
            connection,
            project,
            seed,
            fields,
            &entity_type,
            &chain,
        );
    }
    let chain_field = chain.split('.').nth(1).unwrap_or_default();
    if chain == "__flat__" {
        if rest.first() != Some(&"id") {
            return Ok(fault_body(
                format!(
                    "Unexpected field name in path: {} (expecting id)",
                    rest.first().copied().unwrap_or_default()
                ),
                Some(107),
            ));
        }
        return leaf_or_empty(
            schema,
            connection,
            project,
            seed,
            fields,
            &entity_type,
            rest.get(1).and_then(|value| value.parse().ok()),
            &category_path,
        );
    }
    if rest.first().copied() != Some(chain_field) {
        return Ok(fault_body(
            format!(
                "Unexpected field name in path: {} (expecting {})",
                rest.first().copied().unwrap_or_default(),
                chain_field
            ),
            Some(107),
        ));
    }
    let field_type = schema
        .entities
        .get(&entity_type)
        .and_then(|entity| entity.fields.get(chain_field))
        .map(|field| field.data_type.clone());
    match (field_type, rest.get(1).copied()) {
        (Some(FieldType::List(_)), Some(value)) => list_group_expanded(
            schema,
            connection,
            project,
            seed,
            fields,
            &entity_type,
            chain_field,
            value,
        ),
        (Some(FieldType::Entity(_)), Some(target_type)) if rest.len() == 2 => {
            entity_group_expanded(
                schema,
                connection,
                project,
                seed,
                fields,
                &entity_type,
                chain_field,
                target_type,
                None,
            )
        }
        (Some(FieldType::Entity(_)), Some(target_type)) if rest.len() >= 3 => {
            if rest.get(2) == Some(&"__none__") && rest.len() == 3 {
                return entity_group_expanded(
                    schema,
                    connection,
                    project,
                    seed,
                    fields,
                    &entity_type,
                    chain_field,
                    "__none__",
                    None,
                );
            }
            if rest.len() == 3 {
                return entity_group_expanded(
                    schema,
                    connection,
                    project,
                    seed,
                    fields,
                    &entity_type,
                    chain_field,
                    target_type,
                    rest[2].parse().ok(),
                );
            }
            if rest.len() == 5 && rest[3] == "id" {
                return leaf_or_empty(
                    schema,
                    connection,
                    project,
                    seed,
                    fields,
                    &entity_type,
                    rest[4].parse().ok(),
                    &format!("{category_path}/{chain_field}/{target_type}/{}", rest[2]),
                );
            }
            Ok(fault_body(
                format!(
                    "Unexpected field name in path: {} (expecting id)",
                    rest.get(3).copied().unwrap_or_default()
                ),
                Some(107),
            ))
        }
        _ => Ok(fault_body(
            format!(
                "Unexpected field name in path: {} (expecting id)",
                rest.get(1).copied().unwrap_or_default()
            ),
            Some(107),
        )),
    }
}

/// Build an expanded category node, including its list or entity groups.
fn category_expanded(
    schema: &Schema,
    connection: &Connection,
    project: &Project,
    seed: &Seed,
    fields: &BTreeMap<String, Vec<String>>,
    entity_type: &str,
    chain: &str,
) -> ReadResult<Value> {
    let parent = project_path(project.id);
    let path = format!("{parent}/{entity_type}");
    let children = match chain {
        "__flat__" => {
            let leaves = entity_leaves(
                schema,
                connection,
                project,
                seed,
                fields,
                entity_type,
                &path,
                None,
                None,
                false,
            )?;
            if leaves.is_empty() {
                vec![empty_node(&format!("No {}", plural_label(entity_type)))]
            } else {
                leaves
            }
        }
        _ => {
            let field_name = chain.split('.').nth(1).unwrap_or_default();
            match schema
                .entities
                .get(entity_type)
                .and_then(|entity| entity.fields.get(field_name))
                .map(|field| &field.data_type)
            {
                Some(FieldType::List(metadata)) => {
                    let mut groups = metadata
                        .valid_values()
                        .ok()
                        .flatten()
                        .unwrap_or_default()
                        .into_iter()
                        .map(|value| list_group_node(entity_type, field_name, value, &path, seed))
                        .collect::<Vec<_>>();
                    groups.push(list_group_node(
                        entity_type,
                        field_name,
                        "__none__",
                        &path,
                        seed,
                    ));
                    groups
                }
                Some(FieldType::Entity(metadata)) => {
                    let target_type = metadata
                        .allowed_types()
                        .ok()
                        .flatten()
                        .and_then(|types| types.into_iter().next())
                        .unwrap_or("Sequence");
                    entity_groups(
                        schema,
                        connection,
                        project,
                        entity_type,
                        field_name,
                        target_type,
                        &path,
                        seed,
                    )?
                }
                _ => Vec::new(),
            }
        }
    };
    let mut node = json!({
        "label": plural_label(entity_type),
        "ref": {"kind": "entity_type", "value": entity_type},
        "path": path,
        "target_entities": target_entities(seed, &path),
        "has_children": true
    });
    node["parent_path"] = json!(parent);
    node["children"] = json!(children);
    Ok(node)
}

/// Build the unexpanded group nodes for a list-valued field.
fn list_group_node(
    entity_type: &str,
    field_name: &str,
    value: &str,
    parent: &str,
    seed: &Seed,
) -> Value {
    let label = if value == "__none__" {
        format!(
            "{} with no {}",
            plural_label(entity_type),
            group_field_label(field_name)
        )
    } else {
        value.to_owned()
    };
    let path = format!("{parent}/{field_name}/{value}");
    json!({
        "label": label,
        "ref": {"kind": "list", "value": value},
        "path": path,
        "target_entities": target_entities(seed, &path),
        "has_children": true
    })
}

/// Expand one group under a list-valued field.
#[allow(clippy::too_many_arguments)]
fn list_group_expanded(
    schema: &Schema,
    connection: &Connection,
    project: &Project,
    seed: &Seed,
    fields: &BTreeMap<String, Vec<String>>,
    entity_type: &str,
    field_name: &str,
    value: &str,
) -> ReadResult<Value> {
    let category_path = format!("{}/{entity_type}", project_path(project.id));
    let path = format!("{category_path}/{field_name}/{value}");
    let none = value == "__none__";
    let leaves = entity_leaves(
        schema,
        connection,
        project,
        seed,
        fields,
        entity_type,
        &path,
        Some(field_name),
        if none { None } else { Some(value) },
        none,
    )?;
    let mut node = list_group_node(entity_type, field_name, value, &category_path, seed);
    node["parent_path"] = json!(category_path);
    let empty_label = if none {
        format!("No {}", plural_label(entity_type))
    } else {
        format!("No {}s", value)
    };
    node["children"] = json!(if leaves.is_empty() {
        vec![empty_node(&empty_label)]
    } else {
        leaves
    });
    Ok(node)
}

/// Build all entity or none groups for a single-entity chain.
#[allow(clippy::too_many_arguments)]
fn entity_groups(
    schema: &Schema,
    connection: &Connection,
    project: &Project,
    entity_type: &str,
    field_name: &str,
    target_type: &str,
    category_path: &str,
    seed: &Seed,
) -> ReadResult<Vec<Value>> {
    let mut sequences = project_records(
        schema,
        connection,
        project.id,
        target_type,
        &label_fields(schema, target_type),
    )?;
    sequences.sort_by(|left, right| {
        record_sort_name(left)
            .to_lowercase()
            .cmp(&record_sort_name(right).to_lowercase())
            .then_with(|| record_sort_name(left).cmp(record_sort_name(right)))
    });
    let none_path = format!("{category_path}/{field_name}/{target_type}/__none__");
    let mut groups = Vec::new();
    for sequence in sequences {
        let id = sequence
            .get("id")
            .and_then(Value::as_i64)
            .unwrap_or_default();
        let name = entity_record_label(schema, connection, target_type, &sequence)?;
        let group_path = format!("{category_path}/{field_name}/{target_type}/{id}");
        groups.push(json!({
            "label": name,
            "ref": {"kind": "entity", "value": {"type": target_type, "id": id}},
            "path": group_path,
            "target_entities": target_entities(seed, &group_path),
            "has_children": true
        }));
        groups.push(json!({
            "label": format!("{} with no {}", plural_label(entity_type), group_field_label(field_name)),
            "ref": {"kind": "entity_type", "value": entity_type},
            "path": none_path,
            "target_entities": target_entities(seed, &none_path),
            "has_children": true
        }));
    }
    if groups.is_empty() {
        groups.push(json!({
            "label": format!("No {}", plural_label(entity_type)),
            "ref": {"kind": "empty", "value": null},
            "has_children": false
        }));
    }
    Ok(groups)
}

/// Expand one sequence or orphan group into its child entities.
#[allow(clippy::too_many_arguments)]
fn entity_group_expanded(
    schema: &Schema,
    connection: &Connection,
    project: &Project,
    seed: &Seed,
    fields: &BTreeMap<String, Vec<String>>,
    entity_type: &str,
    field_name: &str,
    target_type: &str,
    target_id: Option<i64>,
) -> ReadResult<Value> {
    let category_path = format!("{}/{entity_type}", project_path(project.id));
    let group_path = if target_type == "__none__" {
        format!("{category_path}/{field_name}/Sequence/__none__")
    } else {
        format!(
            "{category_path}/{field_name}/{target_type}/{}",
            target_id.unwrap_or_default()
        )
    };
    let leaves = entity_leaves(
        schema,
        connection,
        project,
        seed,
        fields,
        entity_type,
        &group_path,
        Some(field_name),
        target_id.map(|id| id.to_string()).as_deref(),
        target_type == "__none__",
    )?;
    let (label, reference) = if target_type == "__none__" {
        (
            format!(
                "{} with no {}",
                plural_label(entity_type),
                group_field_label(field_name)
            ),
            json!({"kind": "entity_type", "value": entity_type}),
        )
    } else {
        (
            String::new(),
            json!({"kind": "entity", "value": {"type": target_type, "id": target_id}}),
        )
    };
    let actual_label = if label.is_empty() {
        let row = project_records(
            schema,
            connection,
            project.id,
            target_type,
            &label_fields(schema, target_type),
        )?
        .into_iter()
        .find(|row| row.get("id").and_then(Value::as_i64) == target_id);
        row.map(|row| entity_record_label(schema, connection, target_type, &row))
            .transpose()?
            .unwrap_or_default()
    } else {
        label
    };
    let child_nodes = if leaves.is_empty() {
        vec![empty_node(&format!("No {}", plural_label(entity_type)))]
    } else {
        leaves
    };
    let mut node = json!({
        "label": actual_label,
        "ref": reference,
        "path": group_path,
        "target_entities": target_entities(seed, &group_path),
        "has_children": true
    });
    node["parent_path"] = json!(category_path);
    node["children"] = json!(child_nodes);
    if target_type != "__none__" {
        let _ = &mut node;
    }
    Ok(node)
}

/// Build entity leaf nodes for a flat or grouped category.
#[allow(clippy::too_many_arguments)]
fn entity_leaves(
    schema: &Schema,
    connection: &Connection,
    project: &Project,
    seed: &Seed,
    fields: &BTreeMap<String, Vec<String>>,
    entity_type: &str,
    parent_path: &str,
    filter_field: Option<&str>,
    filter_value: Option<&str>,
    filter_none: bool,
) -> ReadResult<Vec<Value>> {
    let mut names = label_fields(schema, entity_type);
    if let Some(field_name) = filter_field {
        names.push(field_name);
    }
    if let Some(requested) = fields.get(entity_type) {
        names.extend(requested.iter().map(String::as_str));
    }
    names.sort_unstable();
    names.dedup();
    let mut records = project_records(schema, connection, project.id, entity_type, &names)?;
    if let Some(field_name) = filter_field {
        records.retain(|record| {
            if filter_none {
                record.get(field_name).is_none_or(Value::is_null)
            } else if schema
                .entities
                .get(entity_type)
                .and_then(|entity| entity.fields.get(field_name))
                .is_some_and(|field| matches!(field.data_type, FieldType::Entity(_)))
            {
                record
                    .get(field_name)
                    .and_then(|value| value.get("id"))
                    .and_then(Value::as_i64)
                    == filter_value.and_then(|value| value.parse::<i64>().ok())
            } else {
                record.get(field_name).and_then(Value::as_str) == filter_value
            }
        });
    }
    let mut leaves = Vec::new();
    for record in records {
        let id = record.get("id").and_then(Value::as_i64).unwrap_or_default();
        let label = entity_record_label(schema, connection, entity_type, &record)?;
        let path = format!("{parent_path}/id/{id}");
        let mut value = json!({"type": entity_type, "id": id});
        for field in fields.get(entity_type).into_iter().flatten() {
            if let Some(field_value) = record.get(field) {
                value[field] = field_value.clone();
            }
        }
        leaves.push(json!({
            "label": label,
            "ref": {"kind": "entity", "value": value},
            "path": path,
            "target_entities": target_entities(seed, &path),
            "has_children": false
        }));
    }
    leaves.sort_by(|left, right| {
        left["label"]
            .as_str()
            .unwrap_or_default()
            .to_lowercase()
            .cmp(&right["label"].as_str().unwrap_or_default().to_lowercase())
    });
    Ok(leaves)
}

/// Read active records of one type that belong to a Project.
fn project_records(
    schema: &Schema,
    connection: &Connection,
    project_id: i64,
    entity_type: &str,
    fields: &[&str],
) -> ReadResult<Vec<Map<String, Value>>> {
    if !schema.entities.contains_key(entity_type) {
        return Ok(Vec::new());
    }
    let mut return_fields = vec!["id"];
    return_fields.extend(fields.iter().copied().filter(|field| *field != "id"));
    let filters = if entity_type == "Project" {
        json!([{"path": "id", "relation": "is", "values": [project_id]}])
    } else {
        json!([{"path": "project", "relation": "is", "values": [{"type": "Project", "id": project_id}]}])
    };
    read::read_all(
        schema,
        connection,
        json!({
            "type": entity_type,
            "return_fields": return_fields,
            "filters": filters,
            "return_only": "active",
            "include_archived_projects": true,
            "_fake_sg_include_drafts": true
        }),
        VisibilityMode::Read,
    )
}

/// Return fields commonly used to label an entity in the navigation tree.
fn label_fields(schema: &Schema, entity_type: &str) -> Vec<&'static str> {
    ["code", "name", "content", "cached_display_name"]
        .into_iter()
        .filter(|field| {
            schema
                .entities
                .get(entity_type)
                .is_some_and(|entity| entity.fields.contains_key(*field))
        })
        .collect()
}

/// Return an entity record's first available name-like value for sorting.
fn record_sort_name(record: &Map<String, Value>) -> &str {
    ["code", "name", "content", "cached_display_name"]
        .into_iter()
        .find_map(|field| record.get(field).and_then(Value::as_str))
        .unwrap_or_default()
}

/// Choose an entity's visible navigation label.
fn entity_record_label(
    schema: &Schema,
    connection: &Connection,
    entity_type: &str,
    record: &Map<String, Value>,
) -> ReadResult<String> {
    for field in ["code", "name", "content", "cached_display_name"] {
        if let Some(value) = record.get(field).and_then(Value::as_str)
            && !value.is_empty()
        {
            return Ok(value.to_owned());
        }
    }
    let id = record.get("id").and_then(Value::as_i64).unwrap_or_default();
    super::event_log::entity_display_name(schema, connection, entity_type, id)
}

/// Build a leaf or an empty node for a requested ID path.
#[allow(clippy::too_many_arguments)]
fn leaf_or_empty(
    schema: &Schema,
    connection: &Connection,
    project: &Project,
    seed: &Seed,
    fields: &BTreeMap<String, Vec<String>>,
    entity_type: &str,
    id: Option<i64>,
    parent_path: &str,
) -> ReadResult<Value> {
    let id = id.unwrap_or_default();
    let records = project_records(schema, connection, project.id, entity_type, &[])?;
    if let Some(record) = records
        .into_iter()
        .find(|record| record.get("id").and_then(Value::as_i64) == Some(id))
    {
        let leaf_path = format!("{parent_path}/id/{id}");
        let label = entity_record_label(schema, connection, entity_type, &record)?;
        let mut value = json!({"type": entity_type, "id": id});
        if let Some(requested) = fields.get(entity_type) {
            let Some(details) = project_records(
                schema,
                connection,
                project.id,
                entity_type,
                requested
                    .iter()
                    .map(String::as_str)
                    .collect::<Vec<_>>()
                    .as_slice(),
            )?
            .into_iter()
            .find(|row| row.get("id").and_then(Value::as_i64) == Some(id)) else {
                return Ok(empty_node_with_parent(
                    &format!("No {}", plural_label(entity_type)),
                    parent_path,
                ));
            };
            for name in requested {
                value[name] = details.get(name).cloned().unwrap_or(Value::Null);
            }
        }
        let mut node = json!({
            "label": label,
            "ref": {"kind": "entity", "value": value},
            "path": leaf_path,
            "target_entities": target_entities(seed, &leaf_path),
            "has_children": false
        });
        node["parent_path"] = json!(parent_path);
        return Ok(node);
    }
    Ok(empty_node_with_parent(
        &format!("No {}", plural_label(entity_type)),
        parent_path,
    ))
}

/// Return a JSON node for an empty child group.
fn empty_node(label: &str) -> Value {
    json!({"label": label, "ref": {"kind": "empty", "value": null}, "has_children": false})
}

/// Return an empty node whose parent was the expanded path.
fn empty_node_with_parent(label: &str, parent_path: &str) -> Value {
    let mut node = empty_node(label);
    node["parent_path"] = json!(parent_path);
    node
}

/// Build the seed preset attached to every navigation node.
fn target_entities(seed: &Seed, path: &str) -> Value {
    json!({
        "type": seed.entity_type,
        "additional_filter_presets": [{
            "preset_name": "NAV_ENTRIES",
            "path": path,
            "seed": {"type": seed.entity_type, "field": seed.field}
        }]
    })
}

/// Return the canonical navigation path for a Project.
fn project_path(id: i64) -> String {
    format!("/Project/{id}")
}

/// Pluralize the common Shotgun entity display labels.
fn plural_label(entity_type: &str) -> String {
    match entity_type {
        "Asset" => "Assets".to_owned(),
        "Shot" => "Shots".to_owned(),
        "Sequence" => "Sequences".to_owned(),
        "Task" => "Tasks".to_owned(),
        "Version" => "Versions".to_owned(),
        "Project" => "Projects".to_owned(),
        _ => format!("{entity_type}s"),
    }
}

/// Turn a schema field name into the title-case word used by a missing-value group.
fn title_case(value: &str) -> String {
    let mut chars = value.chars();
    chars
        .next()
        .map(|first| first.to_uppercase().collect::<String>() + chars.as_str())
        .unwrap_or_default()
}

/// Handle `nav_search` for either a string query or an entity reference.
pub(super) fn nav_search(
    schema: &Schema,
    path: &Path,
    params: Option<&Value>,
    claim: Option<&Claim>,
) -> ReadResult<Value> {
    let empty = Value::Object(Map::new());
    let params = params.unwrap_or(&empty);
    let Some(object) = params.as_object() else {
        return Ok(
            json!({"status":"failed","description":"Exactly 1 search_criteria must be provided."}),
        );
    };
    let criteria = object.get("search_criteria").and_then(Value::as_object);
    let Some(criteria) = criteria else {
        return Ok(
            json!({"status":"failed","description":"Exactly 1 search_criteria must be provided."}),
        );
    };
    if criteria.len() != 1 {
        return Ok(
            json!({"status":"failed","description":"Exactly 1 search_criteria must be provided."}),
        );
    }
    let Some((criterion, value)) = criteria.iter().next() else {
        return Ok(
            json!({"status":"failed","description":"Exactly 1 search_criteria must be provided."}),
        );
    };
    if !matches!(criterion.as_str(), "search_string" | "entity") {
        return Ok(json!({
            "status":"failed",
            "description":format!("Unsupported search criteria provided: {criterion}.")
        }));
    }
    let root = object
        .get("root_path")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if root != "/" && !valid_project_root(root) {
        return Ok(json!({
            "status":"failed",
            "description":"Unsupported or invalid root_path provided. Only paths with the format '/Project/<project_id>' are currently supported."
        }));
    }
    let seed = match parse_seed(schema, object.get("seed_entity_field")) {
        Ok(seed) => seed,
        Err(message) => return Ok(fault_body(message, Some(107))),
    };
    let mut database = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let transaction = database.transaction()?;
    super::write::initialize_actor(schema, &transaction, claim)?;
    let mut projects = load_projects(schema, &transaction, root == "/")?;
    if root != "/" {
        let id = root
            .split('/')
            .nth(2)
            .and_then(|value| value.parse::<i64>().ok());
        projects.retain(|project| Some(project.id) == id);
    }
    let mut hits = Vec::new();
    for project in &projects {
        search_project(
            schema,
            &transaction,
            project,
            &seed,
            root == "/",
            criterion,
            value,
            &mut hits,
        )?;
    }
    if criterion == "entity" {
        let entity = match value {
            Value::Object(entity) => entity,
            _ => {
                transaction.commit()?;
                return Ok(Value::Array(Vec::new()));
            }
        };
        if entity.get("type").and_then(Value::as_str) == Some("Project") {
            transaction.commit()?;
            return Ok(json!({"status":"failed","description":"undefined method '[]' for nil"}));
        }
        let id = entity.get("id").and_then(Value::as_i64);
        let entity_type = entity.get("type").and_then(Value::as_str);
        hits.retain(|hit| hit.entity_id == id && hit.entity_type.as_deref() == entity_type);
    }
    hits.sort_by(|left, right| left.label.cmp(&right.label));
    let results: Vec<Value> = hits.into_iter().map(|hit| hit.into_json()).collect();
    transaction.commit()?;
    Ok(Value::Array(results))
}

/// A matchable category, Project, or entity in a navigation search.
struct SearchHit {
    label: String,
    incremental_path: Vec<String>,
    path_label: String,
    entity_type: Option<String>,
    entity_id: Option<i64>,
    project_id: i64,
}

/// Format a navigation search result with the public response keys.
impl SearchHit {
    /// Convert a search hit into its JSON response object.
    fn into_json(self) -> Value {
        json!({
            "label": self.label,
            "incremental_path": self.incremental_path,
            "path_label": self.path_label,
            "ref": {"id": self.entity_id, "type": self.entity_type},
            "project_id": self.project_id
        })
    }
}

/// Search one Project's categories and visible entity leaves.
#[allow(clippy::too_many_arguments)]
fn search_project(
    schema: &Schema,
    connection: &Connection,
    project: &Project,
    seed: &Seed,
    include_project_name: bool,
    criterion: &str,
    value: &Value,
    hits: &mut Vec<SearchHit>,
) -> ReadResult<()> {
    let project_path = project_path(project.id);
    let query = if criterion == "search_string" {
        value.as_str().unwrap_or_default().to_lowercase()
    } else {
        String::new()
    };
    if criterion == "search_string"
        && !query.is_empty()
        && project.name.to_lowercase().contains(&query)
    {
        hits.push(SearchHit {
            label: project.name.clone(),
            incremental_path: vec![project_path.clone()],
            path_label: String::new(),
            entity_type: Some("Project".to_owned()),
            entity_id: Some(project.id),
            project_id: project.id,
        });
    }
    for (entity_type, chain) in category_types(schema, project, seed) {
        let category_path = format!("{project_path}/{entity_type}");
        let category_label = plural_label(&entity_type);
        let root_prefix = if include_project_name {
            format!("{} > ", project.name)
        } else {
            String::new()
        };
        if criterion == "search_string"
            && (query.is_empty() || category_label.to_lowercase().contains(&query))
        {
            hits.push(SearchHit {
                label: category_label.clone(),
                incremental_path: vec![project_path.clone(), category_path.clone()],
                path_label: String::new(),
                entity_type: None,
                entity_id: None,
                project_id: project.id,
            });
        }
        let parent_label = format!("{root_prefix}{category_label}");
        let mut requested_fields = label_fields(schema, &entity_type);
        if let Some(field_name) = chain.split('.').nth(1) {
            requested_fields.push(field_name);
        }
        let records = project_records(
            schema,
            connection,
            project.id,
            &entity_type,
            &requested_fields,
        )?;
        if chain == "__flat__" {
            append_search_records(
                schema,
                connection,
                project,
                &entity_type,
                &records,
                &category_path,
                &parent_label,
                criterion,
                &query,
                value,
                hits,
            )?;
        } else if let Some(field_name) = chain.split('.').nth(1) {
            match schema
                .entities
                .get(&entity_type)
                .and_then(|entity| entity.fields.get(field_name))
                .map(|field| &field.data_type)
            {
                Some(FieldType::Entity(metadata)) => {
                    let target_type = metadata
                        .allowed_types()
                        .ok()
                        .flatten()
                        .and_then(|types| types.into_iter().next())
                        .unwrap_or("Sequence");
                    append_entity_search(
                        schema,
                        connection,
                        project,
                        &entity_type,
                        field_name,
                        target_type,
                        &records,
                        &category_path,
                        &parent_label,
                        criterion,
                        &query,
                        value,
                        hits,
                    )?;
                }
                Some(FieldType::List(_)) => {
                    append_list_search(
                        schema,
                        connection,
                        project,
                        &entity_type,
                        field_name,
                        &records,
                        &category_path,
                        &parent_label,
                        criterion,
                        &query,
                        value,
                        hits,
                    )?;
                }
                _ => {}
            }
        }
    }
    Ok(())
}

/// Append search hits for flat entities.
#[allow(clippy::too_many_arguments)]
fn append_search_records(
    schema: &Schema,
    connection: &Connection,
    project: &Project,
    entity_type: &str,
    records: &[Map<String, Value>],
    category_path: &str,
    parent_label: &str,
    criterion: &str,
    query: &str,
    requested: &Value,
    hits: &mut Vec<SearchHit>,
) -> ReadResult<()> {
    for record in records {
        let id = record.get("id").and_then(Value::as_i64).unwrap_or_default();
        let label = entity_record_label(schema, connection, entity_type, record)?;
        add_search_hit(
            project,
            entity_type,
            id,
            label,
            vec![
                project_path(project.id).as_str().to_owned(),
                category_path.to_owned(),
                format!("{category_path}/id/{id}"),
            ],
            parent_label.to_owned(),
            criterion,
            query,
            requested,
            hits,
        );
    }
    Ok(())
}

/// Append search hits for entities grouped under a linked entity.
#[allow(clippy::too_many_arguments)]
fn append_entity_search(
    schema: &Schema,
    connection: &Connection,
    project: &Project,
    entity_type: &str,
    field_name: &str,
    target_type: &str,
    records: &[Map<String, Value>],
    category_path: &str,
    parent_label: &str,
    criterion: &str,
    query: &str,
    requested: &Value,
    hits: &mut Vec<SearchHit>,
) -> ReadResult<()> {
    let sequences = project_records(
        schema,
        connection,
        project.id,
        target_type,
        &label_fields(schema, target_type),
    )?;
    let base = project_path(project.id);
    for target in sequences {
        let target_id = target.get("id").and_then(Value::as_i64).unwrap_or_default();
        let target_label = entity_record_label(schema, connection, target_type, &target)?;
        let group_path = format!("{category_path}/{field_name}/{target_type}/{target_id}");
        let mut matching = records
            .iter()
            .filter(|record| {
                record
                    .get(field_name)
                    .and_then(|link| link.get("id"))
                    .and_then(Value::as_i64)
                    == Some(target_id)
            })
            .cloned()
            .collect::<Vec<_>>();
        matching.sort_by_key(|record| record.get("id").and_then(Value::as_i64).unwrap_or_default());
        for record in matching {
            let id = record.get("id").and_then(Value::as_i64).unwrap_or_default();
            let label = entity_record_label(schema, connection, entity_type, &record)?;
            add_search_hit(
                project,
                entity_type,
                id,
                label,
                vec![
                    base.clone(),
                    category_path.to_owned(),
                    group_path.clone(),
                    format!("{group_path}/id/{id}"),
                ],
                format!("{parent_label} > {target_label}"),
                criterion,
                query,
                requested,
                hits,
            );
        }
        add_search_hit(
            project,
            target_type,
            target_id,
            target_label,
            vec![base.clone(), category_path.to_owned(), group_path],
            parent_label.to_owned(),
            criterion,
            query,
            requested,
            hits,
        );
    }
    let group_path = format!("{category_path}/{field_name}/__none__");
    let mut orphan_records = records
        .iter()
        .filter(|record| record.get(field_name).is_none_or(Value::is_null))
        .cloned()
        .collect::<Vec<_>>();
    orphan_records
        .sort_by_key(|record| record.get("id").and_then(Value::as_i64).unwrap_or_default());
    for record in orphan_records {
        let id = record.get("id").and_then(Value::as_i64).unwrap_or_default();
        let label = entity_record_label(schema, connection, entity_type, &record)?;
        add_search_hit(
            project,
            entity_type,
            id,
            label,
            vec![
                base.clone(),
                category_path.to_owned(),
                group_path.clone(),
                format!("{group_path}/id/{id}"),
            ],
            format!("{parent_label} > No Sequence"),
            criterion,
            query,
            requested,
            hits,
        );
    }
    Ok(())
}

/// Append search hits for list-valued entity groups.
#[allow(clippy::too_many_arguments)]
fn append_list_search(
    schema: &Schema,
    connection: &Connection,
    project: &Project,
    entity_type: &str,
    field_name: &str,
    records: &[Map<String, Value>],
    category_path: &str,
    parent_label: &str,
    criterion: &str,
    query: &str,
    requested: &Value,
    hits: &mut Vec<SearchHit>,
) -> ReadResult<()> {
    let _ = schema;
    let base = project_path(project.id);
    for record in records {
        let id = record.get("id").and_then(Value::as_i64).unwrap_or_default();
        let group = record
            .get(field_name)
            .and_then(Value::as_str)
            .map(str::to_owned)
            .unwrap_or_else(|| "__none__".to_owned());
        let group_path = format!("{category_path}/{field_name}/{group}");
        let label = entity_record_label(schema, connection, entity_type, record)?;
        let group_label = if group == "__none__" {
            "No Type"
        } else {
            &group
        };
        add_search_hit(
            project,
            entity_type,
            id,
            label,
            vec![
                base.clone(),
                category_path.to_owned(),
                group_path.clone(),
                format!("{group_path}/id/{id}"),
            ],
            format!("{parent_label} > {group_label}"),
            criterion,
            query,
            requested,
            hits,
        );
    }
    Ok(())
}

/// Add one match when its label or entity reference matches the current criteria.
#[allow(clippy::too_many_arguments)]
fn add_search_hit(
    project: &Project,
    entity_type: &str,
    id: i64,
    label: String,
    path: Vec<String>,
    path_label: String,
    criterion: &str,
    query: &str,
    requested: &Value,
    hits: &mut Vec<SearchHit>,
) {
    let matches = if criterion == "entity" {
        requested.get("type").and_then(Value::as_str) == Some(entity_type)
            && requested.get("id").and_then(Value::as_i64) == Some(id)
    } else {
        !query.is_empty() && label.to_lowercase().contains(query)
    };
    if matches {
        hits.push(SearchHit {
            label,
            incremental_path: path,
            path_label,
            entity_type: Some(entity_type.to_owned()),
            entity_id: Some(id),
            project_id: project.id,
        });
    }
}

/// Check whether a navigation search root has the required Project path shape.
fn valid_project_root(path: &str) -> bool {
    let parts: Vec<&str> = path.split('/').filter(|part| !part.is_empty()).collect();
    parts.len() == 2 && parts[0] == "Project" && parts[1].parse::<i64>().is_ok()
}
