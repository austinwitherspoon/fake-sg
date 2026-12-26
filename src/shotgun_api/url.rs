//! Resolve local URL mutations and project paths from cloned LocalStorage records.

use rusqlite::{Connection, OptionalExtension, types::Value as SqlValue};
use serde_json::{Value, json};

use super::read::ReadError;
use crate::schema::{self, Schema};

/// Return a client-facing fault for a local URL that cannot be resolved.
fn fault(message: impl Into<String>) -> ReadError {
    ReadError::Fault(message.into())
}

/// Return the physical columns needed to read a storage name and its platform roots.
fn storage_columns(schema: &Schema) -> Result<[&str; 4], ReadError> {
    let storage = schema
        .entities
        .get("LocalStorage")
        .ok_or_else(|| fault("LocalStorage schema is unavailable"))?;
    let columns = ["code", "linux_path", "mac_path", "windows_path"].map(|name| {
        storage
            .fields
            .get(name)
            .and_then(|field| field.storage.scalar_column())
    });
    match columns {
        [Some(code), Some(linux), Some(mac), Some(windows)] => Ok([code, linux, mac, windows]),
        _ => Err(fault("LocalStorage path storage is unavailable")),
    }
}

/// Normalize separators while retaining an absolute Unix or UNC prefix.
fn normalized_path(path: &str) -> String {
    let path = path.replace('\\', "/");
    let prefix = if path.starts_with("//") {
        "//"
    } else if path.starts_with('/') {
        "/"
    } else {
        ""
    };
    let parts = path
        .split('/')
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>();
    let mut result = format!("{prefix}{}", parts.join("/"));
    if path.ends_with('/') && !result.ends_with('/') {
        result.push('/');
    }
    result
}

/// Join a relative path to one platform's root using that platform's separators.
fn platform_path(root: Option<String>, relative: &str, windows: bool) -> Option<String> {
    root.filter(|root| !root.is_empty()).map(|root| {
        let separator = if windows { '\\' } else { '/' };
        let root = root.trim_end_matches(['/', '\\']);
        let relative = if windows {
            relative.replace('/', "\\")
        } else {
            relative.to_owned()
        };
        format!("{root}{separator}{relative}")
    })
}

/// Refresh a stored local URL from its LocalStorage row, including retired storage.
pub(super) fn materialize(
    schema: &Schema,
    database: &Connection,
    mut value: Value,
) -> Result<Value, ReadError> {
    if value.get("link_type").and_then(Value::as_str) != Some("local") {
        return Ok(value);
    }
    let storage_id = value
        .get("local_storage")
        .and_then(|storage| storage.get("id"))
        .and_then(Value::as_i64)
        .ok_or_else(|| fault("Stored local URL has no LocalStorage identity"))?;
    let relative = value
        .get("relative_path")
        .and_then(Value::as_str)
        .ok_or_else(|| fault("Stored local URL has no relative path"))?
        .to_owned();
    let columns = storage_columns(schema)?.map(schema::quote);
    let row: Option<[Option<String>; 4]> = database
        .query_row(
            &format!(
                "SELECT {}, {}, {}, {} FROM \"LocalStorage\" WHERE id = ?1",
                columns[0], columns[1], columns[2], columns[3]
            ),
            [storage_id],
            |row| Ok([row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?]),
        )
        .optional()?;
    let [name, linux, mac, windows] =
        row.ok_or_else(|| fault("Stored local URL references missing LocalStorage"))?;
    let object = value
        .as_object_mut()
        .ok_or_else(|| fault("Invalid stored local URL"))?;
    object.insert(
        "local_storage".into(),
        json!({"type": "LocalStorage", "id": storage_id, "name": name}),
    );
    object.insert(
        "local_path_linux".into(),
        json!(platform_path(linux, &relative, false)),
    );
    object.insert(
        "local_path_mac".into(),
        json!(platform_path(mac, &relative, false)),
    );
    object.insert(
        "local_path_windows".into(),
        json!(platform_path(windows, &relative, true)),
    );
    object.remove("local_path");
    object.remove("url");
    Ok(value)
}

/// Return the name a stored link is shown by.
///
/// Reads name an unnamed local file by its last path part, but its Attachment
/// and its events go by the whole path inside the storage.
pub(super) fn link_name(stored: &Value) -> Option<&str> {
    let text = |key: &str| stored.get(key).and_then(Value::as_str);
    let name = text("name");
    let path = text("relative_path").filter(|_| text("link_type") == Some("local"));
    match path {
        Some(path) if name.is_none() || name == path.trim_end_matches('/').rsplit('/').next() => {
            Some(path)
        }
        _ => name,
    }
}

/// Build the fault for a missing or malformed part of a URL value.
///
/// `method` is the API call being served, and `part` names what was being read:
/// `url`, or `relative_path` for a path that breaks its own rules.
pub(super) fn invalid_part(method: &str, part: &str, key: &str, value: &Value) -> ReadError {
    fault(format!(
        "API {method}() invalid/missing {part} hash string '{key}':\n{}",
        super::read::ruby_value(value)
    ))
}

/// Reject keys that a URL value can't hold, naming the first one.
pub(super) fn check_keys(method: &str, value: &Value) -> Result<(), ReadError> {
    let unknown = value.as_object().and_then(|object| {
        object.keys().find(|key| {
            !matches!(
                key.as_str(),
                "url"
                    | "name"
                    | "content_type"
                    | "link_type"
                    | "local_path"
                    | "storage"
                    | "relative_path"
                    | "local_storage"
                    | "local_path_linux"
                    | "local_path_mac"
                    | "local_path_windows"
                    | "id"
                    | "type"
            )
        })
    });
    match unknown {
        Some(key) => Err(fault(format!(
            "API {method}() unrecognized '{key}' key:\n{}",
            super::read::ruby_value(value)
        ))),
        None => Ok(()),
    }
}

/// Tell whether a URL value names a local file, by its path or by a storage and relative path.
pub(super) fn is_local(value: &Value) -> bool {
    value.get("local_path").is_some() || value.get("local_storage").is_some()
}

/// Read a link's `local_storage` and `relative_path`, returning the storage's ID and the path.
///
/// The storage is found among active ones by `id`, or by `name` without one.
/// The path must use single forward slashes and not start with one.
fn storage_path(
    schema: &Schema,
    database: &Connection,
    value: &Value,
    method: &str,
) -> Result<(i64, String), ReadError> {
    let storage = value
        .get("local_storage")
        .and_then(Value::as_object)
        .ok_or_else(|| invalid_part(method, "url", "local_storage", value))?;
    let relative = value
        .get("relative_path")
        .ok_or_else(|| invalid_part(method, "url", "relative_path", value))?
        .as_str()
        .filter(|path| {
            !path.is_empty()
                && !path.starts_with('/')
                && !path.contains("//")
                && !path.contains('\\')
        })
        .ok_or_else(|| invalid_part(method, "relative_path", "relative_path", value))?;
    let code = schema::quote(storage_columns(schema)?[0]);
    let id = storage.get("id").and_then(Value::as_i64);
    let name = storage
        .get("name")
        .and_then(Value::as_str)
        .filter(|_| id.is_none());
    let found: Option<i64> = if storage.get("type").and_then(Value::as_str) == Some("LocalStorage")
    {
        database
            .query_row(
                &format!(
                    "SELECT id FROM \"LocalStorage\" s WHERE (id = ?1 OR {code} = ?2) \
                         AND NOT EXISTS (SELECT 1 FROM _fake_sg_retired_entities r \
                         WHERE r.entity_type = 'LocalStorage' AND r.entity_id = s.id) \
                         ORDER BY id LIMIT 1"
                ),
                (id, name),
                |row| row.get(0),
            )
            .optional()?
    } else {
        None
    };
    match found {
        Some(id) => Ok((id, relative.to_owned())),
        // The source reports the create fault of the link's Attachment for updates too.
        None => Err(super::fault::crud_failure(
            method,
            6,
            "Invalid field value, update failed [5 - Update failed for [Attachment.local_storage]: Value is not legal.]".to_owned(),
        )),
    }
}

/// Find the live storage whose root is the longest match for a full path.
///
/// Returns its ID and the path within it. An `explicit_storage` is used as it
/// is, with the whole path.
fn matching_storage(
    schema: &Schema,
    database: &Connection,
    path: &str,
    explicit_storage: Option<i64>,
    method: &str,
) -> Result<(i64, String), ReadError> {
    let path_normalized = normalized_path(path);
    let columns = storage_columns(schema)?.map(schema::quote);
    let mut statement = database.prepare(&format!(
        "SELECT id, {}, {}, {}, {} FROM \"LocalStorage\" s \
         WHERE NOT EXISTS (SELECT 1 FROM _fake_sg_retired_entities r WHERE r.entity_type = 'LocalStorage' AND r.entity_id = s.id) \
         ORDER BY id",
        columns[0], columns[1], columns[2], columns[3]
    ))?;
    let mut rows = statement.query([])?;
    let mut selected: Option<(usize, i64, String)> =
        explicit_storage.map(|id| (usize::MAX, id, path_normalized.clone()));
    while explicit_storage.is_none()
        && let Some(row) = rows.next()?
    {
        let id: i64 = row.get(0)?;
        for index in 2..=4 {
            let root: Option<String> = row.get(index)?;
            let Some(root) = root.filter(|root| !root.is_empty()) else {
                continue;
            };
            let root = normalized_path(&root);
            let root = if root == "/" {
                root
            } else {
                root.trim_end_matches('/').to_owned()
            };
            if root.is_empty() || path_normalized.len() <= root.len() {
                continue;
            }
            let Some(prefix) = path_normalized.get(..root.len()) else {
                continue;
            };
            let matches = if index == 4 {
                prefix.eq_ignore_ascii_case(&root)
            } else {
                prefix == root
            };
            let boundary = if root == "/" {
                Some(root.len())
            } else if path_normalized.as_bytes().get(root.len()) == Some(&b'/') {
                Some(root.len() + 1)
            } else {
                None
            };
            if matches
                && let Some(relative_start) = boundary
                && selected
                    .as_ref()
                    .is_none_or(|(length, _, _)| root.len() > *length)
            {
                selected = Some((root.len(), id, path_normalized[relative_start..].to_owned()));
            }
        }
    }
    selected
        .map(|(_, storage_id, relative)| (storage_id, relative))
        .ok_or_else(|| {
            fault(format!(
                "API {method}() CRUD ERROR #6: Create failed for [Attachment]: Path {path} doesn't match any defined Local Storage."
            ))
        })
}

/// Validate a local URL, find its storage, and build its stored value.
///
/// A `local_path` belongs to the live storage with the longest matching root;
/// without one, `local_storage` and `relative_path` name the file directly.
pub(super) fn local_value(
    schema: &Schema,
    database: &Connection,
    value: &Value,
    explicit_storage: Option<i64>,
    method: &str,
) -> Result<SqlValue, ReadError> {
    let object = value
        .as_object()
        .ok_or_else(|| fault("URL mutations require a URL object or null"))?;
    check_keys(method, value)?;
    let invalid = |key| invalid_part(method, "url", key, value);
    let optional_string = |key| match object.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => Ok(Some(value.as_str())),
        _ => Err(invalid(key)),
    };
    let name = optional_string("name")?;
    let content_type = optional_string("content_type")?;
    let (storage_id, relative) = if object.contains_key("local_path") {
        let path = object
            .get("local_path")
            .and_then(Value::as_str)
            .filter(|path| !path.is_empty())
            .ok_or_else(|| invalid("local_path"))?;
        matching_storage(schema, database, path, explicit_storage, method)?
    } else {
        storage_path(schema, database, value, method)?
    };
    let basename = relative
        .trim_end_matches('/')
        .rsplit('/')
        .next()
        .filter(|name| !name.is_empty())
        .ok_or_else(|| invalid("local_path"))?;
    let name = name.filter(|name| !name.is_empty()).unwrap_or(basename);
    let content_type = match content_type.filter(|value| !value.is_empty()) {
        Some(value) => Some(value.to_owned()),
        None => {
            let extension = basename
                .rsplit_once('.')
                .map(|(_, extension)| extension.to_ascii_lowercase());
            let guessed = match extension.as_deref() {
                Some("exr") => Some("image/exr"),
                Some("dpx") => Some("image/dpx"),
                Some("gz") => Some("application/x-gzip"),
                _ => mime_guess::from_path(basename).first_raw(),
            };
            guessed.map(str::to_owned).or_else(|| {
                basename
                    .rsplit_once('.')
                    .filter(|(_, extension)| !extension.is_empty())
                    .map(|_| "application/octet-stream".to_owned())
            })
        }
    };
    let local = json!({
        "content_type": content_type, "link_type": "local", "name": name,
        "local_storage": {"type": "LocalStorage", "id": storage_id},
        "relative_path": relative,
    });
    Ok(SqlValue::Text(
        materialize(schema, database, local)?.to_string(),
    ))
}
