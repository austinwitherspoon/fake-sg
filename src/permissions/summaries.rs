//! Recompute the permission page's per-role summaries from the stored rules.
//!
//! `/permissions/data/{type}` lists, next to each role's raw rules, summaries
//! the web app shows as checkboxes: entity permissions, advanced and app
//! permissions, and admin menu items. The source server builds them from the
//! rules, so a fake-sg edit to a rule must change them too.
//!
//! The summaries' layout (which entity types, apps, and advanced rule types are
//! listed, with their display names) is a catalog fixed by the source server
//! and its site preferences, not by the rules. A clone keeps that layout from
//! the source's response, and these functions only recompute every value from
//! the role's current rules. Roles without a cloned summary, such as roles
//! created through the web endpoints, use another role's layout.

use serde_json::{Map, Value, json};

/// Summary sections keyed by role code, rebuilt for every active role.
const SECTIONS: [&str; 5] = [
    "entity_permissions",
    "connected_workflow_permissions",
    "app_permissions",
    "advanced_permissions",
    "advanced_admin_menu_items",
];

/// Rebuild the summary sections in `rest` for the active `roles`, keyed by code.
///
/// Sections missing from `rest` stay missing. Summaries of roles that no
/// longer exist are dropped, and every remaining value is recomputed.
pub(super) fn refresh(rest: &mut Map<String, Value>, roles: &Map<String, Value>) {
    for section in SECTIONS {
        let Some(Value::Object(old)) = rest.get(section) else {
            continue;
        };
        let mut rebuilt = Map::new();
        for (code, role) in roles {
            let Some(template) = old.get(code).or_else(|| old.values().next()) else {
                continue;
            };
            rebuilt.insert(code.clone(), rebuild(section, template, role));
        }
        rest.insert(section.to_owned(), Value::Object(rebuilt));
    }
}

/// Rebuild one role's entry in a summary section from a layout `template`.
fn rebuild(section: &str, template: &Value, role: &Value) -> Value {
    match section {
        "entity_permissions" => Value::Array(
            template
                .as_array()
                .into_iter()
                .flatten()
                .map(|entry| {
                    let mut entry = entry.as_object().cloned().unwrap_or_default();
                    let entity = entry
                        .get("entity_type")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned();
                    entry.insert("permissions".to_owned(), entity_summary(role, &entity));
                    Value::Object(entry)
                })
                .collect(),
        ),
        "advanced_admin_menu_items" => {
            let mut rules: Vec<&Value> = group(role, "see_admin_settings").iter().collect();
            rules.sort_by_key(|rule| rule.get("id").and_then(Value::as_i64));
            Value::Array(
                rules
                    .into_iter()
                    .map(|rule| json!({"setting_code": parameter(rule, 1), "allow": allows(rule)}))
                    .collect(),
            )
        }
        "app_permissions" => Value::Object(
            template
                .as_object()
                .into_iter()
                .flatten()
                .map(|(app, entry)| (app.clone(), refresh_entry(entry, role)))
                .collect(),
        ),
        _ => refresh_entry(template, role),
    }
}

/// Refresh a role summary object: its role identity and every known value inside it.
fn refresh_entry(template: &Value, role: &Value) -> Value {
    let mut entry = identity(role);
    for (key, value) in template.as_object().into_iter().flatten() {
        if entry.contains_key(key) {
            continue;
        }
        let value = match key.as_str() {
            "permissions" => Value::Array(
                value
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|item| {
                        let mut item = item.clone();
                        let rule_type = item
                            .get("rule_type")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_owned();
                        if let Some(item) = item.as_object_mut() {
                            item.insert("allow".to_owned(), json!(global_allow(role, &rule_type)));
                        }
                        item
                    })
                    .collect(),
            ),
            "see_app_permissions" => Value::Array(
                group(role, "see_app")
                    .iter()
                    .map(|rule| json!({"app_code": parameter(rule, 1), "allow": allows(rule)}))
                    .collect(),
            ),
            "phase_permissions" => entity_summary(role, "Phase"),
            "booking_permissions" => entity_summary(role, "Booking"),
            _ => value.clone(),
        };
        entry.insert(key.clone(), value);
    }
    Value::Object(entry)
}

/// Start a summary object with the role's `set_id`, `code`, and `display_name`.
fn identity(role: &Value) -> Map<String, Value> {
    ["set_id", "code", "display_name"]
        .into_iter()
        .map(|key| {
            (
                key.to_owned(),
                role.get(key).cloned().unwrap_or(Value::Null),
            )
        })
        .collect()
}

/// Summarize a role's entity-level rules for one entity type, as the source does.
///
/// `see`, `create`, `retire`, and `update_field_generic` come from the most
/// specific matching rule. The `*_restricted` keys mark conditional rules, and
/// `update_field_generic_exceptions` lists field rules as `field` or
/// `field (value)`, with `$BLANK$` shown as `blank`, in rule ID order.
pub(crate) fn entity_summary(role: &Value, entity: &str) -> Value {
    let mut summary = identity(role);
    for (key, rule_type) in [
        ("see", "see_entity"),
        ("create", "create_entity"),
        ("retire", "retire_entity"),
    ] {
        let allow = best(group(role, rule_type).iter(), entity).is_some_and(allows);
        summary.insert(key.to_owned(), json!(allow));
    }
    let updates = group(role, "update_field");
    let generic = updates
        .iter()
        .filter(|rule| parameter(rule, 2).is_none() && parameter(rule, 3).is_none());
    summary.insert(
        "update_field_generic".to_owned(),
        json!(best(generic, entity).is_some_and(allows)),
    );
    let for_entity = |rule_type: &str| {
        group(role, rule_type)
            .iter()
            .any(|rule| parameter(rule, 1) == Some(entity))
    };
    if for_entity("see_entity_condition") {
        summary.insert("see_restricted".to_owned(), json!("special_rules"));
    } else if matches!(entity, "HumanUser" | "Project") {
        summary.insert("see_restricted".to_owned(), json!("not_configurable"));
    }
    if for_entity("retire_entity_condition") {
        summary.insert("retire_restricted".to_owned(), json!("special_rules"));
    }
    let mut fields: Vec<&Value> = updates
        .iter()
        .filter(|rule| {
            parameter(rule, 2).is_some() && parameter(rule, 1).is_none_or(|kind| kind == entity)
        })
        .collect();
    if for_entity("update_field_condition")
        || fields.iter().any(|rule| parameter(rule, 1).is_none())
    {
        summary.insert(
            "update_field_generic_restricted".to_owned(),
            json!("special_rules"),
        );
    }
    if !fields.is_empty() {
        fields.sort_by_key(|rule| rule.get("id").and_then(Value::as_i64));
        let (mut allowed, mut denied) = (Vec::new(), Vec::new());
        for rule in fields {
            let mut name = parameter(rule, 2).unwrap_or_default().to_owned();
            if let Some(value) = parameter(rule, 3) {
                let value = if value == "$BLANK$" { "blank" } else { value };
                name = format!("{name} ({value})");
            }
            if allows(rule) {
                allowed.push(name);
            } else {
                denied.push(name);
            }
        }
        summary.insert(
            "update_field_generic_exceptions".to_owned(),
            json!({"allow": allowed, "deny": denied}),
        );
    }
    Value::Object(summary)
}

/// Return a role's rules of one type, in stored order, or none.
fn group<'a>(role: &'a Value, rule_type: &str) -> &'a [Value] {
    role.get("rule_groups")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .find(|group| group.get("rule_type").and_then(Value::as_str) == Some(rule_type))
        .and_then(|group| group.get("rules"))
        .and_then(Value::as_array)
        .map_or(&[], Vec::as_slice)
}

/// Read a rule's `parameter_{index}` text, treating null as absent.
fn parameter(rule: &Value, index: usize) -> Option<&str> {
    rule.get(format!("parameter_{index}"))
        .and_then(Value::as_str)
}

/// Tell whether a rule allows its action.
fn allows(rule: &Value) -> bool {
    rule.get("allow").and_then(Value::as_bool).unwrap_or(false)
}

/// Tell whether a role's site-wide rule of `rule_type` (no parameters) allows it.
fn global_allow(role: &Value, rule_type: &str) -> bool {
    group(role, rule_type)
        .iter()
        .find(|rule| parameter(rule, 1).is_none())
        .is_some_and(allows)
}

/// Pick the most specific rule for `entity`: one naming it beats a wildcard.
///
/// Among equally specific rules the first in stored order wins; stored order
/// puts denials before allowances for the same parameters.
fn best<'a>(rules: impl Iterator<Item = &'a Value>, entity: &str) -> Option<&'a Value> {
    let mut found: Option<(bool, &Value)> = None;
    for rule in rules {
        let specific = match parameter(rule, 1) {
            None => false,
            Some(kind) if kind == entity => true,
            Some(_) => continue,
        };
        if found.is_none_or(|(rank, _)| specific && !rank) {
            found = Some((specific, rule));
        }
    }
    found.map(|(_, rule)| rule)
}
