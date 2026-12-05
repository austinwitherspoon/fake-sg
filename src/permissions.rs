//! Preserve permission-page data so cloned sites can reproduce their role rules.

use rusqlite::{Connection, OptionalExtension, Transaction};
use serde_json::{Value, json};
use std::{collections::BTreeMap, io};

use crate::schema;

mod summaries;

pub(crate) use summaries::field_summaries;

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

/// Rule keys stored in their own columns; any other key is kept in `payload`.
const RULE_COLUMNS: [&str; 7] = [
    "id",
    "allow",
    "parameter_1",
    "parameter_2",
    "parameter_3",
    "parameter_4",
    "retrieve_value",
];

/// Role keys stored in their own columns; any other key is kept in `payload`.
const ROLE_COLUMNS: [&str; 6] = [
    "set_id",
    "code",
    "display_name",
    "description",
    "parent_set_id",
    "rule_groups",
];

/// Create the permission tables used by clones and the permission editor.
///
/// Roles, rule types, and rules each have their own table so the web endpoints
/// can edit individual rules. Every row keeps the keys it doesn't model in a
/// JSON `payload`, and `_fake_sg_permission_data` keeps the rest of each
/// original permission-page response, so nothing the source sent is lost.
pub(crate) fn create_tables(connection: &Connection) -> schema::Result<()> {
    connection.execute_batch(
        "CREATE TABLE _fake_sg_permission_data (
            entity_type TEXT PRIMARY KEY, payload TEXT NOT NULL
        );
        CREATE TABLE _fake_sg_permission_rule_types (
            rule_type TEXT PRIMARY KEY, rule_type_name TEXT,
            parameter_names TEXT NOT NULL, payload TEXT NOT NULL
        );
        CREATE TABLE _fake_sg_permission_roles (
            set_id INTEGER PRIMARY KEY, entity_type TEXT NOT NULL,
            is_default INTEGER NOT NULL, code TEXT NOT NULL, display_name TEXT,
            description TEXT, parent_set_id INTEGER, payload TEXT NOT NULL
        );
        CREATE TABLE _fake_sg_permission_rules (
            id INTEGER NOT NULL, set_id INTEGER NOT NULL, rule_type TEXT NOT NULL,
            allow INTEGER, parameter_1 TEXT, parameter_2 TEXT, parameter_3 TEXT,
            parameter_4 TEXT, retrieve_value TEXT, payload TEXT NOT NULL,
            PRIMARY KEY (set_id, id)
        );
        CREATE INDEX _fake_sg_permission_rules_by_role
            ON _fake_sg_permission_rules (set_id, rule_type);",
    )?;
    Ok(())
}

/// Store both role types and their original response data in the clone transaction.
pub(crate) fn store(transaction: &Transaction<'_>, data: &[(&str, Value)]) -> schema::Result<()> {
    create_tables(transaction)?;
    for (entity_type, payload) in data {
        save(transaction, entity_type, payload)?;
    }
    Ok(())
}

/// Replace the stored roles and rules of one role type with a complete catalog.
///
/// `payload` has the `/permissions/data/{entity_type}` shape. Rule type names
/// and parameter names are merged into the shared rule type table.
pub(crate) fn save(
    connection: &Connection,
    entity_type: &str,
    payload: &Value,
) -> schema::Result<()> {
    validate(payload)?;
    let invalid = || io::Error::other("invalid permission data response");
    connection.execute(
        "DELETE FROM _fake_sg_permission_rules WHERE set_id IN
            (SELECT set_id FROM _fake_sg_permission_roles WHERE entity_type = ?1)",
        [entity_type],
    )?;
    connection.execute(
        "DELETE FROM _fake_sg_permission_roles WHERE entity_type = ?1",
        [entity_type],
    )?;
    let object = payload.as_object().ok_or_else(invalid)?;
    let roles = object
        .get("permission_rule_sets")
        .and_then(Value::as_object)
        .ok_or_else(invalid)?;
    let defaults = object
        .get("reset_to_default")
        .and_then(Value::as_array)
        .ok_or_else(invalid)?;
    for (is_default, role) in roles
        .values()
        .map(|role| (false, role))
        .chain(defaults.iter().map(|role| (true, role)))
    {
        save_role(connection, entity_type, is_default, role)?;
    }
    let rest: serde_json::Map<String, Value> = object
        .iter()
        .filter(|(key, _)| !matches!(key.as_str(), "permission_rule_sets" | "reset_to_default"))
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    connection.execute(
        "INSERT INTO _fake_sg_permission_data (entity_type, payload) VALUES (?1, ?2)
         ON CONFLICT (entity_type) DO UPDATE SET payload = excluded.payload",
        (entity_type, serde_json::to_string(&rest)?),
    )?;
    Ok(())
}

/// Insert one role, its rule types, and its rules.
///
/// `entity_type` is the role's caller type (`HumanUser` or `ApiUser`), and
/// `is_default` marks the read-only templates listed in `reset_to_default`.
pub(crate) fn save_role(
    connection: &Connection,
    entity_type: &str,
    is_default: bool,
    role: &Value,
) -> schema::Result<()> {
    let invalid = || io::Error::other("invalid permission role");
    let object = role.as_object().ok_or_else(invalid)?;
    let set_id = object
        .get("set_id")
        .and_then(Value::as_i64)
        .ok_or_else(invalid)?;
    let text = |key: &str| -> schema::Result<Option<String>> {
        match object.get(key) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(value)) => Ok(Some(value.clone())),
            Some(_) => Err(io::Error::other(format!("invalid permission role {key}")).into()),
        }
    };
    let code = text("code")?.ok_or_else(invalid)?;
    let display_name = text("display_name")?;
    let parent = match object.get("parent_set_id") {
        None | Some(Value::Null) => None,
        Some(value) => Some(value.as_i64().ok_or_else(invalid)?),
    };
    let rest: serde_json::Map<String, Value> = object
        .iter()
        .filter(|(key, _)| !ROLE_COLUMNS.contains(&key.as_str()))
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    connection.execute(
        "INSERT INTO _fake_sg_permission_roles
            (set_id, entity_type, is_default, code, display_name, description, parent_set_id, payload)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        rusqlite::params![
            set_id,
            entity_type,
            is_default,
            code,
            display_name,
            text("description")?,
            parent,
            serde_json::to_string(&rest)?,
        ],
    )?;
    let groups = object
        .get("rule_groups")
        .and_then(Value::as_array)
        .ok_or_else(invalid)?;
    for group in groups {
        let group = group.as_object().ok_or_else(invalid)?;
        let rule_type = group
            .get("rule_type")
            .and_then(Value::as_str)
            .ok_or_else(invalid)?;
        save_rule_type(connection, rule_type, group)?;
        let rules = group
            .get("rules")
            .and_then(Value::as_array)
            .ok_or_else(invalid)?;
        for rule in rules {
            save_rule(connection, set_id, rule_type, rule)?;
        }
    }
    Ok(())
}

/// Record a rule type's display name and parameter names the first time it is seen.
fn save_rule_type(
    connection: &Connection,
    rule_type: &str,
    group: &serde_json::Map<String, Value>,
) -> schema::Result<()> {
    let name = match group.get("rule_type_name") {
        None | Some(Value::Null) => None,
        Some(Value::String(name)) => Some(name.clone()),
        Some(_) => return Err(io::Error::other("invalid permission rule type name").into()),
    };
    let parameters = group.get("parameter_names").cloned().unwrap_or(Value::Null);
    let rest: serde_json::Map<String, Value> = group
        .iter()
        .filter(|(key, _)| {
            !matches!(
                key.as_str(),
                "rule_type" | "rule_type_name" | "parameter_names" | "rules"
            )
        })
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    connection.execute(
        "INSERT INTO _fake_sg_permission_rule_types (rule_type, rule_type_name, parameter_names, payload)
         VALUES (?1, ?2, ?3, ?4) ON CONFLICT (rule_type) DO NOTHING",
        (
            rule_type,
            name,
            serde_json::to_string(&parameters)?,
            serde_json::to_string(&rest)?,
        ),
    )?;
    Ok(())
}

/// Insert one rule, keeping values that don't fit its typed columns in `payload`.
pub(crate) fn save_rule(
    connection: &Connection,
    set_id: i64,
    rule_type: &str,
    rule: &Value,
) -> schema::Result<()> {
    let object = rule
        .as_object()
        .ok_or_else(|| io::Error::other("invalid permission rule"))?;
    let id = object
        .get("id")
        .and_then(Value::as_i64)
        .ok_or_else(|| io::Error::other("permission rule ID is missing"))?;
    let mut rest = serde_json::Map::new();
    for (key, value) in object {
        let typed = match key.as_str() {
            "id" => true,
            "allow" => matches!(value, Value::Null | Value::Bool(_)),
            key if RULE_COLUMNS.contains(&key) => matches!(value, Value::Null | Value::String(_)),
            _ => false,
        };
        if !typed {
            rest.insert(key.clone(), value.clone());
        }
    }
    let text = |key: &str| object.get(key).and_then(Value::as_str);
    connection.execute(
        "INSERT INTO _fake_sg_permission_rules
            (id, set_id, rule_type, allow, parameter_1, parameter_2, parameter_3, parameter_4,
             retrieve_value, payload)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
        rusqlite::params![
            id,
            set_id,
            rule_type,
            object.get("allow").and_then(Value::as_bool),
            text("parameter_1"),
            text("parameter_2"),
            text("parameter_3"),
            text("parameter_4"),
            text("retrieve_value"),
            serde_json::to_string(&rest)?,
        ],
    )?;
    Ok(())
}

/// Tell whether the database has stored permission roles.
pub(crate) fn has_data(connection: &Connection) -> schema::Result<bool> {
    Ok(connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='_fake_sg_permission_roles')",
        [],
        |row| row.get(0),
    )?)
}

/// Load a complete permission-page response for one role type.
///
/// The per-role summaries are recomputed from the stored rules, so they
/// reflect rule edits. Roles are keyed and ordered by code, rule groups are ordered by rule type,
/// and rules by their parameters with nulls last, as the source orders them.
/// Returns `None` when the database has no permission data for the type.
pub(crate) fn load(connection: &Connection, entity_type: &str) -> schema::Result<Option<Value>> {
    if !has_data(connection)? {
        return Ok(None);
    }
    let payload: Option<String> = connection
        .query_row(
            "SELECT payload FROM _fake_sg_permission_data WHERE entity_type = ?1",
            [entity_type],
            |row| row.get(0),
        )
        .optional()?;
    let Some(payload) = payload else {
        return Ok(None);
    };
    let mut rest: serde_json::Map<String, Value> = serde_json::from_str(&payload)?;
    let roles: Vec<(i64, bool)> = {
        let mut statement = connection.prepare(
            "SELECT set_id, is_default FROM _fake_sg_permission_roles
             WHERE entity_type = ?1 ORDER BY code, set_id",
        )?;
        statement
            .query_map([entity_type], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<Result<_, _>>()?
    };
    let mut active = serde_json::Map::new();
    let mut defaults = Vec::new();
    for (set_id, is_default) in roles {
        let role = load_role(connection, set_id)?
            .ok_or_else(|| io::Error::other("permission role disappeared while loading"))?;
        if is_default {
            defaults.push(role);
        } else {
            let code = role
                .get("code")
                .and_then(Value::as_str)
                .ok_or_else(|| io::Error::other("permission role code is missing"))?
                .to_owned();
            active.insert(code, role);
        }
    }
    summaries::refresh(&mut rest, &active);
    let mut data = serde_json::Map::new();
    data.insert("permission_rule_sets".to_owned(), Value::Object(active));
    data.insert("reset_to_default".to_owned(), Value::Array(defaults));
    data.extend(rest);
    let data = Value::Object(data);
    validate(&data)?;
    Ok(Some(data))
}

/// Load one stored role, with its rule groups, by role ID.
///
/// Returns `None` when there is no permission data or no such role.
pub(crate) fn load_role(connection: &Connection, set_id: i64) -> schema::Result<Option<Value>> {
    if !has_data(connection)? {
        return Ok(None);
    }
    let role = connection
        .query_row(
            "SELECT code, display_name, description, parent_set_id, payload
             FROM _fake_sg_permission_roles WHERE set_id = ?1",
            [set_id],
            |row| {
                let mut role = serde_json::Map::new();
                role.insert("set_id".to_owned(), json!(set_id));
                role.insert("code".to_owned(), json!(row.get::<_, String>(0)?));
                for (index, key) in ["display_name", "description"].into_iter().enumerate() {
                    role.insert(
                        key.to_owned(),
                        json!(row.get::<_, Option<String>>(1 + index)?),
                    );
                }
                role.insert(
                    "parent_set_id".to_owned(),
                    json!(row.get::<_, Option<i64>>(3)?),
                );
                Ok((role, row.get::<_, String>(4)?))
            },
        )
        .optional()?;
    let Some((mut role, payload)) = role else {
        return Ok(None);
    };
    role.insert(
        "rule_groups".to_owned(),
        Value::Array(load_groups(connection, set_id)?),
    );
    let rest: serde_json::Map<String, Value> = serde_json::from_str(&payload)?;
    role.extend(rest);
    Ok(Some(Value::Object(role)))
}

/// Build a role's rule groups from its stored rules in the source's order.
fn load_groups(connection: &Connection, set_id: i64) -> schema::Result<Vec<Value>> {
    let mut statement = connection.prepare(
        "SELECT r.rule_type, t.rule_type_name, t.parameter_names, t.payload,
                r.id, r.allow, r.parameter_1, r.parameter_2, r.parameter_3, r.parameter_4,
                r.retrieve_value, r.payload
         FROM _fake_sg_permission_rules r
         LEFT JOIN _fake_sg_permission_rule_types t ON t.rule_type = r.rule_type
         WHERE r.set_id = ?1
         ORDER BY r.rule_type,
                  r.parameter_1 IS NULL, r.parameter_1, r.parameter_2 IS NULL, r.parameter_2,
                  r.parameter_3 IS NULL, r.parameter_3, r.parameter_4 IS NULL, r.parameter_4,
                  r.allow, r.id",
    )?;
    let mut rows = statement.query([set_id])?;
    let mut groups: Vec<Value> = Vec::new();
    while let Some(row) = rows.next()? {
        let rule_type: String = row.get(0)?;
        let starts_group = groups
            .last()
            .and_then(|group| group.get("rule_type"))
            .and_then(Value::as_str)
            != Some(rule_type.as_str());
        if starts_group {
            let mut group = serde_json::Map::new();
            group.insert("rule_type".to_owned(), json!(rule_type));
            group.insert("rules".to_owned(), json!([]));
            let name: Option<String> = row.get(1)?;
            let parameters: Option<String> = row.get(2)?;
            let extra: Option<String> = row.get(3)?;
            if let Some(parameters) = parameters {
                if let Some(name) = name {
                    group.insert("rule_type_name".to_owned(), json!(name));
                }
                let parameters: Value = serde_json::from_str(&parameters)?;
                if !parameters.is_null() {
                    group.insert("parameter_names".to_owned(), parameters);
                }
            }
            if let Some(extra) = extra {
                let extra: serde_json::Map<String, Value> = serde_json::from_str(&extra)?;
                group.extend(extra);
            }
            groups.push(Value::Object(group));
        }
        let mut rule = serde_json::Map::new();
        rule.insert("id".to_owned(), json!(row.get::<_, i64>(4)?));
        rule.insert("allow".to_owned(), json!(row.get::<_, Option<bool>>(5)?));
        for (index, key) in RULE_COLUMNS[2..].iter().enumerate() {
            rule.insert(
                (*key).to_owned(),
                json!(row.get::<_, Option<String>>(6 + index)?),
            );
        }
        let extra: String = row.get(11)?;
        let extra: serde_json::Map<String, Value> = serde_json::from_str(&extra)?;
        rule.extend(extra);
        if let Some(Value::Array(rules)) =
            groups.last_mut().and_then(|group| group.get_mut("rules"))
        {
            rules.push(Value::Object(rule));
        }
    }
    Ok(groups)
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

#[cfg(test)]
mod tests {
    //! Check that stored permission catalogs load back in the source server's shape.

    use super::*;

    /// Store rules out of order with extra keys, then load them in the source's order.
    #[test]
    fn catalogs_round_trip_in_source_order() {
        let mut connection = Connection::open_in_memory().expect("open database");
        let rule = |id: i64, allow: bool, entity: Option<&str>| {
            json!({"id": id, "allow": allow, "parameter_1": entity, "parameter_2": null,
                   "parameter_3": null, "parameter_4": null, "retrieve_value": null})
        };
        let role = json!({
            "set_id": 8, "code": "artist", "display_name": "Artist", "description": null,
            "parent_set_id": 5,
            "rule_groups": [
                {"rule_type": "see_entity", "rules": [
                    rule(3, true, None), rule(2, true, Some("Shot")), rule(1, false, Some("Asset")),
                    rule(4, false, Some("Shot")),
                ], "rule_type_name": "See entities", "parameter_names": ["entity_type"]},
                {"rule_type": "api_access", "rules": [
                    {"id": 5, "allow": true, "parameter_1": null, "parameter_2": null,
                     "parameter_3": null, "parameter_4": null, "retrieve_value": null,
                     "future": [1]},
                ], "rule_type_name": "Allow user API access", "parameter_names": []},
            ],
            "updated_by": "Someone",
        });
        let catalog = json!({
            "permission_rule_sets": {"artist": role},
            "reset_to_default": [],
            "future_section": {"kept": true},
        });
        let transaction = connection.transaction().expect("transaction");
        store(&transaction, &[("HumanUser", catalog)]).expect("store");
        transaction.commit().expect("commit");
        let loaded = load(&connection, "HumanUser")
            .expect("load")
            .expect("catalog");
        let groups = &loaded["permission_rule_sets"]["artist"]["rule_groups"];
        assert_eq!(groups[0]["rule_type"], "api_access");
        assert_eq!(groups[0]["rules"][0]["future"], json!([1]));
        let ids: Vec<i64> = groups[1]["rules"]
            .as_array()
            .expect("rules")
            .iter()
            .filter_map(|rule| rule["id"].as_i64())
            .collect();
        // Parameters sort with nulls last; equal parameters list denials first.
        assert_eq!(ids, [1, 4, 2, 3]);
        assert_eq!(groups[1]["parameter_names"], json!(["entity_type"]));
        assert_eq!(
            loaded["permission_rule_sets"]["artist"]["updated_by"],
            "Someone"
        );
        assert_eq!(loaded["permission_rule_sets"]["artist"]["parent_set_id"], 5);
        assert_eq!(loaded["future_section"], json!({"kept": true}));
    }
}
