//! Apply `POST /page/set_permissions` changes to the stored permission rules.
//!
//! Each change names a role by code and a request rule type, which maps to a
//! stored rule type and parameters as observed on a reference site (see
//! `UNOFFICIAL_APIS.md`). Changes are upserts keyed by rule type and
//! parameters, applied in order: like the source, an invalid change stops the
//! request with an error message but keeps the changes before it.

use std::collections::BTreeSet;

use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Map, Value, json};

use super::load_role;
use crate::schema;

/// Request rule types whose single parameter comes from a named request key.
const KEYED_RULE_TYPES: [(&str, &str); 3] = [
    ("see_app", "app_code"),
    ("see_admin_settings", "setting_code"),
    ("use_connected_workflow", "workflow_code"),
];

/// Stored names of the entity checkbox rules, which requests must call `see`,
/// `create`, and `retire`. Sending the stored name fails like any rule type
/// whose parameters the request can't supply.
const STORED_ENTITY_RULE_TYPES: [&str; 3] = ["see_entity", "create_entity", "retire_entity"];

/// What one change does to the stored rules.
enum Action {
    /// Upsert a rule with this `allow` value.
    Rule(bool),
    /// Upsert a conditional rule (always `allow: false`) with this `retrieve_value`.
    Condition(String),
}

/// A role touched by the request, with the rule IDs it had before.
struct Touched {
    set_id: i64,
    earlier_rules: BTreeSet<i64>,
}

/// Apply a `permission_changes` array, returning the response or the source's error message.
///
/// Changes before an error stay applied, so callers commit either way. The
/// response lists each changed role once, in request order, as it was
/// loaded before the request's new rules were created: rules updated in place
/// show their new values, while rules the request created are left out, as
/// the source's response leaves them out.
pub(crate) fn set_permissions(
    connection: &Connection,
    changes: &Value,
) -> schema::Result<Result<Value, String>> {
    let changes = match changes {
        Value::Array(changes) => changes,
        Value::Object(_) => {
            return Ok(Err(
                "no implicit conversion of String into Integer".to_owned()
            ));
        }
        _ => return Ok(Err("invalid permission_changes".to_owned())),
    };
    let mut touched: Vec<(String, Touched)> = Vec::new();
    for change in changes {
        let empty = Map::new();
        let change = change.as_object().unwrap_or(&empty);
        let code = change
            .get("permission_rule_set_code")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let Some(set_id) = super::roles::by_code(connection, code)?.map(|role| role.set_id) else {
            return Ok(Err(format!("Invalid permission rule set code {code}")));
        };
        if !touched.iter().any(|(known, _)| known == code) {
            touched.push((
                code.to_owned(),
                Touched {
                    set_id,
                    earlier_rules: rule_ids(connection, set_id)?,
                },
            ));
        }
        if let Err(message) = apply(connection, set_id, change)? {
            return Ok(Err(message));
        }
    }
    let mut roles = Vec::with_capacity(touched.len());
    for (_, role) in touched {
        let Some(loaded) = load_role(connection, role.set_id)? else {
            continue;
        };
        roles.push(response_role(&loaded, &role.earlier_rules));
    }
    Ok(Ok(Value::Array(roles)))
}

/// The entity checkbox keys of an `update_prefs` `permissions` payload and the
/// stored rule types they set.
const PREFERENCE_RULE_TYPES: [(&str, &str); 4] = [
    ("see", "see_entity"),
    ("create", "create_entity"),
    ("retire", "retire_entity"),
    ("update_field_generic", "update_field"),
];

/// Apply the `permissions` payload of `POST /preferences/update_prefs`.
///
/// The payload maps entity types to checkbox keys (`see`, `create`, `retire`,
/// `update_field_generic`) and lists of `[role_code, allow]` entries; an object
/// of codes to values works like such a list. Entity names are stored as given,
/// including `"*"`, and other keys are ignored. `allow` is true for `true`,
/// `"true"`, or `1` and false for other values. Entries are applied in order;
/// like the source, a malformed payload, an unknown role code, or a null or
/// empty `allow` stops with an error (the source's `500`) and keeps the
/// changes before it.
pub(crate) fn apply_preference_permissions(
    connection: &Connection,
    payload: &Value,
) -> schema::Result<Result<(), ()>> {
    let Value::Object(entities) = payload else {
        return Ok(Err(()));
    };
    for (entity, checkboxes) in entities {
        let Value::Object(checkboxes) = checkboxes else {
            return Ok(Err(()));
        };
        for (key, entries) in checkboxes {
            let Some((_, rule_type)) = PREFERENCE_RULE_TYPES.iter().find(|(name, _)| name == key)
            else {
                continue;
            };
            let entries: Vec<(Option<&str>, Option<&Value>)> = match entries {
                Value::Array(entries) => {
                    let mut pairs = Vec::with_capacity(entries.len());
                    for entry in entries {
                        let Value::Array(items) = entry else {
                            return Ok(Err(()));
                        };
                        pairs.push((items.first().and_then(Value::as_str), items.get(1)));
                    }
                    pairs
                }
                Value::Object(entries) => entries
                    .iter()
                    .map(|(code, allow)| (Some(code.as_str()), Some(allow)))
                    .collect(),
                _ => return Ok(Err(())),
            };
            for (code, allow) in entries {
                let allow = match allow {
                    None | Some(Value::Null) => return Ok(Err(())),
                    Some(Value::String(text)) if text.is_empty() => return Ok(Err(())),
                    Some(Value::Bool(allow)) => *allow,
                    Some(Value::String(text)) => text == "true",
                    Some(Value::Number(number)) => number.as_i64() == Some(1),
                    Some(_) => false,
                };
                let Some(role) = code
                    .map(|code| super::roles::by_code(connection, code))
                    .transpose()?
                    .flatten()
                else {
                    return Ok(Err(()));
                };
                let parameters = [Some(entity.clone()), None, None];
                upsert(
                    connection,
                    role.set_id,
                    rule_type,
                    &parameters,
                    &Action::Rule(allow),
                )?;
            }
        }
    }
    Ok(Ok(()))
}

/// Apply one change to a role, or return the source's error message for it.
fn apply(
    connection: &Connection,
    set_id: i64,
    change: &Map<String, Value>,
) -> schema::Result<Result<(), String>> {
    let rule_type = change
        .get("rule_type")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let entity = wildcard(change, "entity_type");
    let field = wildcard(change, "field_name");
    let value = change
        .get("field_value")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let allow = Action::Rule(change.get("allow") == Some(&Value::Bool(true)));
    let condition = || {
        Action::Condition(match change.get("conditions") {
            None => "null".to_owned(),
            Some(conditions) => conditions.to_string(),
        })
    };
    let (stored, parameters, action) = match rule_type {
        "see" | "create" | "retire" => {
            let Some(entity) = entity else {
                return Ok(Err(format!("Invalid rule type {rule_type}")));
            };
            let stored = format!("{rule_type}_entity");
            (stored, [Some(entity), None, None], allow)
        }
        "update_field_generic" => ("update_field".to_owned(), [entity, None, None], allow),
        "see_field" => ("see_field".to_owned(), [entity, field, None], allow),
        "update_field" => ("update_field".to_owned(), [entity, field, value], allow),
        "see_entity_condition" | "retire_entity_condition" => {
            (rule_type.to_owned(), [entity, None, None], condition())
        }
        "update_field_condition" => {
            // The source stores a null-entity condition, which then breaks
            // `/permissions/fields_data` for the role; refuse it instead.
            let Some(entity) = entity else {
                return Ok(Err(format!("Invalid rule type {rule_type}")));
            };
            (
                rule_type.to_owned(),
                [Some(entity), field, value],
                condition(),
            )
        }
        "update_field_values" => {
            return transitions(connection, set_id, entity, field, change);
        }
        _ => {
            let Some(names) = parameter_names(connection, rule_type)? else {
                return Ok(Err(format!("Invalid rule type {rule_type}")));
            };
            let parameter = if let Some((_, key)) = KEYED_RULE_TYPES
                .iter()
                .find(|(keyed, _)| *keyed == rule_type)
            {
                change.get(*key).and_then(Value::as_str).map(str::to_owned)
            } else if names.is_empty() && !STORED_ENTITY_RULE_TYPES.contains(&rule_type) {
                None
            } else {
                return Ok(Err("Invalid rule arguments: {}".to_owned()));
            };
            (rule_type.to_owned(), [parameter, None, None], allow)
        }
    };
    upsert(connection, set_id, &stored, &parameters, &action)?;
    Ok(Ok(()))
}

/// Read an entity type or field name, treating `"*"` and null as every one.
fn wildcard(change: &Map<String, Value>, key: &str) -> Option<String> {
    change
        .get(key)
        .and_then(Value::as_str)
        .filter(|value| *value != "*")
        .map(str::to_owned)
}

/// List a role's current rule IDs.
fn rule_ids(connection: &Connection, set_id: i64) -> schema::Result<BTreeSet<i64>> {
    let mut statement =
        connection.prepare("SELECT id FROM _fake_sg_permission_rules WHERE set_id = ?1")?;
    let ids = statement
        .query_map([set_id], |row| row.get(0))?
        .collect::<Result<_, _>>()?;
    Ok(ids)
}

/// Return a known rule type's parameter names, or `None` for an unknown type.
///
/// Known types are those of the cloned roles, the advanced rules listed on the
/// permission page (which include rule types no role uses yet), and
/// `use_connected_workflow`.
fn parameter_names(
    connection: &Connection,
    rule_type: &str,
) -> schema::Result<Option<Vec<String>>> {
    let stored: Option<String> = connection
        .query_row(
            "SELECT parameter_names FROM _fake_sg_permission_rule_types WHERE rule_type = ?1",
            [rule_type],
            |row| row.get(0),
        )
        .optional()?;
    if let Some(stored) = stored {
        let names: Value = serde_json::from_str(&stored)?;
        return Ok(Some(
            names
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect(),
        ));
    }
    if rule_type == "use_connected_workflow" {
        return Ok(Some(vec!["workflow_code".to_owned()]));
    }
    let mut statement = connection.prepare("SELECT payload FROM _fake_sg_permission_data")?;
    let payloads: Vec<String> = statement
        .query_map([], |row| row.get(0))?
        .collect::<Result<_, _>>()?;
    for payload in payloads {
        let payload: Value = serde_json::from_str(&payload)?;
        let listed = payload
            .get("advanced_permissions")
            .and_then(Value::as_object)
            .into_iter()
            .flat_map(|roles| roles.values())
            .filter_map(|role| role.get("permissions").and_then(Value::as_array))
            .flatten()
            .any(|item| item.get("rule_type").and_then(Value::as_str) == Some(rule_type));
        if listed {
            return Ok(Some(Vec::new()));
        }
    }
    Ok(None)
}

/// Update the role's rule with the same type and parameters, or create one.
fn upsert(
    connection: &Connection,
    set_id: i64,
    rule_type: &str,
    parameters: &[Option<String>; 3],
    action: &Action,
) -> schema::Result<i64> {
    let existing: Option<i64> = connection
        .query_row(
            "SELECT id FROM _fake_sg_permission_rules
             WHERE set_id = ?1 AND rule_type = ?2
               AND parameter_1 IS ?3 AND parameter_2 IS ?4 AND parameter_3 IS ?5
             ORDER BY id LIMIT 1",
            params![
                set_id,
                rule_type,
                parameters[0],
                parameters[1],
                parameters[2]
            ],
            |row| row.get(0),
        )
        .optional()?;
    let (allow, retrieve_value) = match action {
        Action::Rule(allow) => (*allow, None),
        Action::Condition(value) => (false, Some(value.as_str())),
    };
    if let Some(id) = existing {
        match action {
            Action::Rule(_) => connection.execute(
                "UPDATE _fake_sg_permission_rules SET allow = ?1 WHERE set_id = ?2 AND id = ?3",
                params![allow, set_id, id],
            )?,
            Action::Condition(_) => connection.execute(
                "UPDATE _fake_sg_permission_rules SET allow = 0, retrieve_value = ?1
                 WHERE set_id = ?2 AND id = ?3",
                params![retrieve_value, set_id, id],
            )?,
        };
        return Ok(id);
    }
    let id: i64 = connection.query_row(
        "SELECT COALESCE(MAX(id), 0) + 1 FROM _fake_sg_permission_rules",
        [],
        |row| row.get(0),
    )?;
    connection.execute(
        "INSERT INTO _fake_sg_permission_rules
            (id, set_id, rule_type, allow, parameter_1, parameter_2, parameter_3, parameter_4,
             retrieve_value, payload)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, NULL, ?8, '{}')",
        params![
            id,
            set_id,
            rule_type,
            allow,
            parameters[0],
            parameters[1],
            parameters[2],
            retrieve_value
        ],
    )?;
    Ok(id)
}

/// Replace a status field's transition rules from `update_from` and `update_to`.
///
/// As observed on the source, this removes the field's `update_field` rule
/// and all of its `update_field_condition` rules, then creates an
/// `update_field` rule (allowed when `update_to` has values), a hidden
/// `system_field_update_deny_rule` condition, and one condition per target
/// value (`$BLANK$` for null) that accepts the `update_from` values. A
/// field-level custom condition is kept by combining it with these; an
/// entity-wide condition is combined only with the target conditions.
fn transitions(
    connection: &Connection,
    set_id: i64,
    entity: Option<String>,
    field: Option<String>,
    change: &Map<String, Value>,
) -> schema::Result<Result<(), String>> {
    let list = |key: &str| match change.get(key) {
        Some(Value::Array(values)) => Ok(values.clone()),
        other => Err(format!(
            "no implicit conversion of {} into Array",
            ruby_class(other)
        )),
    };
    let (from, to) = match (list("update_from"), list("update_to")) {
        (Ok(from), Ok(to)) => (from, to),
        (Err(message), _) | (_, Err(message)) => return Ok(Err(message)),
    };
    let condition = |field: Option<&String>| -> schema::Result<Option<Value>> {
        let value: Option<String> = connection
            .query_row(
                "SELECT retrieve_value FROM _fake_sg_permission_rules
                 WHERE set_id = ?1 AND rule_type = 'update_field_condition'
                   AND parameter_1 IS ?2 AND parameter_2 IS ?3 AND parameter_3 IS NULL
                 ORDER BY id LIMIT 1",
                params![set_id, entity, field],
                |row| row.get(0),
            )
            .optional()?
            .flatten();
        Ok(value.and_then(|value| serde_json::from_str(&value).ok()))
    };
    let field_base = condition(field.as_ref())?
        .map(|value| custom_conditions(&value))
        .unwrap_or_default();
    let entity_base = if field.is_some() {
        condition(None)?
            .map(|value| custom_conditions(&value))
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    connection.execute(
        "DELETE FROM _fake_sg_permission_rules
         WHERE set_id = ?1 AND parameter_1 IS ?2 AND parameter_2 IS ?3
           AND ((rule_type = 'update_field' AND parameter_3 IS NULL)
                OR rule_type = 'update_field_condition')",
        params![set_id, entity, field],
    )?;
    let parameters = |value: Option<String>| [entity.clone(), field.clone(), value];
    upsert(
        connection,
        set_id,
        "update_field",
        &parameters(None),
        &Action::Rule(!to.is_empty()),
    )?;
    let and = |mut conditions: Vec<Value>, last: Option<Value>| {
        conditions.extend(last);
        json!({"logical_operator": "and", "conditions": conditions})
    };
    if to.is_empty() {
        if !field_base.is_empty() {
            let value = and(field_base, None).to_string();
            insert_condition(connection, set_id, &parameters(None), value)?;
        }
        return Ok(Ok(()));
    }
    let system = json!({
        "path": "id", "relation": "is", "values": [-1], "system_field_update_deny_rule": true,
    });
    let system = if field_base.is_empty() {
        system
    } else {
        and(field_base.clone(), Some(system))
    };
    insert_condition(connection, set_id, &parameters(None), system.to_string())?;
    let path = field.clone().unwrap_or_default();
    let sources: Vec<Value> = from
        .iter()
        .map(|value| json!({"path": path, "relation": "is", "values": [value]}))
        .collect();
    let sources = json!({"logical_operator": "or", "conditions": sources});
    let base = if field_base.is_empty() {
        entity_base
    } else {
        field_base
    };
    let accepted = if base.is_empty() {
        sources
    } else {
        and(base, Some(sources))
    };
    for target in &to {
        let value = target.as_str().unwrap_or("$BLANK$").to_owned();
        insert_condition(
            connection,
            set_id,
            &parameters(Some(value)),
            accepted.to_string(),
        )?;
    }
    Ok(Ok(()))
}

/// Create or replace a transition's conditional rule.
fn insert_condition(
    connection: &Connection,
    set_id: i64,
    parameters: &[Option<String>; 3],
    retrieve_value: String,
) -> schema::Result<i64> {
    upsert(
        connection,
        set_id,
        "update_field_condition",
        parameters,
        &Action::Condition(retrieve_value),
    )
}

/// Extract the custom part of an existing condition: its `and` members without
/// the hidden transition rule, or the condition itself.
fn custom_conditions(condition: &Value) -> Vec<Value> {
    let is_system = |value: &Value| value.get("system_field_update_deny_rule").is_some();
    if is_system(condition) {
        return Vec::new();
    }
    match (
        condition.get("logical_operator").and_then(Value::as_str),
        condition.get("conditions").and_then(Value::as_array),
    ) {
        (Some("and"), Some(members)) => members
            .iter()
            .filter(|member| !is_system(member))
            .cloned()
            .collect(),
        _ => vec![condition.clone()],
    }
}

/// Name a JSON value's Ruby class, as the source's conversion errors do.
fn ruby_class(value: Option<&Value>) -> &'static str {
    match value {
        None | Some(Value::Null) => "nil",
        Some(Value::Bool(true)) => "true",
        Some(Value::Bool(false)) => "false",
        Some(Value::Number(number)) if number.is_f64() => "Float",
        Some(Value::Number(_)) => "Integer",
        Some(Value::String(_)) => "String",
        Some(Value::Array(_)) => "Array",
        Some(Value::Object(_)) => "Hash",
    }
}

/// Shape a changed role for the response: identity and the rules it had before the request.
fn response_role(role: &Value, earlier_rules: &BTreeSet<i64>) -> Value {
    let groups: Vec<Value> = role
        .get("rule_groups")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|group| {
            let mut group = group.as_object()?.clone();
            let rules: Vec<Value> = group
                .get("rules")
                .and_then(Value::as_array)?
                .iter()
                .filter(|rule| {
                    rule.get("id")
                        .and_then(Value::as_i64)
                        .is_some_and(|id| earlier_rules.contains(&id))
                })
                .cloned()
                .collect();
            if rules.is_empty() {
                return None;
            }
            group.insert("rules".to_owned(), Value::Array(rules));
            Some(Value::Object(group))
        })
        .collect();
    let mut result = Map::new();
    for key in ["set_id", "code", "display_name"] {
        result.insert(
            key.to_owned(),
            role.get(key).cloned().unwrap_or(Value::Null),
        );
    }
    result.insert("rule_groups".to_owned(), Value::Array(groups));
    Value::Object(result)
}
