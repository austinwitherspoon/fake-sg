//! Preserve permission-page data so cloned sites can reproduce their role rules.

use rusqlite::{Connection, OptionalExtension, Transaction};
use serde_json::{Value, json};
use std::{collections::BTreeMap, io};

use crate::schema;

/// Validate the role collections needed to retain a permission-page response.
pub(crate) fn validate(data: &Value) -> schema::Result<()> {
    if !data
        .get("permission_rule_sets")
        .is_some_and(Value::is_object)
        || !data.get("reset_to_default").is_some_and(Value::is_array)
    {
        return Err(io::Error::other("invalid permission data response").into());
    }
    Ok(())
}

/// Store both role types and their original response data in the clone transaction.
pub(crate) fn store(transaction: &Transaction<'_>, data: &[(&str, Value)]) -> schema::Result<()> {
    transaction.execute_batch(
        "CREATE TABLE _fake_sg_permission_data (
            entity_type TEXT PRIMARY KEY, payload TEXT NOT NULL
        )",
    )?;
    for (entity_type, payload) in data {
        validate(payload)?;
        transaction.execute(
            "INSERT INTO _fake_sg_permission_data (entity_type, payload) VALUES (?1, ?2)",
            (entity_type, serde_json::to_string(payload)?),
        )?;
    }
    Ok(())
}

/// Load a stored permission-page response, reporting corrupt data instead of hiding it.
pub(crate) fn load(connection: &Connection, entity_type: &str) -> schema::Result<Option<Value>> {
    let exists: bool = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='_fake_sg_permission_data')",
        [],
        |row| row.get(0),
    )?;
    if !exists {
        return Ok(None);
    }
    let payload: Option<String> = connection
        .query_row(
            "SELECT payload FROM _fake_sg_permission_data WHERE entity_type = ?1",
            [entity_type],
            |row| row.get(0),
        )
        .optional()?;
    payload
        .map(|payload| {
            let data = serde_json::from_str(&payload)?;
            validate(&data)?;
            Ok(data)
        })
        .transpose()
}

/// Store the field-permission snapshots independently of the original role catalogs.
pub(crate) fn store_fields(
    transaction: &Transaction<'_>,
    data: &[(&str, Value)],
) -> schema::Result<()> {
    transaction.execute_batch(
        "CREATE TABLE _fake_sg_permission_fields (entity_type TEXT PRIMARY KEY, payload TEXT NOT NULL)",
    )?;
    for (entity_type, payload) in data {
        if !payload.is_object() {
            return Err(io::Error::other("invalid field permission data").into());
        }
        transaction.execute(
            "INSERT INTO _fake_sg_permission_fields (entity_type, payload) VALUES (?1, ?2)",
            (entity_type, serde_json::to_string(payload)?),
        )?;
    }
    Ok(())
}

/// Load a field-permission snapshot, reporting missing or corrupt data explicitly.
pub(crate) fn load_fields(
    connection: &Connection,
    entity_type: &str,
) -> schema::Result<Option<Value>> {
    let exists: bool = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='_fake_sg_permission_fields')",
        [],
        |row| row.get(0),
    )?;
    if !exists {
        return Ok(None);
    }
    let payload: Option<String> = connection
        .query_row(
            "SELECT payload FROM _fake_sg_permission_fields WHERE entity_type = ?1",
            [entity_type],
            |row| row.get(0),
        )
        .optional()?;
    payload
        .map(|payload| {
            let value: Value = serde_json::from_str(&payload)?;
            if !value.is_object() {
                return Err(io::Error::other("invalid field permission data").into());
            }
            Ok(value)
        })
        .transpose()
}

/// Build the global-permissions response from the cloned role and advanced-rule catalogs.
pub(crate) fn simple_global(data: &Value) -> schema::Result<Value> {
    let invalid = || io::Error::other("invalid global permission data");
    let roles = data
        .get("permission_rule_sets")
        .and_then(Value::as_object)
        .ok_or_else(invalid)?;
    let advanced = data
        .get("advanced_permissions")
        .and_then(Value::as_object)
        .ok_or_else(invalid)?;
    let mut result = Vec::with_capacity(roles.len());
    for (code, role) in roles {
        let id = role
            .get("set_id")
            .and_then(Value::as_i64)
            .ok_or_else(invalid)?;
        let name = role
            .get("display_name")
            .and_then(Value::as_str)
            .ok_or_else(invalid)?;
        let permissions = advanced
            .get(code)
            .and_then(|item| item.get("permissions"))
            .and_then(Value::as_array)
            .ok_or_else(invalid)?;
        let groups = role
            .get("rule_groups")
            .and_then(Value::as_array)
            .ok_or_else(invalid)?;
        let mut apps = Vec::new();
        if let Some(group) = groups
            .iter()
            .find(|group| group.get("rule_type").and_then(Value::as_str) == Some("see_app"))
        {
            let rules = group
                .get("rules")
                .and_then(Value::as_array)
                .ok_or_else(invalid)?;
            for rule in rules {
                let app = rule
                    .get("parameter_1")
                    .and_then(Value::as_str)
                    .ok_or_else(invalid)?;
                let allow = rule
                    .get("allow")
                    .and_then(Value::as_bool)
                    .ok_or_else(invalid)?;
                apps.push(json!({"app_code": app, "allow": allow}));
            }
        }
        result.push(json!({
            "set_id": id, "code": code, "display_name": name,
            "permissions": permissions, "see_app_permissions": apps,
        }));
    }
    result.sort_by(|left, right| left["code"].as_str().cmp(&right["code"].as_str()));
    Ok(Value::Array(result))
}

/// Return the preserved per-role summary for one entity type in role-code order.
pub(crate) fn for_entity_type(data: &Value, entity: &str) -> schema::Result<Value> {
    let invalid = || io::Error::other("invalid entity permission summaries");
    let summaries = data
        .get("entity_permissions")
        .and_then(Value::as_object)
        .ok_or_else(invalid)?;
    let mut result = Vec::new();
    for entries in summaries.values() {
        let entries = entries.as_array().ok_or_else(invalid)?;
        if let Some(entry) = entries
            .iter()
            .find(|entry| entry.get("entity_type").and_then(Value::as_str) == Some(entity))
        {
            let permissions = entry
                .get("permissions")
                .filter(|value| value.is_object())
                .ok_or_else(invalid)?;
            result.push(permissions.clone());
        }
    }
    result.sort_by(|left, right| {
        left.get("code")
            .and_then(Value::as_str)
            .cmp(&right.get("code").and_then(Value::as_str))
    });
    Ok(Value::Array(result))
}

/// Return requested rule rows in request order, retaining duplicates and unknown properties.
pub(crate) fn requested_rules(catalogs: &[Value], ids: &[i64]) -> schema::Result<Value> {
    let invalid = || io::Error::other("invalid permission rule data");
    let mut found = BTreeMap::new();
    for data in catalogs {
        let roles = data
            .get("permission_rule_sets")
            .and_then(Value::as_object)
            .ok_or_else(invalid)?;
        let defaults = data
            .get("reset_to_default")
            .and_then(Value::as_array)
            .ok_or_else(invalid)?;
        for role in roles.values().chain(defaults.iter()) {
            let groups = role
                .get("rule_groups")
                .and_then(Value::as_array)
                .ok_or_else(invalid)?;
            for group in groups {
                let kind = group
                    .get("rule_type")
                    .and_then(Value::as_str)
                    .ok_or_else(invalid)?;
                let rules = group
                    .get("rules")
                    .and_then(Value::as_array)
                    .ok_or_else(invalid)?;
                for rule in rules {
                    let id = rule.get("id").and_then(Value::as_i64).ok_or_else(invalid)?;
                    if !ids.contains(&id) {
                        continue;
                    }
                    let mut row = rule.as_object().cloned().ok_or_else(invalid)?;
                    row.insert("rule_type".to_owned(), json!(kind));
                    if let Some(previous) = found.insert(id, Value::Object(row.clone()))
                        && previous != Value::Object(row)
                    {
                        return Err(
                            io::Error::other("conflicting cloned permission rule IDs").into()
                        );
                    }
                }
            }
        }
    }
    Ok(Value::Array(
        ids.iter().filter_map(|id| found.get(id).cloned()).collect(),
    ))
}

/// Upsert entity-level see, create, and retire rules in the cloned catalogs.
pub(crate) fn set_entity_permissions(
    catalogs: &mut [Value],
    changes: &Value,
) -> Result<Value, String> {
    let invalid = || "invalid permission_changes".to_owned();
    let changes = changes.as_array().ok_or_else(invalid)?;
    let mut next_id = max_rule_id(catalogs)
        .map_err(|_| invalid())?
        .saturating_add(1);
    let mut changed_role_ids = Vec::new();
    for change in changes {
        let change = change.as_object().ok_or_else(invalid)?;
        let code = change
            .get("permission_rule_set_code")
            .and_then(Value::as_str)
            .ok_or_else(invalid)?;
        let requested_type = change
            .get("rule_type")
            .and_then(Value::as_str)
            .ok_or_else(invalid)?;
        let stored_type = match requested_type {
            "see" => "see_entity",
            "create" => "create_entity",
            "retire" => "retire_entity",
            other => return Err(format!("Invalid rule type {other}")),
        };
        let entity = change
            .get("entity_type")
            .and_then(Value::as_str)
            .ok_or_else(|| format!("Invalid rule type {requested_type}"))?;
        if entity == "*" {
            return Err(format!("Invalid rule type {requested_type}"));
        }
        let allow = change
            .get("allow")
            .and_then(Value::as_bool)
            .ok_or_else(|| "Invalid rule arguments: {}".to_owned())?;

        let mut matched = false;
        for catalog in catalogs.iter_mut() {
            let roles = catalog
                .get_mut("permission_rule_sets")
                .and_then(Value::as_object_mut)
                .ok_or_else(invalid)?;
            let Some(role) = roles.get_mut(code) else {
                continue;
            };
            matched = true;
            let groups = role
                .get_mut("rule_groups")
                .and_then(Value::as_array_mut)
                .ok_or_else(invalid)?;
            let group_index = groups.iter().position(|group| {
                group.get("rule_type").and_then(Value::as_str) == Some(stored_type)
            });
            let group = if let Some(index) = group_index {
                groups.get_mut(index).ok_or_else(invalid)?
            } else {
                groups.push(json!({"rule_type": stored_type, "rules": []}));
                groups.last_mut().ok_or_else(invalid)?
            };
            let rules = group
                .get_mut("rules")
                .and_then(Value::as_array_mut)
                .ok_or_else(invalid)?;
            let existing = rules.iter_mut().find(|rule| {
                rule.get("parameter_1").and_then(Value::as_str) == Some(entity)
                    && rule.get("parameter_2").is_none_or(Value::is_null)
                    && rule.get("parameter_3").is_none_or(Value::is_null)
            });
            if let Some(rule) = existing {
                let rule = rule.as_object_mut().ok_or_else(invalid)?;
                rule.insert("allow".to_owned(), json!(allow));
            } else {
                rules.push(json!({
                    "id": next_id,
                    "allow": allow,
                    "parameter_1": entity,
                    "parameter_2": null,
                    "parameter_3": null
                }));
                next_id = next_id.saturating_add(1);
            }
            let set_id = role.get("set_id").ok_or_else(invalid)?;
            if !changed_role_ids.iter().any(|changed| changed == set_id) {
                changed_role_ids.push(set_id.clone());
            }
        }
        if !matched {
            return Err(format!("Invalid permission rule set code {code}"));
        }
    }
    let mut changed_roles = Vec::new();
    for set_id in changed_role_ids {
        for catalog in catalogs.iter() {
            let roles = catalog
                .get("permission_rule_sets")
                .and_then(Value::as_object)
                .ok_or_else(invalid)?;
            if let Some(role) = roles
                .values()
                .find(|role| role.get("set_id") == Some(&set_id))
            {
                changed_roles.push(role.clone());
                break;
            }
        }
    }
    Ok(Value::Array(changed_roles))
}

/// Find the highest rule ID across both active roles and reset templates.
fn max_rule_id(catalogs: &[Value]) -> schema::Result<i64> {
    let invalid = || io::Error::other("invalid permission rule data");
    let mut max_id = 0;
    for catalog in catalogs {
        let roles = catalog
            .get("permission_rule_sets")
            .and_then(Value::as_object)
            .ok_or_else(invalid)?;
        let defaults = catalog
            .get("reset_to_default")
            .and_then(Value::as_array)
            .ok_or_else(invalid)?;
        for role in roles.values().chain(defaults.iter()) {
            let groups = role
                .get("rule_groups")
                .and_then(Value::as_array)
                .ok_or_else(invalid)?;
            for group in groups {
                let rules = group
                    .get("rules")
                    .and_then(Value::as_array)
                    .ok_or_else(invalid)?;
                for rule in rules {
                    let id = rule.get("id").and_then(Value::as_i64).ok_or_else(invalid)?;
                    max_id = max_id.max(id);
                }
            }
        }
    }
    Ok(max_id)
}
