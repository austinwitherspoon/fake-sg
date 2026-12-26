//! Describe permission roles the way `shotgun_api3` 3.11's read-only methods do.
//!
//! `schema_permission_group_read`, `schema_permission_entity_read`, and
//! `schema_permission_field_read` report stored rules as `allowed`, `denied`,
//! or `conditional` actions. Their layout comes from Autodesk's documentation;
//! the reference site is older than these methods. Where the documentation
//! doesn't show a value, these are fake-sg's choices: `value_exceptions` maps
//! a field to its `allow` and `deny` values, several conditions are joined
//! into one filter tree, and keys that don't apply are left out.

use chrono::NaiveDateTime;
use serde_json::{Map, Value, json};

use crate::schema::Schema;

use super::summaries::{
    allows, best, entity_summary, field_summaries, group, parameter, system_update_denial,
};

/// Describe a role: its ID, code, names, parent, and last change.
pub(crate) fn describe(role: &Value, entity_type: &str) -> Value {
    let updated_at = role
        .get("updated_at")
        .and_then(Value::as_str)
        .map(|stored| {
            NaiveDateTime::parse_from_str(stored, "%Y-%m-%d %H:%M:%S UTC").map_or_else(
                |_| stored.to_owned(),
                |time| time.format("%Y-%m-%dT%H:%M:%SZ").to_string(),
            )
        });
    json!({
        "id": role.get("set_id"),
        "code": role.get("code"),
        "display_name": role.get("display_name"),
        "entity_type": entity_type,
        "parent_set_id": role.get("parent_set_id"),
        "updated_at": updated_at,
    })
}

/// Describe what a role may do with records of one entity type.
pub(crate) fn entity_actions(role: &Value, entity: &str) -> Value {
    let decide = |rule_type: &str| {
        let allowed = best(group(role, rule_type).iter(), entity, None).is_some_and(allows);
        action(allowed, &conditions(role, rule_type, entity, None))
    };
    let updates = group(role, "update_field");
    let generic = updates
        .iter()
        .filter(|rule| parameter(rule, 2).is_none() && parameter(rule, 3).is_none());
    let mut update = action(
        best(generic, entity, None).is_some_and(allows),
        &conditions(role, "update_field", entity, None),
    );
    let of_entity: Vec<&Value> = updates
        .iter()
        .filter(|rule| parameter(rule, 1).is_none_or(|kind| kind == entity))
        .collect();
    let named = |allowed: bool| -> Vec<&str> {
        of_entity
            .iter()
            .filter(|rule| parameter(rule, 3).is_none() && allows(rule) == allowed)
            .filter_map(|rule| parameter(rule, 2))
            .collect()
    };
    let (allow, deny) = (named(true), named(false));
    if !allow.is_empty() || !deny.is_empty() {
        update.insert(
            "field_exceptions".to_owned(),
            json!({"allow": allow, "deny": deny}),
        );
    }
    add_value_exceptions(&mut update, &of_entity);
    json!({
        "read": decide("see_entity"),
        "create": decide("create_entity"),
        "update": update,
        "retire": decide("retire_entity"),
        "delete": decide("retire_entity"),
    })
}

/// Describe a role's access to one entity type, with the permission page's summary.
pub(crate) fn entity_permissions(role: &Value, role_type: &str, entity: &str) -> Value {
    json!({
        "permission_group": describe(role, role_type),
        "entity_type": entity,
        "permissions": entity_summary(role, entity),
        "actions": entity_actions(role, entity),
    })
}

/// Describe a role's access to each field of one entity type.
///
/// `viewer` is the caller's role when it may only learn about fields it can
/// see itself; `None` lists every field.
pub(crate) fn field_permissions(
    role: &Value,
    role_type: &str,
    entity: &str,
    schema: &Schema,
    viewer: Option<&Value>,
) -> Value {
    let template = json!({entity: []});
    let summaries = field_summaries(role, &template, schema);
    let fields: Vec<Value> = summaries[entity]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|summary| {
            let name = summary["name"].as_str();
            viewer.is_none_or(|viewer| {
                best(group(viewer, "see_field").iter(), entity, name).is_some_and(allows)
            })
        })
        .map(|summary| describe_field(role, entity, summary))
        .collect();
    json!({
        "permission_group": describe(role, role_type),
        "entity_type": entity,
        "fields": fields,
    })
}

/// Build one field's entry from the permission page's summary of it.
fn describe_field(role: &Value, entity: &str, summary: &Value) -> Value {
    let name = summary["name"].as_str().unwrap_or_default();
    let hidden = summary["see_restricted"] == "entity_type_not_visible";
    let see = action(summary["see"] == true && !hidden, &[]);
    let read_only = summary["update_restricted"] == "read_only";
    let conditions = if read_only || hidden {
        Vec::new()
    } else {
        conditions(role, "update_field", entity, Some(name))
    };
    let mut update = action(summary["update"] == true && !hidden, &conditions);
    if !read_only {
        let rules: Vec<&Value> = group(role, "update_field")
            .iter()
            .filter(|rule| {
                parameter(rule, 1).is_none_or(|kind| kind == entity)
                    && parameter(rule, 2) == Some(name)
            })
            .collect();
        add_value_exceptions(&mut update, &rules);
    }
    let mut field = json!({
        "field_name": name,
        "display_name": summary["display_name"],
        "permissions": summary,
        "see": see,
        "update": update,
    });
    if let (Some(from), Some(to)) = (summary.get("update_from"), summary.get("update_to")) {
        field["status_transitions"] = json!({"from": from, "to": to});
    }
    field
}

/// Turn a rule and its conditions into `access`, with the condition that decides.
///
/// A condition that says the same as the rule changes nothing. Denials that
/// lift when their filter matches must all match; allowances need only one.
fn action(allowed: bool, conditions: &[&Value]) -> Map<String, Value> {
    let mut filters: Vec<Value> = conditions
        .iter()
        .filter(|rule| allows(rule) != allowed)
        .filter_map(|rule| rule.get("retrieve_value").and_then(Value::as_str))
        .filter_map(|filter| serde_json::from_str(filter).ok())
        .collect();
    let access = match (filters.is_empty(), allowed) {
        (false, _) => "conditional",
        (true, true) => "allowed",
        (true, false) => "denied",
    };
    let mut action = Map::new();
    action.insert("access".to_owned(), json!(access));
    if filters.len() > 1 {
        let operator = if allowed { "and" } else { "or" };
        filters = vec![json!({"logical_operator": operator, "conditions": filters})];
    }
    if let Some(filter) = filters.pop() {
        action.insert("condition".to_owned(), filter);
    }
    action
}

/// List the conditional rules behind an action on an entity type or one of its fields.
///
/// Rules for single values, such as status transitions, are left out.
fn conditions<'a>(
    role: &'a Value,
    rule_type: &str,
    entity: &str,
    field: Option<&str>,
) -> Vec<&'a Value> {
    group(role, &format!("{rule_type}_condition"))
        .iter()
        .filter(|rule| {
            parameter(rule, 1) == Some(entity)
                && parameter(rule, 2).is_none_or(|name| Some(name) == field)
                && parameter(rule, 3).is_none()
                && !system_update_denial(rule)
        })
        .collect()
}

/// Add rules for single field values as `{"field": {"allow": [...], "deny": [...]}}`.
fn add_value_exceptions(action: &mut Map<String, Value>, rules: &[&Value]) {
    let mut fields = Map::new();
    for rule in rules {
        if let (Some(field), Some(value)) = (parameter(rule, 2), parameter(rule, 3)) {
            let lists = fields
                .entry(field.to_owned())
                .or_insert_with(|| json!({"allow": [], "deny": []}));
            let list = if allows(rule) { "allow" } else { "deny" };
            if let Some(values) = lists[list].as_array_mut() {
                values.push(json!(value));
            }
        }
    }
    if !fields.is_empty() {
        action.insert("value_exceptions".to_owned(), Value::Object(fields));
    }
}

#[cfg(test)]
mod tests {
    //! Check how rules and conditions combine into access values.

    use super::*;

    /// A rule's type, whether it allows, its parameters, and its condition.
    type Rule<'a> = (&'a str, bool, [Option<&'a str>; 3], Option<&'a str>);

    /// Build a role from its rules.
    fn role(rules: &[Rule<'_>]) -> Value {
        let mut groups: Map<String, Value> = Map::new();
        for (kind, allow, [first, second, third], condition) in rules {
            let group = groups
                .entry((*kind).to_owned())
                .or_insert_with(|| json!({"rule_type": kind, "rules": []}));
            group["rules"].as_array_mut().unwrap().push(json!({
                "allow": allow, "parameter_1": first, "parameter_2": second,
                "parameter_3": third, "retrieve_value": condition,
            }));
        }
        json!({"rule_groups": groups.values().collect::<Vec<_>>()})
    }

    /// Report plain rules, conditions that lift a denial or grant access, and exceptions.
    #[test]
    fn actions_combine_rules_and_conditions() {
        let shot = Some("Shot");
        let role = role(&[
            ("see_entity", true, [None, None, None], None),
            (
                "see_entity_condition",
                false,
                [shot, None, None],
                Some(r#"{"path":"a"}"#),
            ),
            (
                "see_entity_condition",
                false,
                [shot, None, None],
                Some(r#"{"path":"b"}"#),
            ),
            ("create_entity", false, [shot, None, None], None),
            (
                "create_entity_condition",
                false,
                [shot, None, None],
                Some(r#"{"path":"a"}"#),
            ),
            ("update_field", false, [shot, None, None], None),
            ("update_field", true, [shot, Some("code"), None], None),
            (
                "update_field",
                false,
                [shot, Some("sg_status_list"), Some("fin")],
                None,
            ),
            (
                "update_field_condition",
                true,
                [shot, None, None],
                Some(r#"{"path":"c"}"#),
            ),
            ("retire_entity", true, [None, None, None], None),
        ]);
        let actions = entity_actions(&role, "Shot");
        assert_eq!(
            actions["read"],
            json!({"access": "conditional", "condition": {
                "logical_operator": "and", "conditions": [{"path": "a"}, {"path": "b"}],
            }})
        );
        assert_eq!(actions["create"], json!({"access": "denied"}));
        assert_eq!(
            actions["update"],
            json!({
                "access": "conditional", "condition": {"path": "c"},
                "field_exceptions": {"allow": ["code"], "deny": []},
                "value_exceptions": {"sg_status_list": {"allow": [], "deny": ["fin"]}},
            })
        );
        assert_eq!(actions["delete"], json!({"access": "allowed"}));
        assert_eq!(
            entity_actions(&role, "Asset")["read"],
            json!({"access": "allowed"})
        );
    }

    /// Write a role's last change as an API datetime.
    #[test]
    fn roles_report_iso_times() {
        let role = json!({"set_id": 5, "code": "admin", "updated_at": "2026-12-11 23:02:35 UTC"});
        assert_eq!(
            describe(&role, "HumanUser")["updated_at"],
            "2026-12-11T23:02:35Z"
        );
    }
}
