//! Copy Shotgun schema metadata into a new SQLite database without copying records.
//!
//! The official API supplies field definitions; the web application's schema
//! supplements them with hidden fields and relationship metadata.

use std::{collections::BTreeSet, error::Error, io, path::Path, time::Duration};

use reqwest::{Url, blocking::Client, header::COOKIE, redirect::Policy};
use serde_json::{Map, Value, json};

use crate::schema::{self, Entity, Field, Schema};

mod connections;

/// Credentials for either of the authentication methods supported by Shotgun.
pub enum Credentials {
    Script { name: String, key: String },
    User { login: String, password: String },
}

/// Select one complete credential pair and reject empty, incomplete, or mixed pairs.
pub fn credentials(
    script_name: Option<String>,
    api_key: Option<String>,
    login: Option<String>,
    password: Option<String>,
) -> Result<Credentials, &'static str> {
    match (script_name, api_key, login, password) {
        (Some(name), Some(key), None, None) if !name.is_empty() && !key.is_empty() => {
            Ok(Credentials::Script { name, key })
        }
        (None, None, Some(login), Some(password)) if !login.is_empty() && !password.is_empty() => {
            Ok(Credentials::User { login, password })
        }
        _ => Err("provide either a script name and API key or a login and password"),
    }
}

/// Clone schema into a new file, returning warnings for computed or unknown fields.
///
/// The destination must not already exist. Network, authentication, schema,
/// and database errors are returned without leaving a partial destination file.
pub fn clone_schema(
    server: &str,
    output: &Path,
    credentials: &Credentials,
) -> Result<Vec<String>, Box<dyn Error + Send + Sync>> {
    if output.exists() {
        return Err(
            io::Error::new(io::ErrorKind::AlreadyExists, "output file already exists").into(),
        );
    }
    let (schema, warnings) = fetch_schema(server, credentials)?;
    schema.write(output)?;
    Ok(warnings)
}

/// Fetch and infer the complete schema in memory without creating a database.
///
/// Return the schema and warnings; authentication, transport, and malformed
/// schema failures are reported without exposing supplied credentials.
pub fn fetch_schema(
    server: &str,
    credentials: &Credentials,
) -> schema::Result<(Schema, Vec<String>)> {
    let mut base = Url::parse(server)?;
    if !matches!(base.scheme(), "http" | "https")
        || base.host_str().is_none()
        || !base.username().is_empty()
        || base.password().is_some()
        || base.query().is_some()
        || base.fragment().is_some()
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "server URL must be an HTTP(S) URL without credentials, query, or fragment",
        )
        .into());
    }
    if !base.path().ends_with('/') {
        base.set_path(&format!("{}/", base.path()));
    }
    let client = Client::builder()
        .redirect(Policy::none())
        .timeout(Duration::from_secs(120))
        .build()?;
    let auth = match credentials {
        Credentials::Script { name, key } => json!({"script_name": name, "script_key": key}),
        Credentials::User { login, password } => {
            json!({"user_login": login, "user_password": password})
        }
    };
    let api_url = base.join("api3/json")?;
    let official = rpc(&client, &api_url, "schema_read", &auth)?;
    let entities = rpc(&client, &api_url, "schema_entity_read", &auth)?;
    let token_result = rpc(&client, &api_url, "get_session_token", &auth)?;
    let token = token_result
        .get("session_id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| io::Error::other("get_session_token did not return a session_id"))?;
    let response = client
        .get(base.join("page/reload_schema")?)
        .header(COOKIE, format!("_session_id={token}"))
        .send()
        .map_err(reqwest::Error::without_url)?;
    if !response.status().is_success() {
        return Err(io::Error::other(format!(
            "reload_schema failed with HTTP {}",
            response.status()
        ))
        .into());
    }
    let javascript: Value = response.json().map_err(reqwest::Error::without_url)?;
    let schema = javascript
        .get("schema")
        .ok_or_else(|| io::Error::other("reload_schema response is missing schema"))?;

    parse_schema(&official, &entities, schema)
}

/// Send an authenticated JSON-RPC call and report HTTP or API faults explicitly.
fn rpc(
    client: &Client,
    url: &Url,
    method: &str,
    auth: &Value,
) -> Result<Value, Box<dyn Error + Send + Sync>> {
    let response = client
        .post(url.clone())
        .json(&json!({"method_name": method, "params": [auth]}))
        .send()
        .map_err(reqwest::Error::without_url)?;
    if !response.status().is_success() {
        return Err(
            io::Error::other(format!("{method} failed with HTTP {}", response.status())).into(),
        );
    }
    let response: Value = response.json().map_err(reqwest::Error::without_url)?;
    if response
        .get("exception")
        .is_some_and(|value| !value.is_null() && value != false)
    {
        let code = response
            .get("error_code")
            .and_then(Value::as_i64)
            .map(|code| code.to_string())
            .unwrap_or_else(|| "unknown".into());
        let mut message = response
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("no message supplied")
            .to_owned();
        if let Some(values) = auth.as_object() {
            for value in values
                .values()
                .filter_map(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                message = message.replace(value, "[redacted]");
            }
        }
        return Err(io::Error::other(format!(
            "{method} returned a Shotgun API fault (code {code}): {message}"
        ))
        .into());
    }
    if let Some(result) = response.get("results") {
        Ok(result.clone())
    } else if method == "get_session_token" && response.get("session_id").is_some() {
        Ok(response)
    } else {
        Err(io::Error::other(format!("{method} response is missing results")).into())
    }
}

/// Read a JSON object or reject malformed server responses rather than dropping fields.
fn object<'a>(value: &'a Value, label: &str) -> Result<&'a Map<String, Value>, io::Error> {
    value
        .as_object()
        .ok_or_else(|| io::Error::other(format!("{label} must be an object")))
}

/// Return the official wrapped value, if one is present.
fn official_value<'a>(field: &'a Value, name: &str) -> Option<&'a Value> {
    field.get(name)?.get("value")
}

/// Find a unique physical column name even when server field names differ only by case.
fn column_name(preferred: &str, used: &mut BTreeSet<String>) -> String {
    let mut name = preferred.to_owned();
    while !used.insert(name.to_ascii_lowercase()) {
        name.push('_');
    }
    name
}

/// Identify fields whose values are computed rather than stored.
fn is_computed(data_type: &str, javascript: Option<&Value>) -> bool {
    matches!(data_type, "summary" | "calculated" | "pivot_column")
        || javascript.is_some_and(|v| {
            v.get("query").is_some_and(|q| !q.is_null())
                || v.get("is_derived").and_then(Value::as_bool) == Some(true)
                || v.get("is_aggregate").and_then(Value::as_bool) == Some(true)
        })
}

/// Build a complete in-memory schema from both server metadata sources.
fn parse_schema(
    official: &Value,
    official_entities: &Value,
    javascript: &Value,
) -> schema::Result<(Schema, Vec<String>)> {
    let official = object(official, "schema_read result")?;
    let official_entities = object(official_entities, "schema_entity_read result")?;
    let js_entities = object(
        javascript
            .get("entity_types")
            .ok_or_else(|| io::Error::other("JavaScript schema is missing entity_types"))?,
        "JavaScript entity_types",
    )?;
    let js_fields = object(
        javascript
            .get("entity_fields")
            .ok_or_else(|| io::Error::other("JavaScript schema is missing entity_fields"))?,
        "JavaScript entity_fields",
    )?;
    if official.is_empty()
        || official_entities.is_empty()
        || js_entities.is_empty()
        || js_fields.is_empty()
    {
        return Err(io::Error::other("server returned an empty schema").into());
    }
    let all_entities: BTreeSet<&str> = official
        .keys()
        .chain(official_entities.keys())
        .chain(js_entities.keys())
        .chain(js_fields.keys())
        .map(String::as_str)
        .collect();
    let mut warnings = Vec::new();
    let mut schema = Schema::default();
    let mut table_names = BTreeSet::from([
        "_fake_sg_entities".to_owned(),
        "_fake_sg_display_columns".to_owned(),
    ]);
    for entity in all_entities {
        if entity.is_empty()
            || entity.to_ascii_lowercase().starts_with("sqlite_")
            || !table_names.insert(entity.to_ascii_lowercase())
        {
            return Err(io::Error::other(format!(
                "entity name {entity:?} conflicts with SQLite or internal tables"
            ))
            .into());
        }
        let official_fields = match official.get(entity) {
            Some(value) => object(value, "official entity fields")?,
            None => &Map::new(),
        };
        let js_entity_fields = match js_fields.get(entity) {
            Some(value) => object(value, "JavaScript entity fields")?,
            None => &Map::new(),
        };
        let mut entity_schema = Entity {
            official_schema: official_entities.get(entity).cloned(),
            javascript_schema: js_entities.get(entity).cloned(),
            ..Entity::default()
        };
        let names: BTreeSet<&str> = official_fields
            .keys()
            .chain(js_entity_fields.keys())
            .map(String::as_str)
            .collect();
        let mut used = BTreeSet::from(["id".to_owned()]);
        // Reserve original names before assigning suffixed entity-reference columns.
        used.extend(names.iter().map(|name| name.to_ascii_lowercase()));
        for name in names {
            let api = official_fields.get(name);
            let js = js_entity_fields.get(name);
            if let Some(value) = api {
                object(value, "official field")?;
            }
            if let Some(value) = js {
                object(value, "JavaScript field")?;
            }
            let data_type = api
                .and_then(|v| official_value(v, "data_type"))
                .and_then(Value::as_str)
                .or_else(|| js.and_then(|v| v.get("data_type")).and_then(Value::as_str))
                .ok_or_else(|| {
                    io::Error::other(format!("field {entity}.{name} has no data type"))
                })?;
            let computed = is_computed(data_type, js);
            let mut value_column = None;
            let mut type_column = None;
            let mut id_column = None;
            if name.eq_ignore_ascii_case("id") {
                value_column = Some("id".to_owned());
            } else if computed {
                warnings.push(format!("{entity}.{name} is computed; its metadata is preserved but it has no stored column"));
            } else if data_type == "entity" {
                let kind = column_name(&format!("{name}__type"), &mut used);
                let id = column_name(&format!("{name}__id"), &mut used);
                type_column = Some(kind);
                id_column = Some(id);
            } else if data_type != "multi_entity" {
                if schema::scalar_type(data_type).is_none() {
                    warnings.push(format!(
                        "{entity}.{name} has unknown type {data_type}; stored as TEXT"
                    ));
                }
                value_column = Some(name.to_owned());
            }
            let display_name = api
                .and_then(|v| official_value(v, "name"))
                .and_then(Value::as_str)
                .or_else(|| {
                    js.and_then(|v| v.get("display_name"))
                        .and_then(Value::as_str)
                });
            let description = api
                .and_then(|v| official_value(v, "description"))
                .and_then(Value::as_str)
                .or_else(|| {
                    js.and_then(|v| v.get("description"))
                        .and_then(Value::as_str)
                });
            entity_schema.fields.insert(
                name.to_owned(),
                Field {
                    display_column_id: js.and_then(|v| v.get("id")).and_then(Value::as_i64),
                    data_type: data_type.to_owned(),
                    display_name: display_name.map(str::to_owned),
                    description: description.map(str::to_owned),
                    value_column,
                    entity_type_column: type_column,
                    entity_id_column: id_column,
                    official_schema: api.cloned(),
                    javascript_schema: js.cloned(),
                    inferred_schema: None,
                },
            );
        }
        schema.entities.insert(entity.to_owned(), entity_schema);
    }
    connections::create_hidden_connections(&mut schema, &mut warnings)?;
    Ok((schema, warnings))
}

#[cfg(test)]
mod tests {
    //! Verify that the clone's in-memory schema survives SQLite round trips.

    use super::*;
    use rusqlite::Connection;

    /// Build a small schema with raw metadata, inferred links, and computed fields.
    fn sample_schema() -> Schema {
        let official = json!({
            "Project": {
                "id": {"data_type": {"value": "number"}},
                "name": {"data_type": {"value": "text"}, "description": {"value": "Example"}},
                "members": {"data_type": {"value": "multi_entity"}},
                "owner": {"data_type": {"value": "entity"}},
                "summary": {"data_type": {"value": "summary"}}
            }
        });
        let entities = json!({"Project": {"name": {"value": "Project"}}});
        let javascript = json!({
            "entity_types": {"Project": {"name": "Project"}, "Hidden": {"name": "Hidden"}},
            "entity_fields": {
                "Project": {
                    "members": {"id": 8, "data_type": "multi_entity", "allowed_entity_types": ["Hidden"], "custom": {"nested": [null, true, 1.5]}},
                    "owner": {"id": 9, "data_type": "entity", "allowed_entity_types": ["Hidden"]}
                },
                "Hidden": {}
            }
        });
        let (schema, warnings) = parse_schema(&official, &entities, &javascript).unwrap();
        assert!(warnings.iter().any(|warning| warning.contains("summary")));
        schema
    }

    /// Compare the pre-write model with a freshly loaded model, including inferred metadata.
    #[test]
    fn schema_round_trips_through_sqlite() {
        let schema = sample_schema();
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("schema.sqlite");
        let before = format!("{schema:#?}");
        schema.write(&path).unwrap();
        let loaded = Schema::load(&path).unwrap();
        assert_eq!(schema, loaded);
        assert_eq!(before, format!("{loaded:#?}"));
        assert!(
            loaded
                .entities
                .keys()
                .any(|name| name.starts_with("FakeSg_Project_members_"))
        );
    }

    /// Reject malformed stored metadata and entity tables instead of loading partial schemas.
    #[test]
    fn schema_loading_rejects_corruption_without_creating_files() {
        let directory = tempfile::tempdir().unwrap();
        let missing = directory.path().join("missing.sqlite");
        assert!(Schema::load(&missing).is_err());
        assert!(!missing.exists());
        let path = directory.path().join("schema.sqlite");
        sample_schema().write(&path).unwrap();
        let database = Connection::open(&path).unwrap();
        database.execute("UPDATE _fake_sg_display_columns SET javascript_schema='not json' WHERE entity_type='Project' AND name='owner'", []).unwrap();
        assert!(Schema::load(&path).is_err());
        database.execute("UPDATE _fake_sg_display_columns SET javascript_schema=NULL WHERE entity_type='Project' AND name='owner'", []).unwrap();
        database
            .execute_batch("ALTER TABLE Project RENAME COLUMN owner__id TO missing_owner")
            .unwrap();
        assert!(Schema::load(&path).is_err());
    }
}
