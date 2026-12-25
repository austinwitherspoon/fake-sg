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
//! created through the web endpoints, use another role's layout. Entity
//! display names follow the `display_name_<entity>` site preferences, and the
//! entity list is sorted by them, as the source's is.

use serde_json::{Map, Value, json};

use crate::{
    preferences::SitePreferences,
    schema::{Entity, Field, FieldType, Schema},
};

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
/// `preferences` supply the entity display names.
pub(super) fn refresh(
    rest: &mut Map<String, Value>,
    roles: &Map<String, Value>,
    preferences: &SitePreferences,
) {
    for section in SECTIONS {
        let Some(Value::Object(old)) = rest.get(section) else {
            continue;
        };
        let mut rebuilt = Map::new();
        for (code, role) in roles {
            let Some(template) = old.get(code).or_else(|| old.values().next()) else {
                continue;
            };
            rebuilt.insert(code.clone(), rebuild(section, template, role, preferences));
        }
        rest.insert(section.to_owned(), Value::Object(rebuilt));
    }
}

/// Rebuild one role's entry in a summary section from a layout `template`.
fn rebuild(section: &str, template: &Value, role: &Value, preferences: &SitePreferences) -> Value {
    match section {
        "entity_permissions" => {
            let mut entries: Vec<Map<String, Value>> = template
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
                    if let Some(name) = preferences.entity_display_name(&entity) {
                        entry.insert("display_name".to_owned(), json!(name));
                    }
                    entry.insert("permissions".to_owned(), entity_summary(role, &entity));
                    entry
                })
                .collect();
            entries.sort_by(|left, right| {
                let name = |entry: &Map<String, Value>| {
                    entry
                        .get("display_name")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned()
                };
                name(left).cmp(&name(right))
            });
            Value::Array(entries.into_iter().map(Value::Object).collect())
        }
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
        let allow = best(group(role, rule_type).iter(), entity, None).is_some_and(allows);
        summary.insert(key.to_owned(), json!(allow));
    }
    let updates = group(role, "update_field");
    let generic = updates
        .iter()
        .filter(|rule| parameter(rule, 2).is_none() && parameter(rule, 3).is_none());
    summary.insert(
        "update_field_generic".to_owned(),
        json!(best(generic, entity, None).is_some_and(allows)),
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
    let fields: Vec<&Value> = updates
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
        summary.insert(
            "update_field_generic_exceptions".to_owned(),
            exceptions(fields),
        );
    }
    Value::Object(summary)
}

/// Build one role's `/permissions/fields_data` summary from its rules.
///
/// `template` is a cloned summary (entity type to field list) giving the
/// listed entity types and fields in the source's order and each field's
/// `read_only` state. Fields deleted from the schema are dropped, display
/// names follow the schema, and fields added since the clone are inserted in
/// display-name order. Every permission value is recomputed by
/// [`field_summary`].
pub(crate) fn field_summaries(role: &Value, template: &Value, schema: &Schema) -> Value {
    let mut result = Map::new();
    for (entity, fields) in template.as_object().into_iter().flatten() {
        let mut fields: Vec<Map<String, Value>> = fields
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|field| field.as_object().cloned())
            .collect();
        let entity_schema = schema.entities.get(entity);
        if let Some(entity_schema) = entity_schema {
            add_schema_fields(&mut fields, entity_schema);
        }
        let summaries = fields
            .iter()
            .map(|field| field_summary(role, entity, field, entity_schema))
            .collect();
        result.insert(entity.clone(), Value::Array(summaries));
    }
    Value::Object(result)
}

/// Bring a cloned field list in line with the current schema.
///
/// Removes fields the schema no longer has, refreshes display names, and
/// inserts new API-visible fields before the first field whose display name
/// sorts after theirs. New fields are read-only when their official metadata
/// says they are not editable.
fn add_schema_fields(fields: &mut Vec<Map<String, Value>>, entity: &Entity) {
    let name_of = |field: &Map<String, Value>| {
        field
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned()
    };
    fields.retain(|field| entity.fields.contains_key(&name_of(field)));
    for field in fields.iter_mut() {
        if let Some(display_name) = entity
            .fields
            .get(&name_of(field))
            .and_then(|item| item.display_name.clone())
        {
            field.insert("display_name".to_owned(), json!(display_name));
        }
    }
    for (name, item) in &entity.fields {
        let listed = fields.iter().any(|field| name_of(field) == *name);
        let Some(official) = item.official_schema() else {
            continue;
        };
        if listed || item.javascript_schema().is_none() {
            continue;
        }
        let display_name = item.display_name.clone().unwrap_or_else(|| name.clone());
        let mut field = Map::new();
        field.insert("field_id".to_owned(), json!(item.display_column_id));
        field.insert("name".to_owned(), json!(name));
        field.insert("display_name".to_owned(), json!(display_name));
        let editable = official
            .pointer("/editable/value")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        if !editable {
            field.insert("update_restricted".to_owned(), json!("read_only"));
        }
        if let FieldType::StatusList(_) = item.data_type {
            field.insert("update_to".to_owned(), json!([]));
        }
        let key = display_name.to_lowercase();
        let position = fields
            .iter()
            .position(|other| {
                other
                    .get("display_name")
                    .and_then(Value::as_str)
                    .is_some_and(|other| other.to_lowercase() > key)
            })
            .unwrap_or(fields.len());
        fields.insert(position, field);
    }
}

/// Tell whether a role lets its users update a field, ignoring the field's value.
///
/// This is the source's `update` flag on the field permission page and,
/// for fields that can be edited at all, the `editable` property schema reads
/// report to the role's users. Fields whose JavaScript metadata says
/// `fundamental: "read-write"` (`fundamental`) are updatable for every role.
/// Otherwise the role's most specific `update_field` rule for clearing the
/// field (`$BLANK$`) decides when there is one, and the most specific rule
/// without a value when there isn't. Rules for other values don't count: on
/// the source, denying a field's value `fin` kept it editable, and allowing
/// only `x` under a field denial didn't make it editable.
pub(crate) fn field_updatable(role: &Value, entity: &str, field: &str, fundamental: bool) -> bool {
    if fundamental {
        return true;
    }
    let updates = group(role, "update_field");
    let blank = best(
        updates
            .iter()
            .filter(|rule| parameter(rule, 2) == Some(field) && parameter(rule, 3) == Some(BLANK)),
        entity,
        Some(field),
    );
    let generic = || {
        best(
            updates.iter().filter(|rule| parameter(rule, 3).is_none()),
            entity,
            Some(field),
        )
    };
    blank.or_else(generic).is_some_and(allows)
}

/// The rule value that stands for clearing a field.
const BLANK: &str = "$BLANK$";

/// Summarize a role's rules for one field, as the source's field permission page does.
///
/// `template` supplies the field's ID, name, display name, `read_only` state,
/// and (for status fields without schema values) its status lists. `see` comes
/// from the most specific field rule and `update` from [`field_updatable`],
/// using the schema's JavaScript metadata when there is any. A hidden entity type marks both as
/// `entity_type_not_visible`. Conditions mark other fields `special_rules`
/// and status fields `custom_status_rules`, and status transition conditions
/// narrow the `update_to` / `update_from` lists.
fn field_summary(
    role: &Value,
    entity: &str,
    template: &Map<String, Value>,
    entity_schema: Option<&Entity>,
) -> Value {
    let name = template
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let mut summary = Map::new();
    for key in ["field_id", "name", "display_name"] {
        summary.insert(
            key.to_owned(),
            template.get(key).cloned().unwrap_or(Value::Null),
        );
    }
    let entity_visible = best(group(role, "see_entity").iter(), entity, None).is_some_and(allows);
    let see = best(group(role, "see_field").iter(), entity, Some(name)).is_some_and(allows);
    summary.insert("see".to_owned(), json!(see));
    if !entity_visible {
        summary.insert(
            "see_restricted".to_owned(),
            json!("entity_type_not_visible"),
        );
    }

    let updates = group(role, "update_field");
    let generic = best(
        updates.iter().filter(|rule| parameter(rule, 3).is_none()),
        entity,
        Some(name),
    );
    let values: Vec<&Value> = updates
        .iter()
        .filter(|rule| {
            parameter(rule, 1).is_none_or(|kind| kind == entity)
                && parameter(rule, 2) == Some(name)
                && parameter(rule, 3).is_some()
        })
        .collect();
    let conditions: Vec<&Value> = group(role, "update_field_condition")
        .iter()
        .filter(|rule| {
            parameter(rule, 1) == Some(entity)
                && parameter(rule, 2).is_none_or(|field| field == name)
        })
        .collect();
    let (transitions, conditions): (Vec<&Value>, Vec<&Value>) = conditions
        .into_iter()
        .filter(|rule| !system_update_denial(rule))
        .partition(|rule| parameter(rule, 3).is_some() && parameter(rule, 2) == Some(name));
    let read_only = template.get("update_restricted").and_then(Value::as_str) == Some("read_only");
    let fundamental = crate::schema::fundamentally_writable(
        entity_schema
            .and_then(|item| item.fields.get(name))
            .and_then(Field::javascript_schema),
    );
    let update = !read_only && field_updatable(role, entity, name, fundamental);

    let status = entity_schema
        .and_then(|item| item.fields.get(name))
        .map_or(template.contains_key("update_to"), |item| {
            matches!(item.data_type, FieldType::StatusList(_))
        });
    if status {
        let (to, from) = if !update && (!conditions.is_empty() || !entity_visible) {
            (Vec::new(), Vec::new())
        } else {
            status_lists(template, entity_schema, name, &transitions)
        };
        summary.insert("update_to".to_owned(), Value::Array(to));
        summary.insert("update_from".to_owned(), Value::Array(from));
    }
    summary.insert("update".to_owned(), json!(update));
    let restricted = if read_only {
        Some("read_only")
    } else if !entity_visible {
        Some("entity_type_not_visible")
    } else if status {
        let explicit_denial =
            generic.is_some_and(|rule| !allows(rule) && parameter(rule, 2) == Some(name));
        (!conditions.is_empty() && explicit_denial).then_some("special_rules")
    } else {
        (!conditions.is_empty() || !values.is_empty()).then_some("special_rules")
    };
    if let Some(restricted) = restricted {
        summary.insert("update_restricted".to_owned(), json!(restricted));
    }
    if !values.is_empty() && !read_only {
        summary.insert("update_exceptions".to_owned(), exceptions(values));
    }
    if status && !conditions.is_empty() {
        summary.insert("custom_status_rules".to_owned(), json!(true));
    }
    Value::Object(summary)
}

/// Tell whether a condition is the hidden rule the source adds for status transitions.
pub(super) fn system_update_denial(rule: &Value) -> bool {
    rule.get("retrieve_value")
        .and_then(Value::as_str)
        .and_then(|value| serde_json::from_str::<Value>(value).ok())
        .and_then(|value| value.get("system_field_update_deny_rule").cloned())
        == Some(json!(true))
}

/// Build a status field's `update_to` and `update_from` lists.
///
/// `update_from` is every valid status followed by null, and `update_to` the
/// same list rotated by one, as the source lists them. Transition conditions
/// limit `update_to` to their target values and `update_from` to the values
/// their conditions accept. Without schema values the template's lists are used.
fn status_lists(
    template: &Map<String, Value>,
    entity_schema: Option<&Entity>,
    name: &str,
    transitions: &[&Value],
) -> (Vec<Value>, Vec<Value>) {
    let valid = entity_schema
        .and_then(|item| item.fields.get(name))
        .and_then(|item| match &item.data_type {
            FieldType::StatusList(metadata) => metadata.valid_values().ok().flatten(),
            _ => None,
        });
    let Some(valid) = valid else {
        let list = |key: &str| {
            template
                .get(key)
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default()
        };
        return (list("update_to"), list("update_from"));
    };
    let mut from: Vec<Value> = valid.iter().map(|value| json!(value)).collect();
    from.push(Value::Null);
    let mut to = from.clone();
    to.rotate_left(1);
    if transitions.is_empty() {
        return (to, from);
    }
    let targets: Vec<&str> = transitions
        .iter()
        .filter_map(|rule| parameter(rule, 3))
        .collect();
    let mut sources = Vec::new();
    for rule in transitions {
        if let Some(condition) = rule
            .get("retrieve_value")
            .and_then(Value::as_str)
            .and_then(|value| serde_json::from_str::<Value>(value).ok())
        {
            condition_values(&condition, name, &mut sources);
        }
    }
    to.retain(|value| value.as_str().is_some_and(|value| targets.contains(&value)));
    from.retain(|value| sources.contains(value));
    (to, from)
}

/// Collect the values a condition tree compares `field` with.
fn condition_values(condition: &Value, field: &str, values: &mut Vec<Value>) {
    if let Some(conditions) = condition.get("conditions").and_then(Value::as_array) {
        for condition in conditions {
            condition_values(condition, field, values);
        }
    } else if condition.get("path").and_then(Value::as_str) == Some(field) {
        values.extend(
            condition
                .get("values")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .cloned(),
        );
    }
}

/// List field rules as the source's `{"allow": [...], "deny": [...]}` exceptions.
///
/// Each rule is named `field`, or `field (value)` with `$BLANK$` shown as
/// `blank`, in rule ID order.
fn exceptions(mut rules: Vec<&Value>) -> Value {
    rules.sort_by_key(|rule| rule.get("id").and_then(Value::as_i64));
    let (mut allowed, mut denied) = (Vec::new(), Vec::new());
    for rule in rules {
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
    json!({"allow": allowed, "deny": denied})
}

/// Return a role's rules of one type, in stored order, or none.
pub(super) fn group<'a>(role: &'a Value, rule_type: &str) -> &'a [Value] {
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
pub(super) fn parameter(rule: &Value, index: usize) -> Option<&str> {
    rule.get(format!("parameter_{index}"))
        .and_then(Value::as_str)
}

/// Tell whether a rule allows its action.
pub(super) fn allows(rule: &Value) -> bool {
    rule.get("allow").and_then(Value::as_bool).unwrap_or(false)
}

/// Tell whether a role's site-wide rule of `rule_type` (no parameters) allows it.
fn global_allow(role: &Value, rule_type: &str) -> bool {
    group(role, rule_type)
        .iter()
        .find(|rule| parameter(rule, 1).is_none())
        .is_some_and(allows)
}

/// Pick the most specific rule for `entity` and, when given, `field`.
///
/// A rule naming the entity type beats a wildcard, and then one naming the
/// field beats one for every field. Among equally specific rules the first
/// in stored order wins; stored order puts denials before allowances for the
/// same parameters. Without `field`, `parameter_2` is ignored.
pub(super) fn best<'a>(
    rules: impl Iterator<Item = &'a Value>,
    entity: &str,
    field: Option<&str>,
) -> Option<&'a Value> {
    let mut found: Option<(u8, &Value)> = None;
    for rule in rules {
        let mut rank = match parameter(rule, 1) {
            None => 0,
            Some(kind) if kind == entity => 2,
            Some(_) => continue,
        };
        if let Some(field) = field {
            match parameter(rule, 2) {
                None => {}
                Some(name) if name == field => rank += 1,
                Some(_) => continue,
            }
        }
        if found.is_none_or(|(best, _)| rank > best) {
            found = Some((rank, rule));
        }
    }
    found.map(|(_, rule)| rule)
}

#[cfg(test)]
mod tests {
    //! Check summary rules observed on the source that the HTTP fixtures can't reach.

    use super::*;

    /// A role whose only rules are the given groups.
    fn role(groups: Value) -> Value {
        json!({"set_id": 1, "code": "role", "display_name": "Role", "rule_groups": groups})
    }

    /// Summarize one field from a template, without schema metadata.
    fn summarize(role: &Value, entity: &str, template: Value) -> Value {
        field_summary(role, entity, template.as_object().expect("template"), None)
    }

    /// Fields marked `fundamental: "read-write"` are updatable even without an update rule.
    #[test]
    fn per_user_fields_are_always_updatable() {
        let role = role(json!([
            {"rule_type": "see_entity", "rules": [{"id": 1, "allow": true, "parameter_1": null}]},
        ]));
        let field = |javascript: Value| Field {
            display_column_id: None,
            data_type: FieldType::new(
                "checkbox",
                crate::schema::Metadata::new(None, Some(javascript), None),
            )
            .unwrap(),
            display_name: None,
            description: None,
            storage: crate::schema::FieldStorage::None,
        };
        let mut entity = Entity::default();
        entity.fields.insert(
            "current_user_favorite".to_owned(),
            field(json!({"fundamental": "read-write"})),
        );
        entity
            .fields
            .insert("archived".to_owned(), field(json!({"fundamental": "read"})));
        let summary = |name: &str| {
            let template = json!({"field_id": 1, "name": name});
            field_summary(
                &role,
                "Project",
                template.as_object().unwrap(),
                Some(&entity),
            )
        };
        assert_eq!(summary("current_user_favorite")["update"], json!(true));
        assert_eq!(summary("archived")["update"], json!(false));
    }

    /// Only a field's `$BLANK$` rule or its value-free rules decide whether it is updatable.
    ///
    /// Matches the source's field permission page and `editable` schema
    /// property for each rule combination recorded on a reference site.
    #[test]
    fn blank_rules_override_generic_rules() {
        let rule = |id: i64, allow: bool, field: Option<&str>, value: Option<&str>| {
            json!({"id": id, "allow": allow, "parameter_1": "Asset",
                   "parameter_2": field, "parameter_3": value})
        };
        let updatable = |rules: Vec<Value>, field: &str| {
            let role = role(json!([{"rule_type": "update_field", "rules": rules}]));
            field_updatable(&role, "Asset", field, false)
        };
        let wildcard = json!({"id": 0, "allow": true, "parameter_1": null});
        // A denial for another value keeps the field updatable.
        assert!(updatable(
            vec![rule(1, false, Some("code"), Some("x")), wildcard.clone()],
            "code"
        ));
        // A denial for clearing it does not.
        assert!(!updatable(
            vec![
                rule(1, false, Some("code"), Some("$BLANK$")),
                wildcard.clone()
            ],
            "code"
        ));
        // Allowing one value under a field denial isn't enough.
        assert!(!updatable(
            vec![
                rule(1, true, Some("code"), Some("x")),
                rule(2, false, Some("code"), None)
            ],
            "code"
        ));
        // Allowing a blank value overrides field and entity denials.
        assert!(updatable(
            vec![
                rule(1, true, Some("code"), Some("$BLANK$")),
                rule(2, false, Some("code"), None)
            ],
            "code"
        ));
        assert!(updatable(
            vec![
                rule(1, true, Some("shots"), Some("$BLANK$")),
                rule(2, false, None, None)
            ],
            "shots"
        ));
        assert!(!updatable(vec![rule(2, false, None, None)], "shots"));
        // No rule at all denies.
        assert!(!updatable(vec![], "code"));
    }

    /// Specific rules win, a value denial clears `update`, and ties keep the first rule.
    #[test]
    fn field_rules_follow_specificity() {
        let role = role(json!([
            {"rule_type": "see_entity", "rules": [{"id": 1, "allow": true, "parameter_1": null}]},
            {"rule_type": "see_field", "rules": [
                {"id": 2, "allow": false, "parameter_1": "Asset", "parameter_2": "code"},
                {"id": 3, "allow": true, "parameter_1": "Asset", "parameter_2": "code"},
                {"id": 4, "allow": true, "parameter_1": null, "parameter_2": null},
            ]},
            {"rule_type": "update_field", "rules": [
                {"id": 5, "allow": true, "parameter_1": "Asset", "parameter_2": null},
                {"id": 7, "allow": true, "parameter_1": "Asset", "parameter_2": "code",
                 "parameter_3": "x"},
                {"id": 6, "allow": false, "parameter_1": "Asset", "parameter_2": "code",
                 "parameter_3": "$BLANK$"},
            ]},
        ]));
        let summary = summarize(&role, "Asset", json!({"field_id": 1, "name": "code"}));
        assert_eq!(
            summary,
            json!({
                "field_id": 1, "name": "code", "display_name": null, "see": false,
                "update": false, "update_restricted": "special_rules",
                "update_exceptions": {"allow": ["code (x)"], "deny": ["code (blank)"]},
            })
        );
        let other = summarize(
            &role,
            "Asset",
            json!({"field_id": 2, "name": "description"}),
        );
        assert_eq!(other["see"], json!(true));
        assert_eq!(other["update"], json!(true));
    }

    /// Status fields without schema values keep the cloned lists unless conditions hide them.
    #[test]
    fn status_lists_without_schema_use_the_template() {
        let template = json!({
            "field_id": 1, "name": "sg_status_list",
            "update_to": ["b", null, "a"], "update_from": ["a", "b", null],
        });
        let allowed = role(json!([
            {"rule_type": "see_entity", "rules": [{"id": 1, "allow": true, "parameter_1": null}]},
            {"rule_type": "update_field", "rules": [{"id": 2, "allow": true, "parameter_1": null}]},
        ]));
        let summary = summarize(&allowed, "Shot", template.clone());
        assert_eq!(summary["update_to"], json!(["b", null, "a"]));
        assert_eq!(summary["update_from"], json!(["a", "b", null]));
        let conditional = role(json!([
            {"rule_type": "see_entity", "rules": [{"id": 1, "allow": true, "parameter_1": null}]},
            {"rule_type": "update_field", "rules": [
                {"id": 2, "allow": false, "parameter_1": "Shot", "parameter_2": "sg_status_list"},
            ]},
            {"rule_type": "update_field_condition", "rules": [
                {"id": 3, "allow": false, "parameter_1": "Shot", "retrieve_value": "{}"},
            ]},
        ]));
        let summary = summarize(&conditional, "Shot", template);
        assert_eq!(
            summary,
            json!({
                "field_id": 1, "name": "sg_status_list", "display_name": null, "see": false,
                "update_to": [], "update_from": [], "update": false,
                "update_restricted": "special_rules", "custom_status_rules": true,
            })
        );
    }
}
