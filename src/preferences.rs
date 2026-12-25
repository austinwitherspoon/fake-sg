//! Site preferences storage, sanitization, typing, and update helpers.
//!
//! Stores Shotgun site preferences cloned from `/preferences/get_prefs` in
//! SQLite. Clones keep only the preferences fake-sg uses (see
//! [`CLONED_PREFERENCES`]), since others can hold credentials, certificates,
//! and server addresses, and scrub email addresses from those they keep. Provides typed accessors with Shotgun
//! defaults so API handlers can react immediately to preference updates.

use std::collections::{BTreeMap, BTreeSet};

use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde_json::{Map, Value, json};

use crate::schema;

/// SQLite table holding individual site preference entries as JSON objects.
pub(crate) const PREFS_DATA_TABLE: &str = "_fake_sg_site_preferences_data";
/// SQLite table holding top-level `/preferences/get_prefs` metadata.
pub(crate) const PREFS_META_TABLE: &str = "_fake_sg_site_preferences_meta";
/// Legacy SQLite table holding `hours_per_day`.
pub(crate) const LEGACY_PREFS_TABLE: &str = "_fake_sg_site_preferences";

/// Default `api_visible_whitelisted_prefs` list when no preferences table exists.
const DEFAULT_VISIBLE_WHITELIST: &str = "format_date_fields,date_component_order,\
format_time_hour_fields,format_currency_fields_display_dollar_sign,\
format_currency_fields_decimal_options,format_currency_fields_negative_options,\
format_number_fields,format_float_fields,format_float_fields_rounding,\
format_footage_fields,support_local_storage,view_master_settings,duration_units,\
hours_per_day,enable_rv_integration,enable_shotgun_review_for_rv,\
creative_review_settings";

/// Default `api_hidden_whitelisted_prefs` list when no preferences table exists.
const DEFAULT_HIDDEN_WHITELIST: &str =
    "sgtk_server_port,timecode_framerate,language,feature_service_data";

/// Complete `/preferences/get_prefs` payload stored in or loaded from SQLite.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SitePreferences {
    /// Ordered list of preference keys returned by `/preferences/get_prefs`.
    pub sorted_keys: Vec<String>,
    /// Map of preference key to its full metadata/value JSON object.
    pub prefs: BTreeMap<String, Value>,
    /// LaunchDarkly online flag from `/preferences/get_prefs`.
    pub ld_online: bool,
    /// LaunchDarkly-backed preference names from `/preferences/get_prefs`.
    pub ld_prefs: Vec<String>,
}

/// Preference keys that clones keep; every other cloned preference is dropped.
///
/// Site preferences can hold credentials, certificates, server addresses, and
/// other confidential settings, so clones keep only the preferences fake-sg
/// reads or serves. A pattern ending in `*` matches every key with that prefix.
/// Add a key here when fake-sg starts using it.
const CLONED_PREFERENCES: &[&str] = &[
    // Entity types: enablement, display names, and Task/Note/Version/Publish links.
    "use_*",
    "project_timeline_app_active",
    "display_name_*",
    "has_notes",
    "has_publishes",
    "has_tasks",
    "has_versions",
    // Server behavior.
    "api_max_entities_per_page",
    "bookings_link_people_to_projects",
    "enable_export_csv_api",
    "enable_projects_checks_on_entity_field_updates",
    "enable_ssl_urls",
    "enable_strong_and_multi_entity_filtering",
    "enable_tag_list_translation",
    "enable_task_splits_with_zero_duration",
    "enforce_type_validation_polymorphic_multi_entities_fields",
    "field_to_recalculate_on_task_schedule_changes",
    "frames_per_foot",
    "generate_events_on_join_model_deletion",
    "media_expiration",
    "script_default_permission_rule_set_id",
    "session_expiry",
    "user_default_permission_rule_set_id",
    // `preferences_read`: its whitelists and the preferences they list by default.
    "api_hidden_whitelisted_prefs",
    "api_visible_whitelisted_prefs",
    "creative_review_settings",
    "date_component_order",
    "duration_units",
    "enable_rv_integration",
    "enable_shotgun_review_for_rv",
    "feature_service_data",
    "format_currency_fields_decimal_options",
    "format_currency_fields_display_dollar_sign",
    "format_currency_fields_negative_options",
    "format_date_fields",
    "format_float_fields",
    "format_float_fields_rounding",
    "format_footage_fields",
    "format_number_fields",
    "format_time_hour_fields",
    "hours_per_day",
    "language",
    "sgtk_server_port",
    "support_local_storage",
    "timecode_framerate",
    "view_master_settings",
];

/// Return whether cloning keeps the preference `key`, per [`CLONED_PREFERENCES`].
pub fn is_cloned_preference(key: &str) -> bool {
    CLONED_PREFERENCES
        .iter()
        .any(|pattern| match pattern.strip_suffix('*') {
            Some(prefix) => key.starts_with(prefix),
            None => key == *pattern,
        })
}

/// Check whether a string appears to contain an email address.
fn contains_email(text: &str) -> bool {
    text.split_whitespace().any(token_is_email)
}

/// Check whether a single whitespace-delimited token contains an email address.
fn token_is_email(token: &str) -> bool {
    let trimmed = token.trim_matches(|c: char| {
        matches!(
            c,
            '<' | '>' | '"' | '\'' | ',' | ';' | '(' | ')' | '[' | ']'
        )
    });
    let Some((local, domain)) = trimmed.split_once('@') else {
        return false;
    };
    !local.is_empty()
        && !domain.is_empty()
        && !local.contains('@')
        && !domain.contains('@')
        && !local.chars().any(char::is_whitespace)
        && !domain.chars().any(char::is_whitespace)
        && domain.contains('.')
        && !domain.starts_with('.')
        && !domain.ends_with('.')
}

/// Scrub any email address tokens from a text value while preserving surrounding text.
fn scrub_emails(text: &str) -> String {
    if !contains_email(text) {
        return text.to_owned();
    }
    if token_is_email(text.trim()) {
        return String::new();
    }
    let mut result = String::with_capacity(text.len());
    let mut last = 0;
    for (idx, part) in text.match_indices(|c: char| c.is_whitespace()) {
        let token = &text[last..idx];
        if token_is_email(token) {
            result.push_str("[redacted]");
        } else {
            result.push_str(token);
        }
        result.push_str(part);
        last = idx + part.len();
    }
    let tail = &text[last..];
    if token_is_email(tail) {
        result.push_str("[redacted]");
    } else {
        result.push_str(tail);
    }
    result
}

/// Scrub email addresses from a kept preference's text values in place, in
/// case a display name or setting quotes one.
fn scrub_entry_emails(entry: &mut Value) {
    let Some(object) = entry.as_object_mut() else {
        return;
    };
    for field in ["value", "default_value", "ld_value"] {
        if let Some(text) = object.get(field).and_then(Value::as_str)
            && contains_email(text)
        {
            object.insert(field.to_owned(), Value::String(scrub_emails(text)));
        }
    }
}

impl SitePreferences {
    /// Parse a raw `/preferences/get_prefs` JSON payload from a real site,
    /// keeping only [`CLONED_PREFERENCES`] and scrubbing email addresses.
    pub fn from_get_prefs_sanitized(payload: &Value) -> schema::Result<Self> {
        let prefs_map = payload
            .get("prefs")
            .and_then(Value::as_object)
            .ok_or_else(|| std::io::Error::other("get_prefs response is missing prefs object"))?;
        let mut prefs = BTreeMap::new();
        for (key, value) in prefs_map {
            if !is_cloned_preference(key) {
                continue;
            }
            let mut sanitized = value.clone();
            scrub_entry_emails(&mut sanitized);
            prefs.insert(key.clone(), sanitized);
        }
        let sorted_keys = payload
            .get("sorted_keys")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .filter(|key| prefs.contains_key(*key))
                    .map(str::to_owned)
                    .collect::<Vec<_>>()
            })
            .filter(|keys| !keys.is_empty())
            .unwrap_or_else(|| prefs.keys().cloned().collect());
        let ld_online = payload
            .get("ld_online")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let ld_prefs = payload
            .get("ld_prefs")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .filter(|key| prefs.contains_key(*key))
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        Ok(Self {
            sorted_keys,
            prefs,
            ld_online,
            ld_prefs,
        })
    }

    /// Build a minimal `SitePreferences` from `preferences_read` fallback values,
    /// keeping only [`CLONED_PREFERENCES`] and scrubbing email addresses.
    pub fn from_preferences_read_fallback(values: &Map<String, Value>) -> Self {
        let mut prefs = BTreeMap::new();
        for (key, value) in values {
            if !is_cloned_preference(key) {
                continue;
            }
            let (stored_value, options) = match value {
                Value::Bool(flag) => (
                    Value::String(if *flag { "yes" } else { "no" }.to_owned()),
                    json!(["yes", "no"]),
                ),
                Value::Number(num) if num.is_i64() => (value.clone(), json!("number")),
                Value::Number(_) => (value.clone(), json!("float")),
                _ => (value.clone(), json!("text")),
            };
            let mut entry = json!({
                "default_value": stored_value,
                "value": stored_value,
                "options": options,
                "display_name": key,
                "description": Value::Null,
            });
            scrub_entry_emails(&mut entry);
            prefs.insert(key.clone(), entry);
        }
        let sorted_keys = prefs.keys().cloned().collect();
        Self {
            sorted_keys,
            prefs,
            ld_online: false,
            ld_prefs: Vec::new(),
        }
    }

    /// Persist all site preferences into SQLite within an active transaction.
    pub fn write_to_transaction(&self, transaction: &Transaction<'_>) -> schema::Result<()> {
        transaction.execute_batch(&format!(
            "CREATE TABLE IF NOT EXISTS {PREFS_DATA_TABLE} (
                key TEXT PRIMARY KEY,
                entry_json TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS {PREFS_META_TABLE} (
                key TEXT PRIMARY KEY,
                value_json TEXT NOT NULL
            );"
        ))?;
        for (key, entry) in &self.prefs {
            let entry_json = serde_json::to_string(entry)?;
            transaction.execute(
                &format!(
                    "INSERT OR REPLACE INTO {PREFS_DATA_TABLE} (key, entry_json) VALUES (?1, ?2)"
                ),
                params![key, entry_json],
            )?;
        }
        let sorted_keys_json = serde_json::to_string(&self.sorted_keys)?;
        let ld_online_json = serde_json::to_string(&self.ld_online)?;
        let ld_prefs_json = serde_json::to_string(&self.ld_prefs)?;
        for (meta_key, meta_value) in [
            ("sorted_keys", sorted_keys_json),
            ("ld_online", ld_online_json),
            ("ld_prefs", ld_prefs_json),
        ] {
            transaction.execute(
                &format!(
                    "INSERT OR REPLACE INTO {PREFS_META_TABLE} (key, value_json) VALUES (?1, ?2)"
                ),
                params![meta_key, meta_value],
            )?;
        }
        Ok(())
    }

    /// Load site preferences from a SQLite connection.
    ///
    /// Databases without the full preference tables fall back to the legacy
    /// `_fake_sg_site_preferences` `hours_per_day` row, and then to Shotgun
    /// defaults, because clones made before full preferences existed lack
    /// them. A missing metadata table or missing `sorted_keys`, `ld_online`,
    /// and `ld_prefs` rows use their defaults. SQLite failures and stored rows that cannot be
    /// decoded (malformed JSON or wrongly typed values) are returned as errors
    /// instead of being skipped, so callers never act on silently substituted
    /// defaults.
    pub fn load(connection: &Connection) -> rusqlite::Result<Self> {
        if table_exists(connection, PREFS_DATA_TABLE)? {
            return Self::load_full(connection);
        }

        // Fallback for databases created before full site preferences existed.
        let mut fallback = Self::default();
        if table_exists(connection, LEGACY_PREFS_TABLE)?
            && let Some(hours) = connection
                .query_row(
                    &format!("SELECT value FROM {LEGACY_PREFS_TABLE} WHERE name = 'hours_per_day'"),
                    [],
                    |row| row.get::<_, f64>(0),
                )
                .optional()?
        {
            fallback.prefs.insert(
                "hours_per_day".to_owned(),
                json!({
                    "default_value": 10.0,
                    "value": hours,
                    "options": "float",
                    "display_name": "Hours in a Work Day",
                    "description": Value::Null,
                }),
            );
            fallback.sorted_keys.push("hours_per_day".to_owned());
        }
        add_export_preference(&mut fallback.prefs, &mut fallback.sorted_keys);
        Ok(fallback)
    }

    /// Load preferences from the full data and metadata tables written by
    /// [`Self::write_to_transaction`], failing on any undecodable row.
    fn load_full(connection: &Connection) -> rusqlite::Result<Self> {
        let mut prefs = BTreeMap::new();
        let mut stmt =
            connection.prepare(&format!("SELECT key, entry_json FROM {PREFS_DATA_TABLE}"))?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let key: String = row.get(0)?;
            let entry = parse_json_column(row, 1)?;
            if !entry.is_object() {
                return Err(invalid_column(
                    1,
                    format!("site preference {key:?} is not a JSON object"),
                ));
            }
            prefs.insert(key, entry);
        }

        let has_meta = table_exists(connection, PREFS_META_TABLE)?;
        let read_meta = |meta_key: &str| -> rusqlite::Result<Option<Value>> {
            if has_meta {
                read_meta(connection, meta_key)
            } else {
                Ok(None)
            }
        };
        let mut sorted_keys = match read_meta("sorted_keys")? {
            Some(value) => string_list(value, "sorted_keys")?,
            None => Vec::new(),
        };
        if sorted_keys.is_empty() {
            sorted_keys = prefs.keys().cloned().collect();
        }
        add_export_preference(&mut prefs, &mut sorted_keys);
        let ld_online = match read_meta("ld_online")? {
            Some(Value::Bool(flag)) => flag,
            Some(_) => {
                return Err(invalid_column(
                    0,
                    "site preference metadata \"ld_online\" is not a boolean".to_owned(),
                ));
            }
            None => false,
        };
        let ld_prefs = match read_meta("ld_prefs")? {
            Some(value) => string_list(value, "ld_prefs")?,
            None => Vec::new(),
        };
        Ok(Self {
            sorted_keys,
            prefs,
            ld_online,
            ld_prefs,
        })
    }

    /// Serialize this preference store into the exact `/preferences/get_prefs` JSON shape.
    pub fn to_get_prefs_json(&self) -> Value {
        let mut prefs_obj = Map::new();
        for (key, entry) in &self.prefs {
            prefs_obj.insert(key.clone(), entry.clone());
        }
        let sorted_keys = if self.sorted_keys.is_empty() {
            self.prefs.keys().cloned().collect::<Vec<_>>()
        } else {
            self.sorted_keys.clone()
        };
        json!({
            "sorted_keys": sorted_keys,
            "prefs": Value::Object(prefs_obj),
            "ld_online": self.ld_online,
            "ld_prefs": self.ld_prefs,
        })
    }

    /// Apply form-encoded preference updates (matching `POST /preferences/update_prefs`)
    /// and persist them to SQLite.
    ///
    /// Unknown keys are silently ignored, matching the real Shotgun server.
    /// Number and float preferences parse numeric strings into JSON numbers.
    pub fn apply_updates(
        connection: &mut Connection,
        updates: &[(String, String)],
    ) -> schema::Result<()> {
        let transaction = connection.transaction()?;
        Self::apply_updates_in(&transaction, updates)?;
        transaction.commit()?;
        Ok(())
    }

    /// Apply preference updates like [`SitePreferences::apply_updates`] inside
    /// a caller's transaction, so other changes can commit with them.
    pub fn apply_updates_in(
        transaction: &Transaction<'_>,
        updates: &[(String, String)],
    ) -> schema::Result<()> {
        let mut current = Self::load(transaction)?;
        let mut changed = false;
        let mut updated_hours: Option<f64> = None;

        for (key, raw_value) in updates {
            let Some(entry) = current.prefs.get_mut(key) else {
                continue;
            };
            let Some(object) = entry.as_object_mut() else {
                continue;
            };
            let new_value = coerce_update_value(object.get("options"), raw_value);
            if key == "hours_per_day"
                && let Some(hours) = new_value.as_f64()
                && hours.is_finite()
                && hours > 0.0
            {
                updated_hours = Some(hours);
            }
            object.insert("value".to_owned(), new_value);
            changed = true;
        }

        if !changed {
            return Ok(());
        }

        current.write_to_transaction(transaction)?;
        if let Some(hours) = updated_hours
            && table_exists(transaction, LEGACY_PREFS_TABLE)?
        {
            transaction.execute(
                &format!(
                    "INSERT OR REPLACE INTO {LEGACY_PREFS_TABLE} (name, value) VALUES ('hours_per_day', ?1)"
                ),
                [hours],
            )?;
        }
        Ok(())
    }

    /// Return the raw JSON `value` of a preference key, if present.
    pub fn raw_value(&self, key: &str) -> Option<&Value> {
        self.prefs.get(key)?.get("value")
    }

    /// Return a boolean preference (`"yes"` / `true` vs `"no"` / `false`), falling back to `default`.
    pub fn bool_pref(&self, key: &str, default: bool) -> bool {
        match self.raw_value(key) {
            Some(Value::Bool(flag)) => *flag,
            Some(Value::String(text)) => match text.trim().to_ascii_lowercase().as_str() {
                "yes" | "true" | "1" => true,
                "no" | "false" | "0" => false,
                _ => default,
            },
            Some(Value::Number(num)) => num.as_i64().map(|n| n != 0).unwrap_or(default),
            _ => default,
        }
    }

    /// Return an integer preference, falling back to `default`.
    pub fn int_pref(&self, key: &str, default: i64) -> i64 {
        match self.raw_value(key) {
            Some(Value::Number(num)) => num
                .as_i64()
                .or_else(|| num.as_f64().map(|f| f as i64))
                .unwrap_or(default),
            Some(Value::String(text)) => text.trim().parse::<i64>().unwrap_or(default),
            _ => default,
        }
    }

    /// Return a float preference, falling back to `default`.
    pub fn float_pref(&self, key: &str, default: f64) -> f64 {
        match self.raw_value(key) {
            Some(Value::Number(num)) => num.as_f64().unwrap_or(default),
            Some(Value::String(text)) => text.trim().parse::<f64>().unwrap_or(default),
            _ => default,
        }
    }

    /// Return a string preference, falling back to `default`.
    pub fn str_pref<'a>(&'a self, key: &str, default: &'a str) -> &'a str {
        self.raw_value(key)
            .and_then(Value::as_str)
            .unwrap_or(default)
    }

    /// Return `hours_per_day` if present and positive.
    pub fn hours_per_day(&self) -> Option<f64> {
        let value = match self.raw_value("hours_per_day")? {
            Value::Number(num) => num.as_f64(),
            Value::String(text) => text.trim().parse::<f64>().ok(),
            _ => None,
        }?;
        (value.is_finite() && value > 0.0).then_some(value)
    }

    /// Return `api_max_entities_per_page` (default 5000).
    pub fn api_max_entities_per_page(&self) -> i64 {
        self.int_pref("api_max_entities_per_page", 5000)
    }

    /// Return `format_footage_fields` (default `"10-05"`).
    pub fn format_footage_fields(&self) -> &str {
        self.str_pref("format_footage_fields", "10-05")
    }

    /// Return `frames_per_foot` (default 16, guarded to be positive).
    pub fn frames_per_foot(&self) -> i64 {
        let value = self.int_pref("frames_per_foot", 16);
        if value > 0 { value } else { 16 }
    }

    /// Return `enable_tag_list_translation` (default `true`).
    pub fn enable_tag_list_translation(&self) -> bool {
        self.bool_pref("enable_tag_list_translation", true)
    }

    /// Return `enable_strong_and_multi_entity_filtering` (default `false`).
    pub fn enable_strong_and_multi_entity_filtering(&self) -> bool {
        self.bool_pref("enable_strong_and_multi_entity_filtering", false)
    }

    /// Return `field_to_recalculate_on_task_schedule_changes` (default `"due_date"`).
    pub fn field_to_recalculate_on_task_schedule_changes(&self) -> &str {
        self.str_pref("field_to_recalculate_on_task_schedule_changes", "due_date")
    }

    /// Return `enable_task_splits_with_zero_duration` (default `false`).
    pub fn enable_task_splits_with_zero_duration(&self) -> bool {
        self.bool_pref("enable_task_splits_with_zero_duration", false)
    }

    /// Return `enforce_type_validation_polymorphic_multi_entities_fields` (default `false`).
    pub fn enforce_type_validation_polymorphic_multi_entities_fields(&self) -> bool {
        self.bool_pref(
            "enforce_type_validation_polymorphic_multi_entities_fields",
            false,
        )
    }

    /// Return `enable_projects_checks_on_entity_field_updates` (default `false`).
    pub fn enable_projects_checks_on_entity_field_updates(&self) -> bool {
        self.bool_pref("enable_projects_checks_on_entity_field_updates", false)
    }

    /// Return `bookings_link_people_to_projects` (default `true`).
    pub fn bookings_link_people_to_projects(&self) -> bool {
        self.bool_pref("bookings_link_people_to_projects", true)
    }

    /// Return `generate_events_on_join_model_deletion` (default `false`).
    pub fn generate_events_on_join_model_deletion(&self) -> bool {
        self.bool_pref("generate_events_on_join_model_deletion", false)
    }

    /// Return `enable_ssl_urls` (default `false`).
    pub fn enable_ssl_urls(&self) -> bool {
        self.bool_pref("enable_ssl_urls", false)
    }

    /// Return `media_expiration` in minutes (default `15`, clamped to non-negative).
    pub fn media_expiration(&self) -> i64 {
        self.int_pref("media_expiration", 15).max(0)
    }

    /// Return `user_default_permission_rule_set_id` when positive.
    pub fn user_default_permission_rule_set_id(&self) -> Option<i64> {
        let id = self.int_pref("user_default_permission_rule_set_id", -1);
        (id > 0).then_some(id)
    }

    /// Return `script_default_permission_rule_set_id` when positive.
    pub fn script_default_permission_rule_set_id(&self) -> Option<i64> {
        let id = self.int_pref("script_default_permission_rule_set_id", -1);
        (id > 0).then_some(id)
    }

    /// Return whether an entity type is enabled according to its `use_<plural>` preference.
    ///
    /// If no matching `use_*` preference exists in the stored preferences, the entity
    /// is treated as enabled.
    pub fn is_entity_enabled(&self, entity_type: &str) -> bool {
        for key in entity_use_pref_keys(entity_type) {
            if self.prefs.contains_key(&key) {
                return self.bool_pref(&key, true);
            }
        }
        true
    }

    /// Return a custom entity display name from `display_name_<snake>` if configured and non-empty.
    pub fn entity_display_name(&self, entity_type: &str) -> Option<&str> {
        self.raw_value(&display_name_pref_key(entity_type))
            .and_then(Value::as_str)
            .filter(|name| !name.is_empty())
    }

    /// Return the configured entity types for a comma-separated `has_*` preference
    /// (`has_tasks`, `has_notes`, `has_versions`, `has_publishes`), or `None` when
    /// the preference is not present in the database.
    pub fn has_feature_entities(&self, pref_key: &str) -> Option<Vec<String>> {
        let raw = self.raw_value(pref_key)?.as_str()?;
        Some(parse_csv_list(raw))
    }

    /// Return the comma-separated list of API-visible whitelisted preference names.
    pub fn api_visible_whitelisted_prefs(&self) -> Vec<String> {
        parse_csv_list(self.str_pref("api_visible_whitelisted_prefs", DEFAULT_VISIBLE_WHITELIST))
    }

    /// Return the comma-separated list of API-hidden whitelisted preference names.
    pub fn api_hidden_whitelisted_prefs(&self) -> Vec<String> {
        parse_csv_list(self.str_pref("api_hidden_whitelisted_prefs", DEFAULT_HIDDEN_WHITELIST))
    }

    /// Build the JSON-RPC `preferences_read` response object for the requested preference names.
    ///
    /// When `requested` is empty, returns all preferences listed in
    /// `api_visible_whitelisted_prefs`. When `requested` is non-empty, returns
    /// only those requested keys that appear in either `api_visible_whitelisted_prefs`
    /// or `api_hidden_whitelisted_prefs`.
    pub fn preferences_read(&self, requested: &[String]) -> Map<String, Value> {
        let visible = self.api_visible_whitelisted_prefs();
        let hidden = self.api_hidden_whitelisted_prefs();
        let mut allowed = BTreeSet::new();
        for key in &visible {
            allowed.insert(key.as_str());
        }
        for key in &hidden {
            allowed.insert(key.as_str());
        }

        let keys: Vec<&str> = if requested.is_empty() {
            visible.iter().map(String::as_str).collect()
        } else {
            requested
                .iter()
                .map(String::as_str)
                .filter(|key| allowed.contains(key))
                .collect()
        };

        let mut result = Map::new();
        for key in keys {
            if let Some(entry) = self.prefs.get(key)
                && let Some(api_val) = to_preferences_read_value(entry)
            {
                result.insert(key.to_owned(), api_val);
            }
        }
        result
    }
}

/// Convert a preference entry's stored value into the JSON type returned by `preferences_read`.
///
/// Yes/no preferences are returned as booleans; numeric preferences as numbers.
fn to_preferences_read_value(entry: &Value) -> Option<Value> {
    let val = entry.get("value")?;
    if is_yes_no_option(entry.get("options"))
        && let Some(text) = val.as_str()
    {
        match text.to_ascii_lowercase().as_str() {
            "yes" => return Some(Value::Bool(true)),
            "no" => return Some(Value::Bool(false)),
            _ => {}
        }
    }
    match entry.get("options").and_then(Value::as_str) {
        Some("number") => {
            if let Some(text) = val.as_str()
                && let Ok(n) = text.trim().parse::<i64>()
            {
                return Some(json!(n));
            }
        }
        Some("float") => {
            if let Some(text) = val.as_str()
                && let Ok(f) = text.trim().parse::<f64>()
                && f.is_finite()
            {
                return Some(json!(f));
            }
            if let Some(n) = val.as_i64() {
                return Some(json!(n as f64));
            }
        }
        _ => {}
    }
    Some(val.clone())
}

/// Check whether a preference's `options` array is the standard `["yes", "no"]` toggle.
fn is_yes_no_option(options: Option<&Value>) -> bool {
    let Some(items) = options.and_then(Value::as_array) else {
        return false;
    };
    items.len() == 2
        && items.iter().any(|v| v.as_str() == Some("yes"))
        && items.iter().any(|v| v.as_str() == Some("no"))
}

/// Return whether a table with this name exists in the database.
fn table_exists(connection: &Connection, name: &str) -> rusqlite::Result<bool> {
    connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1)",
        [name],
        |row| row.get(0),
    )
}

/// Read one optional `/preferences/get_prefs` metadata value.
///
/// Returns `None` when the row is absent; a SQLite failure or malformed JSON
/// is an error. Callers check that the metadata table exists first.
fn read_meta(connection: &Connection, meta_key: &str) -> rusqlite::Result<Option<Value>> {
    connection
        .query_row(
            &format!("SELECT value_json FROM {PREFS_META_TABLE} WHERE key = ?1"),
            [meta_key],
            |row| parse_json_column(row, 0),
        )
        .optional()
}

/// Decode a TEXT column holding JSON, reporting malformed JSON as a column
/// conversion error.
fn parse_json_column(row: &rusqlite::Row<'_>, index: usize) -> rusqlite::Result<Value> {
    let raw: String = row.get(index)?;
    serde_json::from_str(&raw).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(
            index,
            rusqlite::types::Type::Text,
            Box::new(error),
        )
    })
}

/// Build a column conversion error for stored preference data with the wrong shape.
fn invalid_column(index: usize, message: String) -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(index, rusqlite::types::Type::Text, message.into())
}

/// Decode a stored metadata value that must be a JSON array of strings.
fn string_list(value: Value, meta_key: &str) -> rusqlite::Result<Vec<String>> {
    let invalid = || {
        invalid_column(
            0,
            format!("site preference metadata {meta_key:?} is not a list of strings"),
        )
    };
    let Value::Array(items) = value else {
        return Err(invalid());
    };
    items
        .into_iter()
        .map(|item| match item {
            Value::String(text) => Ok(text),
            _ => Err(invalid()),
        })
        .collect()
}

/// Add the fake server's CSV export preference when a cloned site lacks it.
fn add_export_preference(prefs: &mut BTreeMap<String, Value>, sorted_keys: &mut Vec<String>) {
    let key = "enable_export_csv_api";
    prefs.entry(key.to_owned()).or_insert_with(|| {
        json!({
            "default_value": "no",
            "value": "no",
            "options": ["yes", "no"],
            "display_name": "Enable CSV export API",
            "description": Value::Null
        })
    });
    if !sorted_keys.iter().any(|entry| entry == key) {
        sorted_keys.push(key.to_owned());
        sorted_keys.sort();
    }
}

/// Coerce a form preference value to the JSON type indicated by its options.
fn coerce_update_value(options: Option<&Value>, raw: &str) -> Value {
    match options.and_then(Value::as_str) {
        Some("number") => {
            if let Ok(n) = raw.trim().parse::<i64>() {
                json!(n)
            } else {
                Value::String(raw.to_owned())
            }
        }
        Some("float") => {
            if let Ok(f) = raw.trim().parse::<f64>()
                && f.is_finite()
            {
                json!(f)
            } else {
                Value::String(raw.to_owned())
            }
        }
        _ => Value::String(raw.to_owned()),
    }
}

/// Split a comma-separated preference list into trimmed, non-empty keys.
fn parse_csv_list(raw: &str) -> Vec<String> {
    raw.split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect()
}

/// Return candidate `use_<plural>` preference keys for a PascalCase Shotgun entity type.
///
/// Phases have no preference of their own: they come with the Project Timeline app.
pub(crate) fn entity_use_pref_keys(entity_type: &str) -> Vec<String> {
    if entity_type == "Phase" {
        return vec!["project_timeline_app_active".to_owned()];
    }
    let snake = pascal_to_snake(entity_type);
    let mut keys = Vec::with_capacity(3);
    keys.push(format!("use_{snake}s"));
    if let Some(stem) = snake.strip_suffix('y') {
        keys.push(format!("use_{stem}ies"));
    }
    if snake.ends_with('s')
        || snake.ends_with('x')
        || snake.ends_with("ch")
        || snake.ends_with("sh")
    {
        keys.push(format!("use_{snake}es"));
    }
    keys
}

/// Return the preference key that holds an entity type's display name.
pub(crate) fn display_name_pref_key(entity_type: &str) -> String {
    format!("display_name_{}", pascal_to_snake(entity_type))
}

/// Convert a PascalCase entity name (e.g. `CustomEntity01`) to `snake_case` (`custom_entity01`).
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

/// Format an integer frame count for a `footage` field using `format_footage_fields`
/// and `frames_per_foot`, matching Shotgun's exact formatting rules.
pub fn format_footage(frames: i64, format: &str, frames_per_foot: i64) -> Value {
    let fpf = if frames_per_foot > 0 {
        frames_per_foot
    } else {
        16
    };
    let feet = frames.div_euclid(fpf);
    let rem = frames.rem_euclid(fpf);
    match format {
        "10-05" => Value::String(format!("{feet}-{rem:02}")),
        "10-5" => Value::String(format!("{feet}-{rem}")),
        "10+05" => Value::String(format!("{feet}+{rem:02}")),
        "10+5" => Value::String(format!("{feet}+{rem}")),
        "10'5\"" => Value::String(format!("{feet}'{rem}\"")),
        "10.3125" => {
            let value = frames as f64 / fpf as f64;
            let formatted = if value.fract() == 0.0 {
                format!("{value:.1}")
            } else {
                format!("{value}")
            };
            Value::String(formatted)
        }
        _ => json!(frames),
    }
}

/// Parse an API input value for a `footage` field into an integer frame count,
/// or `None` for `null` / empty string.
///
/// Matches Shotgun's parsing: integers are stored directly as frames, floats and
/// decimal strings are multiplied by `frames_per_foot` and rounded, feet+frames
/// strings (`10-05`, `10-5`, `10+05`, `10+5`, `10'5"`) compute
/// `feet * frames_per_foot + frames`, and unparseable strings coerce to `0`.
pub fn parse_footage_input(value: &Value, frames_per_foot: i64) -> Option<i64> {
    let fpf = if frames_per_foot > 0 {
        frames_per_foot
    } else {
        16
    };
    match value {
        Value::Null => None,
        Value::Number(num) => {
            if let Some(frames) = num.as_i64() {
                Some(frames)
            } else {
                num.as_f64()
                    .filter(|f| f.is_finite())
                    .map(|feet| (feet * fpf as f64).round() as i64)
            }
        }
        Value::String(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return None;
            }
            let cleaned = trimmed.strip_suffix('"').unwrap_or(trimmed);
            // Check for feet+frames delimiters: '+', '\'', or '-' (after optional leading '-').
            if let Some((feet_str, frames_str)) = split_feet_frames(cleaned)
                && let (Ok(feet), Ok(frames)) = (
                    feet_str.trim().parse::<i64>(),
                    frames_str.trim().parse::<i64>(),
                )
            {
                return Some(feet * fpf + frames);
            }
            if let Ok(frames) = cleaned.parse::<i64>() {
                return Some(frames);
            }
            if let Ok(feet) = cleaned.parse::<f64>()
                && feet.is_finite()
            {
                return Some((feet * fpf as f64).round() as i64);
            }
            Some(0)
        }
        _ => Some(0),
    }
}

/// Split a feet-and-frames string (`10-05`, `-11-11`, `10+5`, `10'5`) into its two parts.
fn split_feet_frames(s: &str) -> Option<(&str, &str)> {
    let search_start = if s.starts_with('-') { 1 } else { 0 };
    let rest = &s[search_start..];
    for delim in ['-', '+', '\''] {
        if let Some(pos) = rest.find(delim) {
            let split_at = search_start + pos;
            return Some((&s[..split_at], &s[split_at + 1..]));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    //! Unit tests for site preference sanitization, storage, updates, `preferences_read`, and footage formatting.

    use super::*;

    /// Keep only allowlisted preferences when cloning, scrubbing email addresses from them.
    #[test]
    fn keeps_only_allowlisted_preferences() {
        let raw = json!({
            "sorted_keys": [
                "api_max_entities_per_page",
                "display_name_custom_entity01",
                "jwt_secret_key",
                "license",
                "s3_primary_bucket",
                "use_custom_entity01s"
            ],
            "prefs": {
                "api_max_entities_per_page": {"value": 5000, "default_value": 5000, "options": "number"},
                "display_name_custom_entity01": {"value": "Ask support@studio.example", "default_value": "", "options": "text"},
                "jwt_secret_key": {"value": "supersecret", "default_value": "", "options": "text"},
                "license": {"value": "SECRET-LICENSE-KEY-123", "default_value": "", "options": "textarea"},
                "s3_primary_bucket": {"value": "studio-bucket", "default_value": "", "options": "text"},
                "use_custom_entity01s": {"value": "yes", "default_value": "no", "options": ["yes", "no"]}
            },
            "ld_online": false,
            "ld_prefs": ["jwt_secret_key", "use_custom_entity01s"]
        });

        let cloned = SitePreferences::from_get_prefs_sanitized(&raw).unwrap();
        assert_eq!(
            cloned.sorted_keys,
            [
                "api_max_entities_per_page",
                "display_name_custom_entity01",
                "use_custom_entity01s"
            ]
        );
        assert_eq!(
            cloned.prefs.keys().collect::<Vec<_>>(),
            cloned.sorted_keys.iter().collect::<Vec<_>>()
        );
        assert_eq!(cloned.ld_prefs, ["use_custom_entity01s"]);
        assert_eq!(cloned.api_max_entities_per_page(), 5000);
        assert!(cloned.is_entity_enabled("CustomEntity01"));
        assert_eq!(
            cloned.entity_display_name("CustomEntity01"),
            Some("Ask [redacted]")
        );
    }

    /// Match exact allowlist keys and `*` prefixes, and nothing else.
    #[test]
    fn matches_cloned_preference_patterns() {
        for key in [
            "use_shots",
            "display_name_shot",
            "has_tasks",
            "hours_per_day",
        ] {
            assert!(is_cloned_preference(key), "{key} should be kept");
        }
        for key in ["license", "email_smtp_password", "has_tasks_extra", "user"] {
            assert!(!is_cloned_preference(key), "{key} should be dropped");
        }
    }

    /// Format and parse footage values across every Shotgun format option and negative frame counts.
    #[test]
    fn formats_and_parses_footage_values() {
        assert_eq!(format_footage(165, "10-05", 16), json!("10-05"));
        assert_eq!(format_footage(165, "10-5", 16), json!("10-5"));
        assert_eq!(format_footage(165, "10+05", 16), json!("10+05"));
        assert_eq!(format_footage(165, "10+5", 16), json!("10+5"));
        assert_eq!(format_footage(165, "10'5\"", 16), json!("10'5\""));
        assert_eq!(format_footage(165, "10.3125", 16), json!("10.3125"));
        assert_eq!(format_footage(16, "10.3125", 16), json!("1.0"));
        assert_eq!(format_footage(0, "10.3125", 16), json!("0.0"));
        assert_eq!(format_footage(165, "165", 16), json!(165));
        assert_eq!(format_footage(165, "10'5&quot;", 16), json!(165));
        assert_eq!(format_footage(-5, "10-05", 16), json!("-1-11"));
        assert_eq!(format_footage(-16, "10-05", 16), json!("-1-00"));
        assert_eq!(format_footage(-165, "10-05", 16), json!("-11-11"));
        assert_eq!(format_footage(165, "10-05", 20), json!("8-05"));

        assert_eq!(parse_footage_input(&json!(165), 16), Some(165));
        assert_eq!(parse_footage_input(&json!(10.5), 16), Some(168));
        assert_eq!(parse_footage_input(&json!("10-05"), 16), Some(165));
        assert_eq!(parse_footage_input(&json!("10-5"), 16), Some(165));
        assert_eq!(parse_footage_input(&json!("10+05"), 16), Some(165));
        assert_eq!(parse_footage_input(&json!("10+5"), 16), Some(165));
        assert_eq!(parse_footage_input(&json!("10'5\""), 16), Some(165));
        assert_eq!(parse_footage_input(&json!("10.3125"), 16), Some(165));
        assert_eq!(parse_footage_input(&json!("165"), 16), Some(165));
        assert_eq!(parse_footage_input(&json!("-11-11"), 16), Some(-165));
        assert_eq!(parse_footage_input(&json!("bad_footage"), 16), Some(0));
        assert_eq!(parse_footage_input(&json!(""), 16), None);
        assert_eq!(parse_footage_input(&Value::Null, 16), None);
    }

    /// Persist preferences to SQLite, apply updates, and serve `preferences_read` with whitelisting.
    #[test]
    fn round_trips_and_updates_preferences_in_sqlite() {
        let mut conn = Connection::open_in_memory().unwrap();
        let initial = SitePreferences::from_get_prefs_sanitized(&json!({
            "sorted_keys": [
                "hours_per_day",
                "support_local_storage",
                "timecode_framerate",
                "api_max_entities_per_page",
                "api_visible_whitelisted_prefs",
                "api_hidden_whitelisted_prefs"
            ],
            "prefs": {
                "hours_per_day": {"value": 8.0, "default_value": 10.0, "options": "float"},
                "support_local_storage": {"value": "yes", "default_value": "no", "options": ["yes", "no"]},
                "timecode_framerate": {"value": 24.0, "default_value": 24.0, "options": "float"},
                "api_max_entities_per_page": {"value": 5000, "default_value": 5000, "options": "number"},
                "api_visible_whitelisted_prefs": {"value": "hours_per_day,support_local_storage", "default_value": "", "options": "textarea"},
                "api_hidden_whitelisted_prefs": {"value": "timecode_framerate", "default_value": "", "options": "textarea"}
            },
            "ld_online": false,
            "ld_prefs": []
        }))
        .unwrap();

        let tx = conn.transaction().unwrap();
        initial.write_to_transaction(&tx).unwrap();
        tx.commit().unwrap();

        SitePreferences::apply_updates(
            &mut conn,
            &[
                ("api_max_entities_per_page".to_owned(), "250".to_owned()),
                ("support_local_storage".to_owned(), "no".to_owned()),
                ("unknown_key".to_owned(), "ignored".to_owned()),
            ],
        )
        .unwrap();

        let loaded = SitePreferences::load(&conn).unwrap();
        assert_eq!(loaded.api_max_entities_per_page(), 250);
        assert!(!loaded.prefs.contains_key("unknown_key"));

        // Empty list returns only api_visible_whitelisted_prefs, with yes/no as booleans.
        let visible = loaded.preferences_read(&[]);
        assert_eq!(visible.get("hours_per_day"), Some(&json!(8.0)));
        assert_eq!(visible.get("support_local_storage"), Some(&json!(false)));
        assert!(!visible.contains_key("timecode_framerate"));
        assert!(!visible.contains_key("api_max_entities_per_page"));

        // Named list includes hidden whitelisted prefs, omits non-whitelisted and unknown prefs.
        let named = loaded.preferences_read(&[
            "timecode_framerate".to_owned(),
            "api_max_entities_per_page".to_owned(),
            "missing".to_owned(),
        ]);
        assert_eq!(named.get("timecode_framerate"), Some(&json!(24.0)));
        assert!(!named.contains_key("api_max_entities_per_page"));
        assert!(!named.contains_key("missing"));
    }
    /// Fall back to defaults when the full and legacy preference tables are absent,
    /// and read the legacy `hours_per_day` row only when it exists.
    #[test]
    fn loads_defaults_for_absent_and_legacy_tables() {
        let conn = Connection::open_in_memory().unwrap();
        let loaded = SitePreferences::load(&conn).unwrap();
        assert_eq!(loaded.sorted_keys, vec!["enable_export_csv_api"]);
        assert_eq!(loaded.api_max_entities_per_page(), 5000);
        assert_eq!(loaded.hours_per_day(), None);

        conn.execute_batch(&format!(
            "CREATE TABLE {LEGACY_PREFS_TABLE} (name TEXT PRIMARY KEY, value REAL NOT NULL)"
        ))
        .unwrap();
        assert_eq!(SitePreferences::load(&conn).unwrap().hours_per_day(), None);

        conn.execute_batch(&format!(
            "INSERT INTO {LEGACY_PREFS_TABLE} VALUES ('hours_per_day', 7.5)"
        ))
        .unwrap();
        assert_eq!(
            SitePreferences::load(&conn).unwrap().hours_per_day(),
            Some(7.5)
        );
    }

    /// Load entries without a metadata table or rows, using metadata defaults.
    #[test]
    fn loads_entries_without_metadata() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(&format!(
            "CREATE TABLE {PREFS_DATA_TABLE} (key TEXT PRIMARY KEY, entry_json TEXT NOT NULL);
             INSERT INTO {PREFS_DATA_TABLE} VALUES
                ('api_max_entities_per_page', '{{\"value\": 7, \"options\": \"number\"}}');"
        ))
        .unwrap();
        let loaded = SitePreferences::load(&conn).unwrap();
        assert_eq!(loaded.api_max_entities_per_page(), 7);
        assert!(!loaded.ld_online);
        assert!(loaded.ld_prefs.is_empty());

        conn.execute_batch(&format!(
            "CREATE TABLE {PREFS_META_TABLE} (key TEXT PRIMARY KEY, value_json TEXT NOT NULL)"
        ))
        .unwrap();
        let loaded = SitePreferences::load(&conn).unwrap();
        assert_eq!(
            loaded.sorted_keys,
            vec!["api_max_entities_per_page", "enable_export_csv_api"]
        );
    }

    /// Report malformed or wrongly shaped stored entries and metadata instead of skipping them.
    #[test]
    fn rejects_malformed_stored_preferences() {
        let cases = [
            (
                PREFS_DATA_TABLE,
                "'api_max_entities_per_page', '{\"value\": 7'",
            ),
            (PREFS_DATA_TABLE, "'api_max_entities_per_page', '[7]'"),
            (PREFS_META_TABLE, "'sorted_keys', 'not json'"),
            (PREFS_META_TABLE, "'sorted_keys', '[1, 2]'"),
            (PREFS_META_TABLE, "'ld_online', '\"yes\"'"),
            (PREFS_META_TABLE, "'ld_prefs', '{}'"),
        ];
        for (table, values) in cases {
            let mut conn = Connection::open_in_memory().unwrap();
            let tx = conn.transaction().unwrap();
            SitePreferences::default()
                .write_to_transaction(&tx)
                .unwrap();
            tx.commit().unwrap();
            conn.execute_batch(&format!("INSERT OR REPLACE INTO {table} VALUES ({values})"))
                .unwrap();
            let error = SitePreferences::load(&conn).unwrap_err();
            assert!(
                matches!(error, rusqlite::Error::FromSqlConversionFailure(..)),
                "{table} {values}: {error:?}"
            );
            // Updates must not overwrite the malformed data with defaults.
            assert!(
                SitePreferences::apply_updates(
                    &mut conn,
                    &[("enable_export_csv_api".to_owned(), "yes".to_owned())]
                )
                .is_err()
            );
        }
    }

    /// Report SQLite read failures from the full and legacy preference tables.
    #[test]
    fn reports_database_read_failures() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(&format!(
            "CREATE TABLE {PREFS_DATA_TABLE} (key TEXT PRIMARY KEY)"
        ))
        .unwrap();
        assert!(SitePreferences::load(&conn).is_err());

        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(&format!(
            "CREATE TABLE {LEGACY_PREFS_TABLE} (name TEXT PRIMARY KEY, value);
             INSERT INTO {LEGACY_PREFS_TABLE} VALUES ('hours_per_day', 'eight');"
        ))
        .unwrap();
        assert!(matches!(
            SitePreferences::load(&conn),
            Err(rusqlite::Error::InvalidColumnType(..))
        ));
    }
}
