//! Accept and serve ordinary uploaded Attachment files stored in SQLite.

use std::{collections::BTreeMap, path::PathBuf, sync::Arc, time::Duration};

use axum::{
    Extension,
    body::Body,
    extract::{Multipart, Path},
    http::{StatusCode, header},
    response::{IntoResponse, Response},
};
use rusqlite::{Connection, OpenFlags, OptionalExtension};
use serde_json::Value;

use super::{read::ReadError, write};
use crate::schema::Schema;

const STORED_URL_PREFIX: &str = "/_fake_sg/upload/";

/// The metadata and bytes submitted by a direct, non-thumbnail upload.
pub(super) struct Upload {
    pub entity_type: String,
    pub entity_id: i64,
    pub field_name: Option<String>,
    pub display_name: String,
    pub content_type: String,
    pub created_at: Option<String>,
    pub tag_list: Option<String>,
    pub bytes: Vec<u8>,
}

/// Return an internal URL that can be resolved against each server's current origin.
pub(super) fn stored_url(id: i64) -> String {
    format!("{STORED_URL_PREFIX}{id}")
}

/// Expand server-owned upload URLs in a JSON response using the request's origin.
pub(super) fn expand_urls(value: &mut Value, origin: Option<&str>) -> Result<(), &'static str> {
    match value {
        Value::Array(values) => {
            for value in values {
                expand_urls(value, origin)?;
            }
        }
        Value::Object(object) => {
            if object.get("link_type").and_then(Value::as_str) == Some("upload")
                && let Some(url) = object.get_mut("url")
                && let Some(id) = url
                    .as_str()
                    .and_then(|url| url.strip_prefix(STORED_URL_PREFIX))
                && id.parse::<i64>().is_ok()
            {
                let origin = origin.ok_or("A valid Host header is required for uploaded URLs")?;
                *url = Value::String(format!("{origin}/file_serve/attachment/{id}"));
            }
            for value in object.values_mut() {
                expand_urls(value, origin)?;
            }
        }
        _ => {}
    }
    Ok(())
}

/// Parse a direct upload form and create its Attachment in one transaction.
pub(super) async fn upload_file(
    Extension(schema): Extension<Arc<Schema>>,
    Extension(database): Extension<PathBuf>,
    mut multipart: Multipart,
) -> Response {
    let mut fields = BTreeMap::new();
    let mut file = None;
    loop {
        let field = match multipart.next_field().await {
            Ok(Some(field)) => field,
            Ok(None) => break,
            Err(error) => return (StatusCode::BAD_REQUEST, error.to_string()).into_response(),
        };
        let Some(name) = field.name().map(str::to_owned) else {
            return (StatusCode::BAD_REQUEST, "Missing upload field name").into_response();
        };
        if name == "file" {
            if file.is_some() {
                return (StatusCode::BAD_REQUEST, "Duplicate upload file").into_response();
            }
            let content_type = field
                .content_type()
                .unwrap_or("application/octet-stream")
                .to_owned();
            let filename = field.file_name().unwrap_or("").to_owned();
            let bytes = match field.bytes().await {
                Ok(bytes) => bytes.to_vec(),
                Err(error) => return (StatusCode::BAD_REQUEST, error.to_string()).into_response(),
            };
            file = Some((filename, content_type, bytes));
        } else {
            let value = match field.text().await {
                Ok(value) => value,
                Err(error) => return (StatusCode::BAD_REQUEST, error.to_string()).into_response(),
            };
            if fields.insert(name, value).is_some() {
                return (StatusCode::BAD_REQUEST, "Duplicate upload field").into_response();
            }
        }
    }
    let parsed = || -> Result<Upload, &'static str> {
        let entity_type = fields
            .get("entity_type")
            .filter(|value| !value.is_empty())
            .ok_or("Missing entity type")?;
        let entity_id = fields
            .get("entity_id")
            .and_then(|value| value.parse::<i64>().ok())
            .filter(|id| *id > 0)
            .ok_or("Invalid entity ID")?;
        let (filename, content_type, bytes) = file.ok_or("Missing upload file")?;
        if bytes.is_empty() {
            return Err("Upload file is empty");
        }
        Ok(Upload {
            entity_type: entity_type.clone(),
            entity_id,
            field_name: fields.get("field_name").cloned(),
            display_name: fields.get("display_name").cloned().unwrap_or(filename),
            content_type,
            created_at: fields.get("created_at").cloned(),
            tag_list: fields.get("tag_list").cloned(),
            bytes,
        })
    };
    let upload = match parsed() {
        Ok(upload) => upload,
        Err(message) => return format!("0:{message}").into_response(),
    };
    match tokio::task::spawn_blocking(move || write::upload(&schema, &database, upload)).await {
        Ok(Ok(id)) => format!("1:{id}").into_response(),
        Ok(Err(ReadError::Fault(message))) => format!("0:{message}").into_response(),
        Ok(Err(ReadError::Internal(error))) => {
            eprintln!("Shotgun upload internal error: {error}");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
        Err(error) => {
            eprintln!("Shotgun upload task failed: {error}");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

/// Serve a stored uploaded file, rejecting absent or retired Attachments.
pub(super) async fn download_attachment(
    Extension(database): Extension<PathBuf>,
    Path(id): Path<i64>,
) -> Response {
    let result = tokio::task::spawn_blocking(move || -> Result<_, ReadError> {
        let connection = Connection::open_with_flags(database, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        connection.busy_timeout(Duration::from_secs(5))?;
        let exists: bool = connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = '_fake_sg_uploads')",
            [],
            |row| row.get(0),
        )?;
        if !exists {
            return Ok(None);
        }
        let row: Option<(String, Vec<u8>)> = connection.query_row(
            "SELECT content_type, contents FROM _fake_sg_uploads u WHERE attachment_id = ?1 \
             AND NOT EXISTS (SELECT 1 FROM _fake_sg_retired_entities r WHERE r.entity_type = 'Attachment' AND r.entity_id = u.attachment_id)",
            [id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        ).optional()?;
        Ok(row)
    }).await;
    match result {
        Ok(Ok(Some((content_type, bytes)))) => match header::HeaderValue::from_str(&content_type) {
            Ok(content_type) => {
                ([(header::CONTENT_TYPE, content_type)], Body::from(bytes)).into_response()
            }
            Err(error) => {
                eprintln!("Invalid stored upload content type: {error}");
                StatusCode::INTERNAL_SERVER_ERROR.into_response()
            }
        },
        Ok(Ok(None)) => (StatusCode::BAD_REQUEST, "Attachment is unavailable").into_response(),
        Ok(Err(error)) => {
            eprintln!("Shotgun download internal error: {error:?}");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
        Err(error) => {
            eprintln!("Shotgun download task failed: {error}");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}
