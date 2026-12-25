//! Implement `shotgun_api3` 3.11's custom entity configuration methods.
//!
//! They change the site preferences the web app's preferences page does:
//! `use_<plural>` turns a type on, `display_name_<type>` names it, and
//! `has_tasks`, `has_versions`, and `has_publishes` list the types with those
//! features. The page, search, and menu switches and the description change
//! nothing in the API, so fake-sg only stores them.
//!
//! The reference site is older than these methods. Results and fault codes
//! follow `shotgun_api3`'s documentation, and the fault text is fake-sg's own.
//! The site feature that turns descriptions on is taken as on.

use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use serde_json::{Map, Value, json};

use crate::{
    SharedSchema,
    database::Database,
    file_storage::table_exists,
    preferences::{SitePreferences, display_name_pref_key, entity_use_pref_keys},
    schema::{self, Schema},
};

use super::{
    enablement,
    fault::OpError,
    identity::Claim,
    permissions::ReadPermissions,
    read::{fault, ruby_value},
};

/// Feature switches kept in a comma-separated preference that lists entity types.
const LISTED: [(&str, &str); 3] = [
    ("enable_tasks", "has_tasks"),
    ("enable_versions", "has_versions"),
    ("enable_publishes", "has_publishes"),
];
/// Switches only stored here, with their values for a newly enabled type.
const STORED: [(&str, bool); 3] = [
    ("enable_detail_page", true),
    ("include_in_search", false),
    ("include_in_global_menu", true),
];
/// The most characters a description holds.
const DESCRIPTION_LIMIT: usize = 1000;

/// Which custom entity method a request called.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Action {
    Read,
    Enable,
    Configure,
    Disable,
}

impl Action {
    /// Return the method's name for fault text.
    fn method(self) -> &'static str {
        match self {
            Self::Read => "custom_entity_read",
            Self::Enable => "custom_entity_enable",
            Self::Configure => "custom_entity_configure",
            Self::Disable => "custom_entity_disable",
        }
    }

    /// Build a fault for this method with a documented error code.
    fn fault(self, code: i64, detail: &str) -> OpError {
        OpError::from_read(fault(format!("API {}() {detail}", self.method())), code)
    }
}

/// Run one custom entity method and return the type's configuration afterwards.
///
/// Changing a type changes the schema, so it holds the schema lock and saves
/// the schema and preferences together.
pub(super) fn run(
    action: Action,
    shared: &SharedSchema,
    database: &Database,
    params: Option<&Value>,
    claim: Option<&Claim>,
) -> Result<Value, OpError> {
    let empty = Map::new();
    let params = params.and_then(Value::as_object).unwrap_or(&empty);
    let mut connection = database.open_read_write()?;
    let mut schema = shared.write().unwrap_or_else(|error| error.into_inner());
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    super::write::initialize_actor(&schema, &transaction, claim)?;
    if let Some(permissions) = ReadPermissions::load(&schema, &transaction)?
        && !permissions.allows("admin_ui_access")?
    {
        return Err(action.fault(104, "requires permission to use the admin options."));
    }
    let entity = params.get("entity_type").unwrap_or(&Value::Null);
    let name = entity
        .as_str()
        .filter(|name| is_custom_type(&schema, name))
        .ok_or_else(|| {
            let detail = format!("invalid custom entity type:\n{}", ruby_value(entity));
            action.fault(104, &detail)
        })?;
    let preferences = SitePreferences::load(&transaction)?;
    let enabled = preferences.is_entity_enabled(name);
    let updates = match action {
        Action::Read => Vec::new(),
        Action::Enable if enabled => Vec::new(),
        Action::Enable => vec![(entity_use_pref_keys(name)[0].clone(), "yes".to_owned())],
        Action::Configure if !enabled => {
            return Err(action.fault(104, &format!("{name} is not enabled.")));
        }
        Action::Configure => configure(&transaction, &preferences, name, params)?,
        Action::Disable if !enabled => Vec::new(),
        Action::Disable => {
            let records = active_records(&transaction, name)?;
            if records > 0 && params.get("force") != Some(&Value::Bool(true)) {
                let detail = format!(
                    "{name} has {records} active record(s). Use force to disable it anyway."
                );
                return Err(action.fault(104, &detail));
            }
            clear_switches(&transaction, name)?;
            let mut updates = vec![(entity_use_pref_keys(name)[0].clone(), "no".to_owned())];
            for (_, key) in LISTED {
                updates.extend(listed_update(&preferences, key, name, false));
            }
            updates
        }
    };
    let changed = enablement::update_preferences(&schema, &transaction, &updates)
        .map_err(OpError::Internal)?;
    let after = SitePreferences::load(&transaction)?;
    let snapshot = snapshot(&transaction, &after, name)?;
    transaction.commit()?;
    if let Some(changed) = changed {
        *schema = changed;
    }
    Ok(snapshot)
}

/// Return whether a name is one of the site's numbered custom entity types.
fn is_custom_type(schema: &Schema, name: &str) -> bool {
    [
        "CustomEntity",
        "CustomNonProjectEntity",
        "CustomThreadedEntity",
    ]
    .iter()
    .filter_map(|prefix| name.strip_prefix(prefix))
    .any(|number| !number.is_empty() && number.bytes().all(|byte| byte.is_ascii_digit()))
        && schema.entities.contains_key(name)
}

/// Check a configure request and return its preference changes.
///
/// The switches and description that aren't preferences are stored here.
fn configure(
    transaction: &Transaction<'_>,
    preferences: &SitePreferences,
    name: &str,
    params: &Map<String, Value>,
) -> Result<Vec<(String, String)>, OpError> {
    let invalid = |detail: String| Err(Action::Configure.fault(103, &detail));
    let mut updates = Vec::new();
    match params.get("display_name") {
        None => {}
        Some(Value::String(text)) if !text.trim().is_empty() => {
            updates.push((display_name_pref_key(name), text.clone()));
        }
        Some(value) => {
            return invalid(format!("invalid 'display_name':\n{}", ruby_value(value)));
        }
    }
    let mut stored = stored_settings(transaction, name)?;
    match params.get("entity_config") {
        None => {}
        Some(Value::Object(config)) => {
            for (flag, value) in config {
                let Some(on) = value.as_bool() else {
                    return invalid(format!("'{flag}' must be true or false."));
                };
                if let Some((_, key)) = LISTED.iter().find(|(known, _)| known == flag) {
                    updates.extend(listed_update(preferences, key, name, on));
                } else if STORED.iter().any(|(known, _)| known == flag) {
                    stored.insert(flag.clone(), json!(on));
                } else {
                    return invalid(format!("unknown entity_config flag '{flag}'."));
                }
            }
        }
        Some(value) => {
            return invalid(format!(
                "'entity_config' must be a hash:\n{}",
                ruby_value(value)
            ));
        }
    }
    match params.get("description") {
        None => {}
        Some(Value::String(text)) => {
            let control = |c: char| c.is_control() && !matches!(c, '\n' | '\r' | '\t');
            if text.chars().count() > DESCRIPTION_LIMIT || text.contains(control) {
                return invalid(format!(
                    "'description' must be plain text of up to {DESCRIPTION_LIMIT} characters."
                ));
            }
            stored.insert("description".to_owned(), json!(text));
        }
        Some(value) => {
            return invalid(format!("invalid 'description':\n{}", ruby_value(value)));
        }
    }
    transaction.execute_batch(
        "CREATE TABLE IF NOT EXISTS _fake_sg_custom_entities \
         (entity_type TEXT PRIMARY KEY, settings TEXT NOT NULL)",
    )?;
    transaction.execute(
        "INSERT OR REPLACE INTO _fake_sg_custom_entities (entity_type, settings) VALUES (?1, ?2)",
        params![name, Value::Object(stored).to_string()],
    )?;
    Ok(updates)
}

/// Add a type to, or take it out of, a preference that lists entity types.
///
/// Returns `None` when the list already agrees.
fn listed_update(
    preferences: &SitePreferences,
    key: &str,
    name: &str,
    on: bool,
) -> Option<(String, String)> {
    let mut types = preferences.has_feature_entities(key).unwrap_or_default();
    if types.iter().any(|kind| kind == name) == on {
        return None;
    }
    if on {
        types.push(name.to_owned());
    } else {
        types.retain(|kind| kind != name);
    }
    Some((key.to_owned(), types.join(",")))
}

/// Read the switches and description that aren't site preferences.
fn stored_settings(connection: &Connection, name: &str) -> Result<Map<String, Value>, OpError> {
    if !table_exists(connection, "_fake_sg_custom_entities")? {
        return Ok(Map::new());
    }
    let text: Option<String> = connection
        .query_row(
            "SELECT settings FROM _fake_sg_custom_entities WHERE entity_type = ?1",
            [name],
            |row| row.get(0),
        )
        .optional()?;
    text.map_or_else(
        || Ok(Map::new()),
        |text| serde_json::from_str(&text).map_err(|error| OpError::Internal(Box::new(error))),
    )
}

/// Forget a disabled type's switches, keeping its description.
fn clear_switches(connection: &Connection, name: &str) -> Result<(), OpError> {
    let mut stored = stored_settings(connection, name)?;
    if stored.is_empty() {
        return Ok(());
    }
    stored.retain(|key, _| key == "description");
    connection.execute(
        "UPDATE _fake_sg_custom_entities SET settings = ?2 WHERE entity_type = ?1",
        params![name, Value::Object(stored).to_string()],
    )?;
    Ok(())
}

/// Count a type's records that aren't retired.
fn active_records(connection: &Connection, name: &str) -> Result<i64, OpError> {
    if !table_exists(connection, name)? {
        return Ok(0);
    }
    let table = schema::quote(name);
    let retired = if super::read::has_retired_table(connection)? {
        "WHERE id NOT IN (SELECT entity_id FROM _fake_sg_retired_entities WHERE entity_type = ?1)"
    } else {
        "WHERE ?1 IS NOT NULL"
    };
    Ok(connection.query_row(
        &format!("SELECT COUNT(*) FROM {table} {retired}"),
        [name],
        |row| row.get(0),
    )?)
}

/// Describe a custom entity type's configuration.
fn snapshot(
    connection: &Connection,
    preferences: &SitePreferences,
    name: &str,
) -> Result<Value, OpError> {
    let enabled = preferences.is_entity_enabled(name);
    let mut result = json!({
        "entity_type": name,
        "enabled": enabled,
        "display_name": preferences.entity_display_name(name).unwrap_or(name),
    });
    if !enabled {
        return Ok(result);
    }
    let stored = stored_settings(connection, name)?;
    let mut config = Map::new();
    for (flag, key) in LISTED {
        let types = preferences.has_feature_entities(key).unwrap_or_default();
        config.insert(
            flag.to_owned(),
            json!(types.iter().any(|kind| kind == name)),
        );
    }
    for (flag, default) in STORED {
        let value = stored.get(flag).cloned().unwrap_or(json!(default));
        config.insert(flag.to_owned(), value);
    }
    result["entity_config"] = Value::Object(config);
    result["description"] = stored
        .get("description")
        .filter(|text| **text != "")
        .cloned()
        .unwrap_or(Value::Null);
    Ok(result)
}
