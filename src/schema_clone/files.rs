//! Download Attachment files, static thumbnails, and filmstrips while cloning records.
//!
//! The clone keeps original URLs when a download fails or a SQLite download
//! exceeds its size limit. Successful files are stored using the same storage
//! abstraction as uploads, and their API field values point at fake-sg routes.

use std::{
    collections::BTreeSet,
    io::{Read, Write},
};

use reqwest::{Url, blocking::Response, header::COOKIE};
use rusqlite::{Transaction, params};
use serde_json::Value;

use crate::{
    file_storage::{Contents, FileStorage},
    schema::{self, FieldStorage, Schema},
};

use super::Source;

enum DownloadError {
    TooLarge,
    Failed(String),
}

/// Download all cloneable files referenced by copied records and rewrite their URLs.
pub(super) fn download(
    source: &Source,
    schema: &Schema,
    database: &Transaction<'_>,
    storage: &FileStorage,
) -> schema::Result<Vec<String>> {
    let mut warnings = Vec::new();
    if let Err(error) = crate::file_storage::ensure_tables(database) {
        return Err(error.into());
    }
    let token = match source.rpc("get_session_token", None) {
        Ok(value) => value
            .get("session_id")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .map(str::to_owned),
        Err(error) => {
            warnings.push(format!(
                "could not get a source session for file downloads: {error}"
            ));
            None
        }
    };
    let mut downloaded_thumbnails = BTreeSet::new();
    if let (Some(token), Some(attachment)) = (token.as_deref(), schema.entities.get("Attachment")) {
        download_attachments(
            source,
            schema,
            attachment,
            database,
            storage,
            token,
            &mut warnings,
        )?;
    }
    download_image_fields(
        source,
        schema,
        database,
        storage,
        &mut downloaded_thumbnails,
        &mut warnings,
    )?;
    if let Some(token) = token.as_deref() {
        download_filmstrip_fields(
            source,
            schema,
            database,
            storage,
            token,
            &mut downloaded_thumbnails,
            &mut warnings,
        )?;
    }
    Ok(warnings)
}

/// Download each copied Attachment whose `this_file` value is an uploaded file.
fn download_attachments(
    source: &Source,
    schema: &Schema,
    attachment: &schema::Entity,
    database: &Transaction<'_>,
    storage: &FileStorage,
    token: &str,
    warnings: &mut Vec<String>,
) -> schema::Result<()> {
    let Some(column) = attachment
        .fields
        .get("this_file")
        .and_then(|field| field.storage.scalar_column())
    else {
        return Ok(());
    };
    let table = schema::quote("Attachment");
    let column = schema::quote(column);
    let query =
        format!("SELECT id, CAST({column} AS TEXT) FROM {table} WHERE {column} IS NOT NULL");
    let rows = {
        let mut statement = database.prepare(&query)?;
        statement
            .query_map([], |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
            })?
            .collect::<Result<Vec<_>, _>>()?
    };
    for (id, serialized) in rows {
        let Ok(mut file_value) = serde_json::from_str::<Value>(&serialized) else {
            continue;
        };
        if file_value.get("link_type").and_then(Value::as_str) != Some("upload") {
            continue;
        }
        let url = source.base.join(&format!("file_serve/attachment/{id}"))?;
        match download_response(source, &url, Some(token), storage) {
            Ok((content_type, contents)) => {
                storage.store_attachment(database, id, &content_type, contents)?;
                rewrite_file_urls(schema, database, id)?;
                rewrite_upload_url(&mut file_value, id);
                database.execute(
                    &format!("UPDATE {table} SET {column} = ?1 WHERE id = ?2"),
                    params![serde_json::to_string(&file_value)?, id],
                )?;
            }
            Err(error) => warnings.push(format!(
                "could not download Attachment {id}: {}",
                error.message()
            )),
        }
    }
    Ok(())
}

/// Download `image` fields with a static API-image URL and store each thumbnail ID once.
fn download_image_fields(
    source: &Source,
    schema: &Schema,
    database: &Transaction<'_>,
    storage: &FileStorage,
    downloaded: &mut BTreeSet<i64>,
    warnings: &mut Vec<String>,
) -> schema::Result<()> {
    for (entity_type, entity) in &schema.entities {
        let Some(column) = entity
            .fields
            .get("image")
            .and_then(|field| field.storage.scalar_column())
        else {
            continue;
        };
        let rows = read_string_field(database, entity_type, column)?;
        for (entity_id, image) in rows {
            let Some(image) = image else {
                continue;
            };
            if image.contains("/images/status/transient/") {
                continue;
            }
            let Ok(url) = source.base.join(&image) else {
                warnings.push(format!(
                    "could not parse {entity_type} {entity_id} image URL"
                ));
                continue;
            };
            let Some(thumbnail_id) = api_image_id(&url) else {
                continue;
            };
            if downloaded.contains(&thumbnail_id) {
                rewrite_field(
                    database,
                    entity_type,
                    column,
                    entity_id,
                    &format!("/_fake_sg/thumbnail/api_image/{thumbnail_id}"),
                )?;
                continue;
            }
            match download_response(source, &url, None, storage) {
                Ok((content_type, contents)) => {
                    storage.store_thumbnail(
                        database,
                        Some(thumbnail_id),
                        (entity_type, entity_id),
                        false,
                        &content_type,
                        Some(contents),
                    )?;
                    downloaded.insert(thumbnail_id);
                    rewrite_field(
                        database,
                        entity_type,
                        column,
                        entity_id,
                        &format!("/_fake_sg/thumbnail/api_image/{thumbnail_id}"),
                    )?;
                }
                Err(error) => warnings.push(format!(
                    "could not download {entity_type} {entity_id} image: {}",
                    error.message()
                )),
            }
        }
    }
    Ok(())
}

/// Download `filmstrip_image` fields with their entity and thumbnail IDs.
fn download_filmstrip_fields(
    source: &Source,
    schema: &Schema,
    database: &Transaction<'_>,
    storage: &FileStorage,
    token: &str,
    downloaded: &mut BTreeSet<i64>,
    warnings: &mut Vec<String>,
) -> schema::Result<()> {
    for (entity_type, entity) in &schema.entities {
        let Some(column) = entity
            .fields
            .get("filmstrip_image")
            .and_then(|field| field.storage.scalar_column())
        else {
            continue;
        };
        let rows = read_string_field(database, entity_type, column)?;
        for (entity_id, image) in rows {
            let Some(image) = image else {
                continue;
            };
            let Ok(url) = source.base.join(&image) else {
                warnings.push(format!(
                    "could not parse {entity_type} {entity_id} filmstrip URL"
                ));
                continue;
            };
            let Some((owner_type, owner_id, thumbnail_id)) =
                filmstrip_identity(&url, entity_type, entity_id)
            else {
                continue;
            };
            if downloaded.contains(&thumbnail_id) {
                rewrite_field(
                    database,
                    entity_type,
                    column,
                    entity_id,
                    &format!(
                        "/_fake_sg/thumbnail/filmstrip/{owner_type}/{owner_id}?{thumbnail_id}"
                    ),
                )?;
                continue;
            }
            match download_response(source, &url, Some(token), storage) {
                Ok((content_type, contents)) => {
                    storage.store_thumbnail(
                        database,
                        Some(thumbnail_id),
                        (&owner_type, owner_id),
                        true,
                        &content_type,
                        Some(contents),
                    )?;
                    downloaded.insert(thumbnail_id);
                    rewrite_field(
                        database,
                        entity_type,
                        column,
                        entity_id,
                        &format!(
                            "/_fake_sg/thumbnail/filmstrip/{owner_type}/{owner_id}?{thumbnail_id}"
                        ),
                    )?;
                }
                Err(error) => warnings.push(format!(
                    "could not download {entity_type} {entity_id} filmstrip: {}",
                    error.message()
                )),
            }
        }
    }
    Ok(())
}

/// Read a nullable string field and its owning entity IDs.
fn read_string_field(
    database: &Transaction<'_>,
    entity_type: &str,
    column: &str,
) -> schema::Result<Vec<(i64, Option<String>)>> {
    let table = schema::quote(entity_type);
    let column = schema::quote(column);
    let query =
        format!("SELECT id, CAST({column} AS TEXT) FROM {table} WHERE {column} IS NOT NULL");
    let mut statement = database.prepare(&query)?;
    Ok(statement
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<Result<Vec<_>, _>>()?)
}

/// Send a GET request, attach the session cookie only to the source origin, and stream its body.
fn download_response(
    source: &Source,
    url: &Url,
    token: Option<&str>,
    storage: &FileStorage,
) -> Result<(String, Contents), DownloadError> {
    let mut request = source.client.get(url.clone());
    if url.origin() == source.base.origin()
        && let Some(token) = token
    {
        request = request.header(COOKIE, format!("_session_id={token}"));
    }
    let response = request
        .send()
        .map_err(|error| DownloadError::Failed(error.without_url().to_string()))?;
    if !response.status().is_success() {
        return Err(DownloadError::Failed(format!("HTTP {}", response.status())));
    }
    let content_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("application/octet-stream")
        .to_owned();
    match storage {
        FileStorage::Sqlite => sqlite_contents(response).map(|bytes| (content_type, bytes)),
        FileStorage::Directory(_) => {
            let mut temporary = storage
                .temporary_file()
                .map_err(|error| DownloadError::Failed(error.to_string()))?
                .ok_or_else(|| DownloadError::Failed("no temporary file available".into()))?;
            let mut response = response;
            response
                .copy_to(temporary.as_file_mut())
                .map_err(|error| DownloadError::Failed(error.without_url().to_string()))?;
            temporary
                .as_file_mut()
                .flush()
                .map_err(|error| DownloadError::Failed(error.to_string()))?;
            Ok((content_type, Contents::File(temporary.into_temp_path())))
        }
    }
}

/// Read at most the SQLite file limit plus one byte before deciding whether to store the file.
fn sqlite_contents(response: Response) -> Result<Contents, DownloadError> {
    use crate::file_storage::SQLITE_FILE_LIMIT;

    if response
        .content_length()
        .is_some_and(|length| length > SQLITE_FILE_LIMIT as u64)
    {
        return Err(DownloadError::TooLarge);
    }
    let mut bytes = Vec::new();
    response
        .take((SQLITE_FILE_LIMIT + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|error| DownloadError::Failed(error.to_string()))?;
    if bytes.len() > SQLITE_FILE_LIMIT {
        return Err(DownloadError::TooLarge);
    }
    Ok(Contents::Bytes(bytes))
}

/// Parse the ID from `/thumbnail/api_image/<id>` paths.
fn api_image_id(url: &Url) -> Option<i64> {
    let segments: Vec<_> = url.path_segments()?.collect();
    let index = segments
        .iter()
        .rposition(|segment| *segment == "api_image")?;
    segments.get(index + 1)?.parse().ok()
}

/// Parse a filmstrip owner and thumbnail ID from the source URL.
fn filmstrip_identity(url: &Url, field_entity: &str, field_id: i64) -> Option<(String, i64, i64)> {
    let segments: Vec<_> = url.path_segments()?.collect();
    let index = segments
        .iter()
        .rposition(|segment| *segment == "filmstrip")?;
    let owner_type = segments.get(index + 1).copied().unwrap_or(field_entity);
    let owner_id = segments
        .get(index + 2)
        .and_then(|value| value.parse().ok())
        .unwrap_or(field_id);
    let query = url.query()?;
    let thumbnail_id = query
        .split('&')
        .next()?
        .rsplit_once('=')
        .map_or(query, |(_, value)| value)
        .parse()
        .ok()?;
    Some((owner_type.to_owned(), owner_id, thumbnail_id))
}

/// Replace an uploaded file URL in a JSON value when it names the Attachment ID.
fn rewrite_upload_url(value: &mut Value, attachment_id: i64) {
    match value {
        Value::Array(values) => {
            for value in values {
                rewrite_upload_url(value, attachment_id);
            }
        }
        Value::Object(object) => {
            if object.get("link_type").and_then(Value::as_str) == Some("upload")
                && let Some(url) = object.get_mut("url")
                && url.as_str().and_then(upload_url_id) == Some(attachment_id)
            {
                *url = Value::String(format!("/_fake_sg/upload/{attachment_id}"));
            }
            for value in object.values_mut() {
                rewrite_upload_url(value, attachment_id);
            }
        }
        _ => {}
    }
}

/// Extract an Attachment ID from a `/file_serve/attachment/<id>` URL.
fn upload_url_id(url: &str) -> Option<i64> {
    let path = url.split('?').next()?.trim_end_matches('/');
    let mut segments = path.rsplit('/');
    let id = segments.next()?.parse().ok()?;
    (segments.next()? == "attachment").then_some(id)
}

/// Rewrite matching uploaded-file references in all copied scalar JSON fields.
fn rewrite_file_urls(
    schema: &Schema,
    database: &Transaction<'_>,
    attachment_id: i64,
) -> schema::Result<()> {
    for (entity_type, entity) in &schema.entities {
        for field in entity.fields.values() {
            let FieldStorage::Scalar(column) = &field.storage else {
                continue;
            };
            let rows = read_string_field(database, entity_type, column)?;
            for (record_id, serialized) in rows {
                let Some(serialized) = serialized else {
                    continue;
                };
                let Ok(mut value) = serde_json::from_str::<Value>(&serialized) else {
                    continue;
                };
                let before = value.clone();
                rewrite_upload_url(&mut value, attachment_id);
                if value != before {
                    let table = schema::quote(entity_type);
                    let column = schema::quote(column);
                    database.execute(
                        &format!("UPDATE {table} SET {column} = ?1 WHERE id = ?2"),
                        params![serde_json::to_string(&value)?, record_id],
                    )?;
                }
            }
        }
    }
    Ok(())
}

/// Update one scalar field with the internal URL that the clone's server serves.
fn rewrite_field(
    database: &Transaction<'_>,
    entity_type: &str,
    column: &str,
    entity_id: i64,
    url: &str,
) -> schema::Result<()> {
    let table = schema::quote(entity_type);
    let column = schema::quote(column);
    database.execute(
        &format!("UPDATE {table} SET {column} = ?1 WHERE id = ?2"),
        params![url, entity_id],
    )?;
    Ok(())
}

impl DownloadError {
    /// Return a user-facing reason that never includes request URLs or cookies.
    fn message(&self) -> String {
        match self {
            Self::TooLarge => format!(
                "file exceeds the {} MiB SQLite storage limit; source URL was retained",
                crate::file_storage::SQLITE_FILE_LIMIT / (1024 * 1024)
            ),
            Self::Failed(message) => message.clone(),
        }
    }
}
