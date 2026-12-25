//! Enable and disable entity types through their `use_<plural>` site preferences.
//!
//! Shotgun hides an entity type whose `use_<plural>` preference is `"no"`. Its
//! records are kept, but the API acts as if the type did not exist. Turning
//! the preference on through `/preferences/update_prefs` makes the type
//! visible, and the first time a type is enabled Shotgun creates its default
//! fields. Fields on other types that link only to the type, such as
//! `Shot.sg_scene` or a threaded type's `HumanUser.email_<plural>`
//! subscriptions, are retired while it is off and revived when it is back on,
//! and polymorphic links list it among their valid types only while it is on.
//!
//! Clones see none of a disabled type's official metadata: they have only its
//! JavaScript metadata, which lists no fields at all for a type that was never
//! enabled. So when a test enables a type without official metadata, fake-sg
//! builds it from the defaults captured from a reference site in
//! `entity_defaults.json` (written by `scripts/capture_entity_defaults.py`):
//! one template per custom category and one entry per captured built-in type.
//! Fields without captured defaults get official metadata derived from their
//! JavaScript metadata. New fields get SQLite columns and the same connection
//! routing a clone would give them.
//!
//! Disabling never removes data. Hidden fields move to
//! [`Schema::disabled_fields`], keeping their columns and catalog rows.

use std::{
    collections::{BTreeMap, BTreeSet},
    io,
    sync::LazyLock,
};

use rusqlite::Transaction;
use serde_json::{Map, Value, json};

use crate::{
    preferences::SitePreferences,
    schema::{self, DISABLED_WITH, Entity, Field, FieldStorage, FieldType, Metadata, Schema},
};

/// Field defaults captured from a reference site; see the module documentation.
static DEFAULTS: LazyLock<Value> = LazyLock::new(|| {
    serde_json::from_str(include_str!("entity_defaults.json"))
        .expect("bundled entity defaults are valid JSON")
});

/// Custom entity name prefixes and their template keys in [`DEFAULTS`].
const CATEGORIES: [(&str, &str); 3] = [
    ("CustomNonProjectEntity", "custom_non_project_entity"),
    ("CustomThreadedEntity", "custom_threaded_entity"),
    ("CustomEntity", "custom_entity"),
];

/// Update site preferences, and the schema when they turn entity types on or off.
///
/// Returns the changed schema, or `None` when it stays the same. The caller
/// commits `transaction` and then replaces the shared schema it has locked.
pub(super) fn update_preferences(
    schema: &Schema,
    transaction: &Transaction<'_>,
    updates: &[(String, String)],
) -> schema::Result<Option<Schema>> {
    let before = SitePreferences::load(transaction)?;
    SitePreferences::apply_updates_in(transaction, updates)?;
    let after = SitePreferences::load(transaction)?;
    let mut changed = schema.clone();
    for warning in apply(&mut changed, transaction, &before, &after)? {
        eprintln!("Shotgun preference update warning: {warning}");
    }
    if changed == *schema {
        return Ok(None);
    }
    changed.save_changes(schema, transaction)?;
    Ok(Some(changed))
}

/// Apply every entity type's `use_*` change between two preference states.
///
/// Disables run before enables. The caller saves the changed schema with
/// [`Schema::save_changes`] in the same transaction as the preferences.
/// Returns warnings for new fields that could not be routed.
fn apply(
    schema: &mut Schema,
    transaction: &Transaction<'_>,
    before: &SitePreferences,
    after: &SitePreferences,
) -> schema::Result<Vec<String>> {
    let changed: Vec<(String, bool)> = schema
        .entities
        .keys()
        .filter(|name| before.is_entity_enabled(name) != after.is_entity_enabled(name))
        .map(|name| (name.clone(), after.is_entity_enabled(name)))
        .collect();
    let mut warnings = Vec::new();
    for (name, _) in changed.iter().filter(|(_, enabled)| !enabled) {
        disable(schema, name);
    }
    for (name, _) in changed.iter().filter(|(_, enabled)| *enabled) {
        warnings.extend(enable(schema, transaction, after, name)?);
    }
    Ok(warnings)
}

/// Make one entity type visible, creating its default fields the first time.
fn enable(
    schema: &mut Schema,
    transaction: &Transaction<'_>,
    prefs: &SitePreferences,
    entity_type: &str,
) -> schema::Result<Vec<String>> {
    let template = template(schema, entity_type);
    let mut added = BTreeSet::new();
    if schema.entities[entity_type].official_schema.is_none() {
        added.extend(materialize(
            schema,
            transaction,
            prefs,
            entity_type,
            template.as_ref(),
        )?);
    }
    restore_hidden_fields(schema, entity_type);
    for other in template
        .as_ref()
        .and_then(|template| template.get("other_fields"))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        if let Some(key) = add_other_field(schema, transaction, other)? {
            added.insert(key);
        }
    }
    set_javascript_enabled(schema, entity_type, true);
    update_valid_types(schema, entity_type, true);
    let mut warnings = Vec::new();
    if !added.is_empty() {
        warnings = crate::schema_clone::connections::route_added_fields(schema, &added)?;
    }
    drop_stale_synthetic_routes(schema, entity_type)?;
    Ok(warnings)
}

/// Stop routing a type's reverse fields through connections a clone invented.
///
/// A clone made while a type was disabled cannot see links such as
/// `Shot.sg_scene`, so it gives `Scene.shots` its own synthetic connection.
/// Once enabling reveals the single-entity link, the field is that link's
/// reverse lookup instead; the unused synthetic connection is left in place.
fn drop_stale_synthetic_routes(schema: &mut Schema, entity_type: &str) -> schema::Result<()> {
    let mut stale = Vec::new();
    for (name, field) in &schema.entities[entity_type].fields {
        let Some(join) = field
            .inferred_schema()
            .and_then(|inferred| inferred.get("through_join_entity_type"))
            .and_then(Value::as_str)
        else {
            continue;
        };
        let synthetic = schema
            .entities
            .get(join)
            .and_then(|join| join.inferred_schema.as_ref())
            .is_some_and(|inferred| inferred.get("fake_sg_synthetic").is_some());
        if synthetic
            && crate::schema_clone::connections::single_reverse_route(schema, entity_type, name)?
                .is_some()
        {
            stale.push(name.clone());
        }
    }
    let entity = schema
        .entities
        .get_mut(entity_type)
        .expect("caller checked");
    for name in stale {
        if let Some(field) = entity.fields.get_mut(&name) {
            field.data_type.metadata_mut().inferred = None;
        }
    }
    Ok(())
}

/// Hide one entity type, and the fields that link only to it, without removing data.
fn disable(schema: &mut Schema, entity_type: &str) {
    set_javascript_enabled(schema, entity_type, false);
    let mut dependent: BTreeSet<(String, String)> = BTreeSet::new();
    for (owner, entity) in &schema.entities {
        if owner == entity_type || is_connection(owner, entity) {
            continue;
        }
        for (name, field) in &entity.fields {
            if matches!(
                field.data_type,
                FieldType::Entity(_) | FieldType::MultiEntity(_)
            ) && official_valid_types(field).is_some_and(|types| types == [entity_type])
            {
                dependent.insert((owner.clone(), name.clone()));
            }
        }
    }
    if let Some(template) = template(schema, entity_type) {
        for other in template
            .get("other_fields")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            if let (Some(owner), Some(name)) = (
                other.get("entity_type").and_then(Value::as_str),
                other.get("name").and_then(Value::as_str),
            ) && schema
                .entities
                .get(owner)
                .is_some_and(|entity| entity.fields.contains_key(name))
            {
                dependent.insert((owner.to_owned(), name.to_owned()));
            }
        }
    }
    for (owner, name) in dependent {
        let Some(mut field) = schema
            .entities
            .get_mut(&owner)
            .and_then(|entity| entity.fields.remove(&name))
        else {
            continue;
        };
        let mut inferred = field
            .inferred_schema()
            .cloned()
            .unwrap_or_else(|| json!({}));
        inferred[DISABLED_WITH] = json!(entity_type);
        field.set_inferred_schema(inferred);
        schema
            .disabled_fields
            .entry(owner)
            .or_default()
            .insert(name, field);
    }
    update_valid_types(schema, entity_type, false);
}

/// Revive the fields hidden when `entity_type` was disabled.
fn restore_hidden_fields(schema: &mut Schema, entity_type: &str) {
    for (owner, fields) in &mut schema.disabled_fields {
        let names: Vec<String> = fields
            .iter()
            .filter(|(_, field)| {
                field
                    .inferred_schema()
                    .and_then(|inferred| inferred.get(DISABLED_WITH))
                    .is_some_and(|value| value == entity_type)
            })
            .map(|(name, _)| name.clone())
            .collect();
        for name in names {
            let mut field = fields.remove(&name).expect("name was just listed");
            let metadata = field.data_type.metadata_mut();
            if let Some(Value::Object(inferred)) = &mut metadata.inferred {
                inferred.remove(DISABLED_WITH);
                if inferred.is_empty() {
                    metadata.inferred = None;
                }
            }
            if let Some(entity) = schema.entities.get_mut(owner) {
                entity.fields.insert(name, field);
            }
        }
    }
    schema
        .disabled_fields
        .retain(|_, fields| !fields.is_empty());
}

/// Set the `enabled` flag that the web app's JavaScript schema reports for a type.
fn set_javascript_enabled(schema: &mut Schema, entity_type: &str, enabled: bool) {
    if let Some(Value::Object(javascript)) = schema
        .entities
        .get_mut(entity_type)
        .and_then(|entity| entity.javascript_schema.as_mut())
    {
        javascript.insert("enabled".to_owned(), json!(enabled));
    }
}

/// Add or remove `entity_type` in the official valid types of polymorphic links.
///
/// Shotgun lists a link field's JavaScript `allowed_entity_types` minus the
/// disabled types, so of the fields with such a list only those naming the type
/// change. Links to any type, such as `Reply.entity`, list every enabled type
/// alphabetically.
fn update_valid_types(schema: &mut Schema, entity_type: &str, enabled: bool) {
    let visible: BTreeSet<String> = schema
        .entities
        .iter()
        .filter(|(name, entity)| {
            entity.official_schema.is_some() && (enabled || name.as_str() != entity_type)
        })
        .map(|(name, _)| name.clone())
        .collect();
    for entity in schema.entities.values_mut() {
        for field in entity.fields.values_mut() {
            let Some(allowed) = field
                .javascript_schema()
                .and_then(|javascript| javascript.get("allowed_entity_types"))
                .filter(|allowed| {
                    allowed.is_null()
                        || allowed
                            .as_array()
                            .is_some_and(|allowed| allowed.iter().any(|item| item == entity_type))
                })
                .cloned()
            else {
                continue;
            };
            let Some(Value::Array(types)) = field
                .data_type
                .metadata_mut()
                .official
                .as_mut()
                .and_then(|official| official.pointer_mut("/properties/valid_types/value"))
            else {
                continue;
            };
            let present = types.iter().any(|item| item == entity_type);
            let Value::Array(allowed) = allowed else {
                if enabled && !present && !types.is_empty() {
                    let position =
                        types.partition_point(|item| item.as_str().unwrap_or("") < entity_type);
                    types.insert(position, json!(entity_type));
                } else if !enabled {
                    types.retain(|item| item != entity_type);
                }
                continue;
            };
            if enabled && !present {
                // Keep the JavaScript list's order for the types already shown.
                let shown: BTreeSet<String> = types
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect();
                *types = allowed
                    .iter()
                    .filter_map(Value::as_str)
                    .filter(|name| {
                        *name == entity_type || (shown.contains(*name) && visible.contains(*name))
                    })
                    .map(|name| json!(name))
                    .collect();
            } else if !enabled && present {
                types.retain(|item| item != entity_type);
            }
        }
    }
}

/// Return a link field's official valid types.
fn official_valid_types(field: &Field) -> Option<Vec<&str>> {
    field
        .official_schema()?
        .pointer("/properties/valid_types/value")?
        .as_array()?
        .iter()
        .map(Value::as_str)
        .collect()
}

/// Tell whether an entity type is a connection between two others.
///
/// Connection endpoints keep linking to a disabled type; Shotgun hides only
/// the links on regular types.
fn is_connection(name: &str, entity: &Entity) -> bool {
    name.ends_with("Connection")
        || entity.inferred_schema.as_ref().is_some_and(|inferred| {
            inferred.get("fake_sg_synthetic").is_some()
                || inferred.get("fake_sg_inferred").is_some()
        })
}

/// Return the captured defaults for one type, with its names filled in.
///
/// Custom types use their category's template; built-in types use their own
/// entry when one was captured.
fn template(schema: &Schema, entity_type: &str) -> Option<Value> {
    for (prefix, key) in CATEGORIES {
        if entity_type
            .strip_prefix(prefix)
            .is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|byte| byte.is_ascii_digit()))
        {
            let template = DEFAULTS.get("categories")?.get(key)?;
            return Some(fill(template, &names(schema, entity_type)));
        }
    }
    DEFAULTS.get("builtin")?.get(entity_type).cloned()
}

/// Map a custom template's placeholders to one type's names.
fn names(schema: &Schema, entity_type: &str) -> Vec<(String, String)> {
    let javascript = schema
        .entities
        .get(entity_type)
        .and_then(|entity| entity.javascript_schema.as_ref());
    let get = |key: &str| {
        javascript
            .and_then(|javascript| javascript.get(key))
            .and_then(Value::as_str)
            .map(str::to_owned)
    };
    let singular = get("name_underscored").unwrap_or_else(|| snake_case(entity_type));
    vec![
        ("{entity_type}".to_owned(), entity_type.to_owned()),
        (
            "{display_name}".to_owned(),
            get("display_name").unwrap_or_else(|| entity_type.to_owned()),
        ),
        (
            "{plural}".to_owned(),
            get("name_pluralized_underscored").unwrap_or_else(|| format!("{singular}s")),
        ),
        ("{singular}".to_owned(), singular),
    ]
}

/// Convert a PascalCase type name to its snake_case form (`CustomEntity01` to `custom_entity01`).
fn snake_case(name: &str) -> String {
    let mut out = String::with_capacity(name.len() + 4);
    for (index, character) in name.chars().enumerate() {
        if character.is_ascii_uppercase() {
            if index > 0 {
                out.push('_');
            }
            out.push(character.to_ascii_lowercase());
        } else {
            out.push(character);
        }
    }
    out
}

/// Replace placeholders throughout a JSON value, including object keys.
fn fill(value: &Value, pairs: &[(String, String)]) -> Value {
    match value {
        Value::String(text) => {
            let mut text = text.clone();
            for (placeholder, replacement) in pairs {
                text = text.replace(placeholder.as_str(), replacement);
            }
            Value::String(text)
        }
        Value::Array(items) => Value::Array(items.iter().map(|item| fill(item, pairs)).collect()),
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(key, item)| {
                    let Value::String(key) = fill(&Value::String(key.clone()), pairs) else {
                        unreachable!("filling a string returns a string")
                    };
                    (key, fill(item, pairs))
                })
                .collect(),
        ),
        other => other.clone(),
    }
}

/// Give an entity type official metadata and its default fields.
///
/// Fields the clone already has keep their storage; template fields it lacks
/// are created. Returns the multi-entity fields that need routing.
fn materialize(
    schema: &mut Schema,
    transaction: &Transaction<'_>,
    prefs: &SitePreferences,
    entity_type: &str,
    template: Option<&Value>,
) -> schema::Result<BTreeSet<(String, String)>> {
    let display_name = names(schema, entity_type)[1].1.clone();
    let mut added = BTreeSet::new();
    let mut order = Vec::new();
    let template_fields: Vec<&Value> = template
        .and_then(|template| template.get("fields"))
        .and_then(Value::as_array)
        .map(|fields| fields.iter().collect())
        .unwrap_or_default();
    {
        let entity = schema
            .entities
            .get_mut(entity_type)
            .expect("caller checked");
        entity.official_schema = Some(json!({
            "name": {"editable": false, "value": display_name},
            "visible": {"editable": false, "value": true},
        }));
        if let Some(Value::Object(defaults)) =
            template.and_then(|template| template.get("entity_javascript"))
        {
            let javascript = entity.javascript_schema.get_or_insert_with(|| json!({}));
            if let Value::Object(javascript) = javascript {
                for (key, value) in defaults {
                    javascript.insert(key.clone(), value.clone());
                }
            }
        }
    }
    let mut used = used_columns(schema, entity_type)?;
    for template_field in &template_fields {
        let Some(name) = template_field.get("name").and_then(Value::as_str) else {
            continue;
        };
        order.push(name.to_owned());
        let official = template_field
            .get("official")
            .filter(|value| !value.is_null())
            .cloned();
        let javascript = template_field
            .get("javascript")
            .filter(|value| !value.is_null())
            .cloned();
        let entity = schema
            .entities
            .get_mut(entity_type)
            .expect("caller checked");
        if let Some(existing) = entity.fields.get_mut(name) {
            let metadata = existing.data_type.metadata_mut();
            metadata.official = official;
            // The captured metadata names links the clone could not see,
            // such as `Scene.shots` reversing `Shot.sg_scene`; keep the
            // clone's display column ID.
            if let Some(Value::Object(mut captured)) = javascript {
                if let Some(id) = metadata.javascript.as_ref().and_then(|old| old.get("id")) {
                    captured.insert("id".to_owned(), id.clone());
                }
                metadata.javascript = Some(Value::Object(captured));
            }
            if let Some(label) = metadata
                .official
                .as_ref()
                .and_then(|official| official.pointer("/name/value"))
                .and_then(Value::as_str)
            {
                existing.display_name = Some(label.to_owned());
            }
        } else {
            let field = new_field(
                transaction,
                entity_type,
                name,
                official,
                javascript,
                &mut used,
            )?;
            if matches!(field.data_type, FieldType::MultiEntity(_)) {
                added.insert((entity_type.to_owned(), name.to_owned()));
            }
            entity.fields.insert(name.to_owned(), field);
        }
    }
    // Fields the clone has without captured defaults, such as a built-in type's
    // site-specific fields, get official metadata derived from JavaScript.
    let in_template: BTreeSet<&str> = template_fields
        .iter()
        .filter_map(|field| field.get("name").and_then(Value::as_str))
        .collect();
    let visible: BTreeSet<String> = schema
        .entities
        .iter()
        .filter(|(name, entity)| entity.official_schema.is_some() && prefs.is_entity_enabled(name))
        .map(|(name, _)| name.clone())
        .collect();
    let status_names = status_names(transaction);
    let entity = schema
        .entities
        .get_mut(entity_type)
        .expect("caller checked");
    for (name, field) in &mut entity.fields {
        if in_template.contains(name.as_str())
            || field.official_schema().is_some()
            || name.starts_with("_fake_sg_")
        {
            continue;
        }
        let Some(javascript) = field.javascript_schema() else {
            continue;
        };
        let official = derive_official(entity_type, javascript, &visible, &status_names);
        field.display_name = official
            .pointer("/name/value")
            .and_then(Value::as_str)
            .map(str::to_owned);
        field.data_type.metadata_mut().official = Some(official);
    }
    fill_image_source_types(schema, entity_type);
    fill_display_column_ids(schema, entity_type);
    let previous = schema.ordered_fields(entity_type);
    order.extend(
        previous
            .into_iter()
            .filter(|name| !in_template.contains(name))
            .map(str::to_owned),
    );
    schema.field_order.insert(entity_type.to_owned(), order);
    update_sorted_field_names(schema, entity_type);
    Ok(added)
}

/// Add one captured field to another type (such as `HumanUser.email_<plural>`) if it is missing.
///
/// Returns the field's key when it is a multi-entity field that needs routing.
fn add_other_field(
    schema: &mut Schema,
    transaction: &Transaction<'_>,
    other: &Value,
) -> schema::Result<Option<(String, String)>> {
    let (Some(owner), Some(name)) = (
        other.get("entity_type").and_then(Value::as_str),
        other.get("name").and_then(Value::as_str),
    ) else {
        return Ok(None);
    };
    let Some(entity) = schema.entities.get(owner) else {
        return Ok(None);
    };
    if entity.fields.contains_key(name)
        || schema
            .disabled_fields
            .get(owner)
            .is_some_and(|fields| fields.contains_key(name))
    {
        return Ok(None);
    }
    let mut used = used_columns(schema, owner)?;
    let official = other
        .get("official")
        .filter(|value| !value.is_null())
        .cloned();
    let javascript = other
        .get("javascript")
        .filter(|value| !value.is_null())
        .cloned();
    let field = new_field(transaction, owner, name, official, javascript, &mut used)?;
    let multi = matches!(field.data_type, FieldType::MultiEntity(_));
    schema
        .entities
        .get_mut(owner)
        .expect("checked above")
        .fields
        .insert(name.to_owned(), field);
    update_sorted_field_names(schema, owner);
    Ok(multi.then(|| (owner.to_owned(), name.to_owned())))
}

/// Return the lowercase names of a table's columns, for picking new column names.
fn used_columns(schema: &Schema, entity_type: &str) -> schema::Result<BTreeSet<String>> {
    Ok(schema
        .table_columns(entity_type)?
        .into_keys()
        .map(|column| column.to_ascii_lowercase())
        .collect())
}

/// Return `preferred`, or it with underscores appended, unused by the table's columns.
fn unique_column(preferred: &str, used: &mut BTreeSet<String>) -> String {
    let mut column = preferred.to_owned();
    while !used.insert(column.to_ascii_lowercase()) {
        column.push('_');
    }
    column
}

/// Build a new field from captured metadata with storage like a clone's.
///
/// It gets a newly allocated display column ID, which its JavaScript
/// metadata reports as `id`.
fn new_field(
    transaction: &Transaction<'_>,
    entity_type: &str,
    name: &str,
    official: Option<Value>,
    mut javascript: Option<Value>,
    used: &mut BTreeSet<String>,
) -> schema::Result<Field> {
    let data_type = official
        .as_ref()
        .and_then(|official| official.pointer("/data_type/value"))
        .or_else(|| {
            javascript
                .as_ref()
                .and_then(|javascript| javascript.get("data_type"))
        })
        .and_then(Value::as_str)
        .ok_or_else(|| {
            io::Error::other(format!(
                "default field {entity_type}.{name} has no data type"
            ))
        })?
        .to_owned();
    let display_column_id = super::schema_ops::display_column_id(transaction, entity_type, name)
        .map_err(|error| io::Error::other(error.to_string()))?;
    if let Some(Value::Object(javascript)) = &mut javascript {
        javascript.insert("id".to_owned(), json!(display_column_id));
    }
    let display_name = official
        .as_ref()
        .and_then(|official| official.pointer("/name/value"))
        .or_else(|| {
            javascript
                .as_ref()
                .and_then(|javascript| javascript.get("display_name"))
        })
        .and_then(Value::as_str)
        .map(str::to_owned);
    // Image fields always store the own upload, even with a thumbnail query.
    let computed = data_type != "image"
        && (matches!(
            data_type.as_str(),
            "summary" | "calculated" | "pivot_column"
        ) || javascript.as_ref().is_some_and(|javascript| {
            javascript
                .get("query")
                .is_some_and(|query| !query.is_null())
                || javascript.get("is_derived").and_then(Value::as_bool) == Some(true)
                || javascript.get("is_aggregate").and_then(Value::as_bool) == Some(true)
        }));
    let field_type = FieldType::new(&data_type, Metadata::new(official, javascript, None))?;
    let storage = if name == "id" {
        FieldStorage::Scalar("id".to_owned())
    } else if computed {
        FieldStorage::None
    } else {
        match field_type {
            FieldType::MultiEntity(_) => FieldStorage::None,
            FieldType::Entity(_) => FieldStorage::EntityRef {
                type_column: unique_column(&format!("{name}__type"), used),
                id_column: unique_column(&format!("{name}__id"), used),
            },
            _ => FieldStorage::Scalar(unique_column(name, used)),
        }
    };
    Ok(Field {
        display_column_id: Some(display_column_id),
        data_type: field_type,
        display_name,
        description: Some(String::new()),
        storage,
    })
}

/// Give `image_source_entity` the valid types other types already list.
///
/// The reference lists every enabled type with images, which depends on the
/// site, so the captured defaults leave a `{image_source_types}` placeholder.
fn fill_image_source_types(schema: &mut Schema, entity_type: &str) {
    let source = ["Asset", "Shot", "Version"]
        .iter()
        .filter_map(|name| schema.entities.get(*name))
        .chain(schema.entities.values())
        .filter_map(|entity| entity.fields.get("image_source_entity"))
        .filter_map(|field| {
            field
                .official_schema()?
                .pointer("/properties/valid_types/value")
        })
        .find(|types| types.is_array())
        .cloned()
        .unwrap_or_else(|| json!([]));
    if let Some(official) = schema
        .entities
        .get_mut(entity_type)
        .and_then(|entity| entity.fields.get_mut("image_source_entity"))
        .and_then(|field| field.data_type.metadata_mut().official.as_mut())
        && let Some(types) = official.pointer_mut("/properties/valid_types/value")
        && !types.is_array()
    {
        *types = source;
    }
}

/// Replace `{display_column_id:<field>}` placeholders with the fields' IDs.
///
/// Formatting rules in JavaScript metadata, such as a threaded type's bold
/// unread titles, name the column they style by its ID.
fn fill_display_column_ids(schema: &mut Schema, entity_type: &str) {
    let entity = schema
        .entities
        .get_mut(entity_type)
        .expect("caller checked");
    let pairs: Vec<(String, String)> = entity
        .fields
        .iter()
        .filter_map(|(name, field)| {
            field
                .display_column_id
                .map(|id| (format!("{{display_column_id:{name}}}"), id.to_string()))
        })
        .collect();
    for field in entity.fields.values_mut() {
        let metadata = field.data_type.metadata_mut();
        if let Some(javascript) = &metadata.javascript
            && javascript.to_string().contains("{display_column_id:")
        {
            metadata.javascript = Some(fill(javascript, &pairs));
        }
    }
}

/// Recompute the JavaScript `fields_sorted_by_display_name` list of a type.
fn update_sorted_field_names(schema: &mut Schema, entity_type: &str) {
    let entity = schema
        .entities
        .get_mut(entity_type)
        .expect("caller checked");
    let mut names: Vec<(String, &String)> = entity
        .fields
        .iter()
        .filter(|(_, field)| field.javascript_schema().is_some())
        .map(|(name, field)| {
            let label = field.display_name.as_deref().unwrap_or(name);
            (label.to_lowercase(), name)
        })
        .collect();
    names.sort();
    let names: Vec<Value> = names.into_iter().map(|(_, name)| json!(name)).collect();
    if let Some(Value::Object(javascript)) = &mut entity.javascript_schema {
        javascript.insert(
            "fields_sorted_by_display_name".to_owned(),
            Value::Array(names),
        );
    }
}

/// Give every pipeline Step its `step_<id>` column on the entity type it serves.
///
/// Shotgun adds the column with the Step, names it after the Step, and drops
/// it while the Step is retired. Columns without a Step record are left alone,
/// since a clone may hold the schema but not the Steps.
pub(super) fn sync_step_columns(
    schema: &mut Schema,
    transaction: &Transaction<'_>,
) -> schema::Result<()> {
    let columns = schema.entities.get("Step").and_then(|step| {
        let column = |name: &str| step.fields.get(name)?.storage.scalar_column();
        Some((column("entity_type")?, column("code")?))
    });
    let Some((type_column, code_column)) = columns else {
        return Ok(());
    };
    let steps = transaction
        .prepare(&format!(
            "SELECT s.id, s.{}, COALESCE(s.{}, ''), EXISTS (SELECT 1 FROM _fake_sg_retired_entities r \
             WHERE r.entity_type = 'Step' AND r.entity_id = s.id) FROM \"Step\" s ORDER BY s.id",
            schema::quote(type_column),
            schema::quote(code_column),
        ))?
        .query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, Option<String>>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, bool>(3)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut changed_types = BTreeSet::new();
    for (id, entity_type, code, retired) in steps {
        let name = format!("step_{id}");
        let wanted = entity_type.filter(|_| !retired);
        for (kind, entity) in &mut schema.entities {
            if wanted.as_ref() != Some(kind) && entity.fields.remove(&name).is_some() {
                changed_types.insert(kind.clone());
            }
        }
        let Some(kind) = wanted.filter(|kind| {
            schema
                .entities
                .get(kind)
                .is_some_and(|entity| entity.official_schema.is_some())
        }) else {
            continue;
        };
        let current = schema.entities[&kind].fields.get(&name);
        if current.is_some_and(|field| field.display_name.as_deref() == Some(code.as_str())) {
            continue;
        }
        let (official, javascript) = step_column_metadata(&kind, id, &code);
        let field = new_field(
            transaction,
            &kind,
            &name,
            Some(official),
            Some(javascript),
            &mut BTreeSet::new(),
        )?;
        if let Some(entity) = schema.entities.get_mut(&kind) {
            entity.fields.insert(name, field);
            changed_types.insert(kind);
        }
    }
    for kind in changed_types {
        update_sorted_field_names(schema, &kind);
    }
    Ok(())
}

/// Return the official and JavaScript metadata of one pipeline step column.
fn step_column_metadata(entity_type: &str, step_id: i64, code: &str) -> (Value, Value) {
    let fixed = |value: Value| json!({"value": value, "editable": false});
    let editable = |value: Value| json!({"value": value, "editable": true});
    let official = json!({
        "name": editable(json!(code)),
        "description": editable(json!("")),
        "custom_metadata": editable(json!("")),
        "entity_type": fixed(json!(entity_type)),
        "data_type": fixed(json!("pivot_column")),
        "editable": fixed(json!(false)),
        "mandatory": fixed(json!(false)),
        "unique": fixed(json!(false)),
        "properties": {
            "default_value": fixed(Value::Null),
            "summary_default": fixed(json!("none")),
        },
        "visible": fixed(json!(true)),
        "ui_value_displayable": fixed(json!(true)),
    });
    let condition =
        |path: &str, value: Value| json!({"path": path, "relation": "is", "values": [value]});
    let javascript = json!({
        "entity_type": entity_type,
        "name": format!("step_{step_id}"),
        "display_name": code,
        "description": null,
        "data_type": "pivot_column",
        "summary_default": "none",
        "grid_column": true,
        "configurable": false,
        "field_type": "permanent",
        "custom_metadata": null,
        "query": {
            "entity_type": "Task",
            "filters": {
                "logical_operator": "and",
                "conditions": [
                    condition("entity", json!({
                        "type": "Entity", "id": 0, "name": "Current Entity",
                        "valid": "parent_entity_token",
                    })),
                    condition("step", json!({
                        "type": "Step", "id": step_id, "name": code, "valid": "valid",
                    })),
                ],
            },
        },
        "read_only": true,
        "image_use_query": false,
        "editor_properties": {},
        "is_aggregate": false,
        "is_derived": false,
        "has_custom_filter": true,
    });
    (official, javascript)
}

/// Read status codes and names from the site's `Status` records, if any.
fn status_names(transaction: &Transaction<'_>) -> BTreeMap<String, String> {
    let Ok(mut statement) =
        transaction.prepare("SELECT code, name FROM \"Status\" WHERE code IS NOT NULL")
    else {
        return BTreeMap::new();
    };
    let Ok(rows) = statement.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
    }) else {
        return BTreeMap::new();
    };
    rows.flatten()
        .map(|(code, name)| (code.clone(), name.unwrap_or(code)))
        .collect()
}

/// Build a field's official metadata from its JavaScript metadata.
///
/// Used for fields with no captured defaults. Checked against a reference
/// site, these rules reproduce about 92% of fields exactly; the rest differ
/// mostly in which properties report themselves as editable.
fn derive_official(
    entity_type: &str,
    javascript: &Value,
    visible: &BTreeSet<String>,
    status_names: &BTreeMap<String, String>,
) -> Value {
    let text = |key: &str| javascript.get(key).and_then(Value::as_str);
    let flag = |key: &str| javascript.get(key).and_then(Value::as_bool) == Some(true);
    let data_type = text("data_type").unwrap_or("text");
    let field_type = text("field_type").unwrap_or("dynamic");
    let configurable = flag("configurable");
    let computed = matches!(data_type, "summary" | "pivot_column" | "calculated");
    let mut properties = Map::new();
    properties.insert(
        "default_value".to_owned(),
        json!({
            "editable": data_type == "checkbox" && configurable && field_type != "system_owned",
            "value": javascript.get("default_value").cloned().unwrap_or(Value::Null),
        }),
    );
    properties.insert(
        "summary_default".to_owned(),
        json!({"editable": configurable && !computed, "value": text("summary_default").unwrap_or("none")}),
    );
    match data_type {
        "entity" | "multi_entity" => {
            if let Some(allowed) = javascript
                .get("allowed_entity_types")
                .and_then(Value::as_array)
            {
                let types: Vec<&Value> = allowed
                    .iter()
                    .filter(|name| name.as_str().is_some_and(|name| visible.contains(name)))
                    .collect();
                let editable = configurable
                    && (field_type == "permanent"
                        || (data_type == "entity" && field_type == "dynamic"));
                properties.insert(
                    "valid_types".to_owned(),
                    json!({"editable": editable, "value": types}),
                );
            }
        }
        "list" => {
            properties.insert(
                "valid_values".to_owned(),
                json!({"editable": true, "value": javascript.get("values").cloned().unwrap_or(json!([]))}),
            );
        }
        "status_list" => {
            let codes = javascript
                .get("status_list_subset")
                .cloned()
                .unwrap_or(json!([]));
            let display: Map<String, Value> = codes
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(|code| {
                    let name = status_names.get(code).map_or(code, String::as_str);
                    (code.to_owned(), json!(name))
                })
                .collect();
            properties.insert(
                "valid_values".to_owned(),
                json!({"editable": true, "value": codes}),
            );
            properties.insert(
                "default_value".to_owned(),
                json!({"editable": true, "value": javascript.get("status_list_default").cloned().unwrap_or(Value::Null)}),
            );
            properties.insert(
                "hidden_values".to_owned(),
                json!({"editable": false, "value": javascript.get("hidden_values").cloned().unwrap_or(json!([]))}),
            );
            properties.insert(
                "display_values".to_owned(),
                json!({"editable": false, "value": display}),
            );
        }
        "image" => {
            for key in ["allowed_render_methods", "render_method", "image_use_query"] {
                properties.insert(
                    key.to_owned(),
                    json!({"editable": false, "value": javascript.get(key).cloned().unwrap_or(Value::Null)}),
                );
            }
            properties.insert(
                "image_sorts".to_owned(),
                json!({"editable": false, "value": null}),
            );
        }
        "url" => {
            properties.insert(
                "open_in_new_window".to_owned(),
                json!({"editable": true, "value": javascript.get("open_in_new_window").cloned().unwrap_or(json!(true))}),
            );
        }
        "summary" => {
            for key in ["query", "summary_field", "summary_value"] {
                properties.insert(
                    key.to_owned(),
                    json!({"editable": false, "value": javascript.get(key).cloned().unwrap_or(Value::Null)}),
                );
            }
        }
        _ => {}
    }
    let name = text("name").unwrap_or_default();
    let read_only =
        !schema::inherently_editable(entity_type, name, data_type, Some(javascript), None);
    json!({
        "name": {"editable": true, "value": text("display_name").or(text("name")).unwrap_or("")},
        "description": {"editable": true, "value": text("description").unwrap_or("")},
        "custom_metadata": {"editable": true, "value": text("custom_metadata").unwrap_or("")},
        "entity_type": {"editable": false, "value": entity_type},
        "data_type": {"editable": false, "value": data_type},
        "editable": {"editable": false, "value": !read_only},
        "mandatory": {"editable": false, "value": flag("identifier_column")},
        "unique": {"editable": false, "value": false},
        "properties": properties,
        "visible": {"editable": field_type == "dynamic", "value": true},
        "ui_value_displayable": {"editable": false, "value": flag("grid_column")},
    })
}

#[cfg(test)]
mod tests {
    //! Check the bundled defaults and the pure helpers.

    use super::*;

    /// Parse the bundled defaults and find every custom category's template.
    #[test]
    fn bundled_defaults_have_every_custom_category() {
        for (_, key) in CATEGORIES {
            let fields = DEFAULTS["categories"][key]["fields"].as_array();
            assert!(fields.is_some_and(|fields| !fields.is_empty()), "{key}");
        }
    }

    /// Fill placeholders in values and keys.
    #[test]
    fn fill_replaces_values_and_keys() {
        let pairs = vec![("{plural}".to_owned(), "custom_entity01s".to_owned())];
        assert_eq!(
            fill(&json!({"email_{plural}": ["use_{plural}", 1]}), &pairs),
            json!({"email_custom_entity01s": ["use_custom_entity01s", 1]})
        );
    }

    /// Recognize only numbered custom type names as custom categories.
    #[test]
    fn templates_follow_custom_category_names() {
        let schema = Schema::default();
        let threaded = template(&schema, "CustomThreadedEntity03").unwrap();
        assert!(
            threaded["other_fields"]
                .to_string()
                .contains("email_custom_threaded_entity03s")
        );
        assert!(template(&schema, "CustomEntity").is_none());
        assert!(template(&schema, "CustomEntityX1").is_none());
        let project = template(&schema, "CustomEntity07").unwrap();
        assert!(
            project["fields"]
                .as_array()
                .unwrap()
                .iter()
                .any(|f| f["name"] == "project")
        );
        let global = template(&schema, "CustomNonProjectEntity07").unwrap();
        assert!(
            !global["fields"]
                .as_array()
                .unwrap()
                .iter()
                .any(|f| f["name"] == "project")
        );
    }

    /// Derive editable, valid type, and status metadata from JavaScript metadata.
    #[test]
    fn derives_official_metadata_from_javascript() {
        let visible = BTreeSet::from(["Shot".to_owned()]);
        let link = derive_official(
            "Scene",
            &json!({"data_type": "entity", "display_name": "Sequence", "field_type": "dynamic",
                    "configurable": true, "allowed_entity_types": ["Shot", "Hidden"]}),
            &visible,
            &BTreeMap::new(),
        );
        assert_eq!(
            link["properties"]["valid_types"],
            json!({"editable": true, "value": ["Shot"]})
        );
        assert_eq!(link["visible"]["editable"], json!(true));
        let names = BTreeMap::from([("ip".to_owned(), "In Progress".to_owned())]);
        let status = derive_official(
            "Scene",
            &json!({"data_type": "status_list", "status_list_subset": ["ip", "x"],
                    "status_list_default": "ip", "create_only": true}),
            &visible,
            &names,
        );
        assert_eq!(
            status["properties"]["display_values"]["value"],
            json!({"ip": "In Progress", "x": "x"})
        );
        assert_eq!(status["editable"]["value"], json!(false));
    }
}
