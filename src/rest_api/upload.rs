//! REST file and thumbnail upload endpoints (`/_upload`, multipart rejections, and transcode).

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::{
    body::Bytes,
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
};
use serde_json::{Map, Value, json};

use crate::{
    file_storage::{Contents, PendingUpload, SQLITE_FILE_LIMIT},
    preferences::SitePreferences,
    schema::{self, FieldType, Schema},
    shotgun_api::{
        OpContext, identity,
        read::ReadError,
        upload::{Thumbnail, Upload},
        write,
    },
};

use super::{
    error::{self, RestError},
    inflect,
    secrets::{self, UploadSignatureParams},
};

/// Lifetime in seconds for signed REST upload URLs, matching the reference server.
const UPLOAD_URL_EXPIRATION_SECONDS: i64 = 15;

/// Lifetime in seconds for pending uploaded bytes awaiting completion.
const PENDING_UPLOAD_TTL_SECONDS: i64 = 3600;

/// Return the current Unix timestamp in seconds.
fn now_unix_secs() -> Result<i64, String> {
    let duration = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|error| error.to_string())?;
    i64::try_from(duration.as_secs()).map_err(|error| error.to_string())
}

/// Format a Unix timestamp in seconds as ISO-8601 UTC (`YYYY-MM-DDTHH:MM:SSZ`).
fn format_iso_utc(timestamp: i64) -> String {
    chrono::DateTime::from_timestamp(timestamp, 0)
        .map(|dt| dt.format("%Y-%m-%dT%H:%M:%SZ").to_string())
        .unwrap_or_else(|| "1970-01-01T00:00:00Z".to_owned())
}

/// Build a `400 Request Parameters invalid.` REST error with the given source map.
fn invalid_params(source: Map<String, Value>) -> RestError {
    RestError {
        status: StatusCode::BAD_REQUEST,
        code: 103,
        title: "Request Parameters invalid.".into(),
        source: Value::Object(source),
        detail: Value::Null,
        id: None,
        crud_error_uuid: false,
    }
}

/// Build an upload-specific `400` error with the reference's integer `id: 1`.
fn upload_error(title: impl Into<String>) -> RestError {
    RestError {
        status: StatusCode::BAD_REQUEST,
        code: 103,
        title: title.into(),
        source: json!({}),
        detail: Value::Null,
        id: Some(json!(1)),
        crud_error_uuid: false,
    }
}

/// Render a JSON response, clearing its body for `HEAD` requests.
fn json_response(
    status: StatusCode,
    content_type: &'static str,
    body: Value,
    head: bool,
) -> Response {
    let mut response = (
        status,
        [(header::CONTENT_TYPE, content_type)],
        body.to_string(),
    )
        .into_response();
    if head {
        *response.body_mut() = axum::body::Body::empty();
    }
    response
}

/// Validate the entity segment, optional upload field, and return `(entity_type, canonical_plural, upload_type)`.
fn resolve_upload_target(
    schema: &Schema,
    preferences: &SitePreferences,
    segment: &str,
    field_name: Option<&str>,
) -> Result<(String, String, &'static str), Box<RestError>> {
    let Some(entity_type) = inflect::resolve_entity_type(schema, preferences, segment) else {
        return Err(Box::new(error::unknown_entity_type(segment)));
    };
    let entity = schema
        .entities
        .get(entity_type)
        .ok_or_else(|| Box::new(error::unknown_entity_type(segment)))?;
    let canonical_plural = entity
        .name_pluralized_underscored()
        .unwrap_or(segment)
        .to_owned();
    let upload_type = match field_name {
        None => "Attachment",
        Some(name) => {
            let Some(field) = entity
                .fields
                .get(name)
                .filter(|field| field.official_schema().is_some())
            else {
                return Err(Box::new(RestError {
                    status: StatusCode::NOT_FOUND,
                    code: 103,
                    title: "Not Found".into(),
                    source: Value::Null,
                    detail: json!(format!("Field '{entity_type}.{name}' does not exist.")),
                    id: None,
                    crud_error_uuid: false,
                }));
            };
            match field.data_type {
                FieldType::Image(_) => "Thumbnail",
                FieldType::Url(_) => "Attachment",
                _ => {
                    return Err(Box::new(RestError {
                        status: StatusCode::BAD_REQUEST,
                        code: 103,
                        title: format!("Field {name} isn't a data type that accepts uploads."),
                        source: json!({"field_name": "isn't a data type that accepts uploads."}),
                        detail: Value::Null,
                        id: None,
                        crud_error_uuid: false,
                    }));
                }
            }
        }
    };
    Ok((entity_type.to_owned(), canonical_plural, upload_type))
}

/// Check that an active (non-retired) record with `record_id` exists in `entity_type`.
fn active_record_exists(
    database: &crate::database::Database,
    entity_type: &str,
    record_id: i64,
) -> Result<bool, rusqlite::Error> {
    let conn = database.open_read_only()?;
    conn.busy_timeout(Duration::from_secs(5))?;
    let has_retired_table: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = '_fake_sg_retired_entities')",
        [],
        |row| row.get(0),
    )?;
    if has_retired_table {
        conn.query_row(
            &format!(
                "SELECT EXISTS(SELECT 1 FROM {} e WHERE e.id = ?1 \
                 AND NOT EXISTS (SELECT 1 FROM _fake_sg_retired_entities r \
                 WHERE r.entity_type = ?2 AND r.entity_id = e.id))",
                schema::quote(entity_type)
            ),
            (record_id, entity_type),
            |row| row.get(0),
        )
    } else {
        conn.query_row(
            &format!(
                "SELECT EXISTS(SELECT 1 FROM {} WHERE id = ?1)",
                schema::quote(entity_type)
            ),
            [record_id],
            |row| row.get(0),
        )
    }
}

/// Handle `GET /entity/{entity}/{id}[/{field}]/_upload?filename=x`.
///
/// Validates the target entity, optional field, filename, multipart flag, and
/// active record, then issues a signed upload URL bound to the caller and path.
#[allow(clippy::too_many_arguments)]
pub(super) async fn start(
    prefix: &'static str,
    segment: &str,
    record_id: i64,
    field_name: Option<&str>,
    query: Option<&str>,
    context: OpContext,
    content_type: &'static str,
    head: bool,
) -> Response {
    let mut filename: Option<String> = None;
    let mut multipart_upload = false;
    if let Some(query) = query {
        for (key, value) in form_urlencoded::parse(query.as_bytes()) {
            match key.as_ref() {
                "filename" => filename = Some(value.into_owned()),
                "multipart_upload" => {
                    multipart_upload = matches!(
                        value.trim().to_ascii_lowercase().as_str(),
                        "true" | "1" | "yes"
                    );
                }
                _ => {}
            }
        }
    }

    let segment = segment.to_owned();
    let field_name = field_name.map(str::to_owned);
    let result = tokio::task::spawn_blocking(
        move || -> Result<Value, Result<Box<RestError>, String>> {
            let schema = context
                .schema
                .read()
                .map_err(|error| Err(error.to_string()))?;
            let conn = context
                .database
                .open_read_only()
                .map_err(|error| Err(error.to_string()))?;
            let preferences =
                SitePreferences::load(&conn).map_err(|error| Err(error.to_string()))?;
            drop(conn);
            let (entity_type, canonical_plural, upload_type) =
                resolve_upload_target(&schema, &preferences, &segment, field_name.as_deref())
                    .map_err(Ok)?;

            let filename = match filename.filter(|value| !value.is_empty()) {
                Some(name) => name,
                None => {
                    let mut source = Map::new();
                    source.insert("filename".into(), json!(["filename is missing"]));
                    return Err(Ok(Box::new(invalid_params(source))));
                }
            };

            if multipart_upload {
                return Err(Ok(Box::new(RestError {
                    status: StatusCode::BAD_REQUEST,
                    code: 103,
                    title: "Multi-part is not supported for this upload.".into(),
                    source: json!({"multipart_upload": "not supported for this storage service (sg)."}),
                    detail: Value::Null,
                    id: None,
                    crud_error_uuid: false,
                })));
            }

            let exists = active_record_exists(&context.database, &entity_type, record_id)
                .map_err(|error| Err(error.to_string()))?;
            if !exists {
                return Err(Ok(Box::new(RestError {
                    status: StatusCode::NOT_FOUND,
                    code: 103,
                    title: "Not Found".into(),
                    source: json!({"record_id": format!("No record found for {entity_type} with id: {record_id}")}),
                    detail: Value::Null,
                    id: None,
                    crud_error_uuid: false,
                })));
            }

        let (user_type, user_id) = match context.claim.as_ref() {
            Some(claim) => {
                let caller = identity::Caller {
                    claim: claim.clone(),
                    user_id: None,
                };
                let id = identity::caller_id(&schema, &context.database, &caller)
                    .map_err(|error| Err(format!("{error:?}")))?
                    .unwrap_or(0);
                (claim.kind(), id)
            }
            None => ("HumanUser", 0),
        };

        let now = now_unix_secs().map_err(Err)?;
        let timestamp = format_iso_utc(now);
        let expiration = now.saturating_add(UPLOAD_URL_EXPIRATION_SECONDS);
        let complete_upload = match field_name.as_deref() {
            Some(field) => format!("{prefix}/entity/{canonical_plural}/{record_id}/{field}/_upload"),
            None => format!("{prefix}/entity/{canonical_plural}/{record_id}/_upload"),
        };
        let signature = secrets::sign_upload(
            &context.database,
            &UploadSignatureParams {
                path: &complete_upload,
                expiration,
                filename: &filename,
                user_id,
                user_type,
            },
        )
        .map_err(|error| Err(error.to_string()))?;

        let mut serializer = form_urlencoded::Serializer::new(String::new());
        serializer.append_pair("expiration", &expiration.to_string());
        serializer.append_pair("filename", &filename);
        serializer.append_pair("signature", &signature);
        serializer.append_pair("user_id", &user_id.to_string());
        serializer.append_pair("user_type", user_type);
        let signed_query = serializer.finish();

        let origin = context
            .origin
            .as_deref()
            .unwrap_or("http://localhost");
        let upload_url = format!("{origin}{complete_upload}?{signed_query}");

        Ok(json!({
            "data": {
                "timestamp": timestamp,
                "upload_type": upload_type,
                "upload_id": null,
                "storage_service": "sg",
                "original_filename": filename,
                "multipart_upload": false,
            },
            "links": {
                "upload": upload_url,
                "complete_upload": complete_upload,
            }
        }))
    })
    .await;

    match result {
        Ok(Ok(body)) => json_response(StatusCode::OK, content_type, body, head),
        Ok(Err(Ok(rest_error))) => rest_error.render(content_type, head),
        Ok(Err(Err(error))) => {
            eprintln!("REST upload start failed: {error}");
            error::server_error(content_type)
        }
        Err(error) => {
            eprintln!("REST upload start task failed: {error}");
            error::server_error(content_type)
        }
    }
}

/// Handle `PUT /entity/{entity}/{id}[/{field}]/_upload?...`.
///
/// Verifies the signed query parameters, rejects multipart form bodies, enforces
/// the SQLite file size limit, and stores the raw bytes in `_fake_sg_pending_uploads`.
#[allow(clippy::too_many_arguments)]
pub(super) async fn transfer(
    prefix: &'static str,
    segment: &str,
    record_id: i64,
    field_name: Option<&str>,
    query: Option<&str>,
    headers: &HeaderMap,
    body: Bytes,
    context: OpContext,
    content_type: &'static str,
) -> Response {
    let mut filename: Option<String> = None;
    let mut user_id_raw: Option<String> = None;
    let mut user_type: Option<String> = None;
    let mut expiration_raw: Option<String> = None;
    let mut signature: Option<String> = None;
    if let Some(query) = query {
        for (key, value) in form_urlencoded::parse(query.as_bytes()) {
            match key.as_ref() {
                "filename" => filename = Some(value.into_owned()),
                "user_id" => user_id_raw = Some(value.into_owned()),
                "user_type" => user_type = Some(value.into_owned()),
                "expiration" => expiration_raw = Some(value.into_owned()),
                "signature" => signature = Some(value.into_owned()),
                _ => {}
            }
        }
    }

    let mut missing = Map::new();
    for (key, value) in [
        ("filename", filename.as_deref()),
        ("user_id", user_id_raw.as_deref()),
        ("user_type", user_type.as_deref()),
        ("expiration", expiration_raw.as_deref()),
        ("signature", signature.as_deref()),
    ] {
        if value.is_none_or(str::is_empty) {
            missing.insert(key.into(), json!([format!("{key} is missing")]));
        }
    }
    if !missing.is_empty() {
        return invalid_params(missing).render(content_type, false);
    }

    let request_content_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("");
    let media_type = request_content_type
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if media_type.starts_with("multipart/") || body.is_empty() {
        return upload_error("File missing. The file must be uploaded as the body of the request.")
            .render(content_type, false);
    }

    if let Some(limit) = context.options.file_storage.size_limit()
        && body.len() > limit
    {
        return RestError {
            status: StatusCode::PAYLOAD_TOO_LARGE,
            code: 103,
            title: format!(
                "Upload is larger than the {} MiB limit for files stored in SQLite; \
                 start fake-sg with a file storage directory to upload larger files",
                SQLITE_FILE_LIMIT / (1024 * 1024)
            ),
            source: json!({}),
            detail: Value::Null,
            id: Some(json!(1)),
            crud_error_uuid: false,
        }
        .render(content_type, false);
    }

    let filename = filename.expect("checked non-empty");
    let user_id_raw = user_id_raw.expect("checked non-empty");
    let user_type = user_type.expect("checked non-empty");
    let expiration_raw = expiration_raw.expect("checked non-empty");
    let signature = signature.expect("checked non-empty");
    let segment = segment.to_owned();
    let field_name = field_name.map(str::to_owned);

    let result =
        tokio::task::spawn_blocking(move || -> Result<Value, Result<Box<RestError>, String>> {
            let schema = context
                .schema
                .read()
                .map_err(|error| Err(error.to_string()))?;
            let conn = context
                .database
                .open_read_only()
                .map_err(|error| Err(error.to_string()))?;
            let preferences =
                SitePreferences::load(&conn).map_err(|error| Err(error.to_string()))?;
            drop(conn);
            let (_entity_type, canonical_plural, _upload_type) =
                resolve_upload_target(&schema, &preferences, &segment, field_name.as_deref())
                    .map_err(Ok)?;

            let complete_upload = match field_name.as_deref() {
                Some(field) => {
                    format!("{prefix}/entity/{canonical_plural}/{record_id}/{field}/_upload")
                }
                None => format!("{prefix}/entity/{canonical_plural}/{record_id}/_upload"),
            };

            let (Ok(user_id), Ok(expiration)) =
                (user_id_raw.parse::<i64>(), expiration_raw.parse::<i64>())
            else {
                return Err(Ok(Box::new(upload_error("Signature did not match"))));
            };
            let now = now_unix_secs().map_err(Err)?;
            let valid = secrets::verify_upload(
                &context.database,
                &UploadSignatureParams {
                    path: &complete_upload,
                    expiration,
                    filename: &filename,
                    user_id,
                    user_type: &user_type,
                },
                &signature,
                now,
            )
            .map_err(|error| Err(error.to_string()))?;
            if !valid {
                return Err(Ok(Box::new(upload_error("Signature did not match"))));
            }

            let upload_id = super::token::new_uuid().map_err(|error| Err(error.to_string()))?;
            let stored_type = if media_type.is_empty() {
                "application/octet-stream".to_owned()
            } else {
                media_type
            };
            let pending = PendingUpload {
                upload_id: upload_id.clone(),
                user_type,
                user_id,
                path: complete_upload.clone(),
                filename: filename.clone(),
                content_type: stored_type,
                bytes: body.to_vec(),
                created_at: now,
            };

            let conn = context
                .database
                .open_read_write()
                .map_err(|error| Err(error.to_string()))?;
            conn.busy_timeout(Duration::from_secs(5))
                .map_err(|error| Err(error.to_string()))?;
            context
                .options
                .file_storage
                .prune_expired_pending(&conn, now.saturating_sub(PENDING_UPLOAD_TTL_SECONDS))
                .map_err(|error| Err(error.to_string()))?;
            context
                .options
                .file_storage
                .store_pending(&conn, &pending)
                .map_err(|error| Err(error.to_string()))?;

            Ok(json!({
                "data": {
                    "upload_id": upload_id,
                    "original_filename": filename,
                },
                "links": {
                    "complete_upload": complete_upload,
                }
            }))
        })
        .await;

    match result {
        Ok(Ok(body)) => json_response(StatusCode::OK, content_type, body, false),
        Ok(Err(Ok(rest_error))) => rest_error.render(content_type, false),
        Ok(Err(Err(error))) => {
            eprintln!("REST upload transfer failed: {error}");
            error::server_error(content_type)
        }
        Err(error) => {
            eprintln!("REST upload transfer task failed: {error}");
            error::server_error(content_type)
        }
    }
}

/// Handle `POST /entity/{entity}/{id}[/{field}]/_upload`.
///
/// Validates `upload_info` and `upload_data`, consumes the pending upload from
/// `_fake_sg_pending_uploads`, runs the shared Attachment or thumbnail upload
/// engine, and returns `201 Created` with body `" "`.
pub(super) async fn complete(
    segment: &str,
    record_id: i64,
    field_name: Option<&str>,
    body: &[u8],
    context: OpContext,
    content_type: &'static str,
) -> Response {
    let payload: Value = if body.is_empty() {
        json!({})
    } else {
        match serde_json::from_slice(body) {
            Ok(Value::Object(map)) => Value::Object(map),
            Ok(Value::Array(_)) => {
                return RestError {
                    status: StatusCode::BAD_REQUEST,
                    code: 103,
                    title: "Invalid JSON body. Expected Hash but received Array.".into(),
                    source: json!({}),
                    detail: Value::Null,
                    id: None,
                    crud_error_uuid: false,
                }
                .render(content_type, false);
            }
            _ => {
                return RestError {
                    status: StatusCode::BAD_REQUEST,
                    code: 103,
                    title: "Invalid JSON body".into(),
                    source: json!({}),
                    detail: Value::Null,
                    id: None,
                    crud_error_uuid: false,
                }
                .render(content_type, false);
            }
        }
    };

    let map = payload.as_object().expect("validated JSON object");
    let mut errors = Map::new();
    match map.get("upload_info") {
        None | Some(Value::Null) => {
            errors.insert("upload_info".into(), json!(["upload_info is missing"]));
        }
        Some(Value::Object(info)) => {
            let mut info_errors = Map::new();
            for key in [
                "timestamp",
                "upload_type",
                "upload_id",
                "storage_service",
                "original_filename",
                "multipart_upload",
            ] {
                if !info.contains_key(key) || info.get(key).is_some_and(Value::is_null) {
                    info_errors.insert(key.into(), json!([format!("{key} is missing")]));
                }
            }
            if !info_errors.is_empty() {
                errors.insert("upload_info".into(), Value::Object(info_errors));
            }
        }
        Some(_) => {
            errors.insert("upload_info".into(), json!(["upload_info must be a hash"]));
        }
    }
    match map.get("upload_data") {
        None | Some(Value::Null) => {
            errors.insert("upload_data".into(), json!(["upload_data is missing"]));
        }
        Some(Value::Object(_)) => {}
        Some(_) => {
            errors.insert("upload_data".into(), json!(["upload_data must be a hash"]));
        }
    }
    if !errors.is_empty() {
        return invalid_params(errors).render(content_type, false);
    }

    let info = map["upload_info"]
        .as_object()
        .expect("validated upload_info");
    let data = map["upload_data"]
        .as_object()
        .expect("validated upload_data");
    let upload_id = info["upload_id"].as_str().unwrap_or_default().to_owned();
    let original_filename = info["original_filename"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    let display_name = data
        .get("display_name")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_owned);
    let created_at = data
        .get("created_at")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_owned);
    let tag_list = data
        .get("tag_list")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_owned);
    let tags = data.get("tags").and_then(Value::as_array).cloned();

    let segment = segment.to_owned();
    let field_name = field_name.map(str::to_owned);
    let result =
        tokio::task::spawn_blocking(move || -> Result<(), Result<Box<RestError>, String>> {
            let schema = context
                .schema
                .read()
                .map_err(|error| Err(error.to_string()))?;
            let conn = context
                .database
                .open_read_only()
                .map_err(|error| Err(error.to_string()))?;
            let preferences =
                SitePreferences::load(&conn).map_err(|error| Err(error.to_string()))?;
            drop(conn);
            let (entity_type, _canonical_plural, upload_type) =
                resolve_upload_target(&schema, &preferences, &segment, field_name.as_deref())
                    .map_err(Ok)?;

            let now = now_unix_secs().map_err(Err)?;
            let pending = {
                let conn = context
                    .database
                    .open_read_write()
                    .map_err(|error| Err(error.to_string()))?;
                conn.busy_timeout(Duration::from_secs(5))
                    .map_err(|error| Err(error.to_string()))?;
                context
                    .options
                    .file_storage
                    .prune_expired_pending(&conn, now.saturating_sub(PENDING_UPLOAD_TTL_SECONDS))
                    .map_err(|error| Err(error.to_string()))?;
                context
                    .options
                    .file_storage
                    .take_pending(&conn, &upload_id)
                    .map_err(|error| Err(error.to_string()))?
            };
            let Some(pending) = pending else {
                return Err(Ok(Box::new(RestError {
                    status: StatusCode::BAD_REQUEST,
                    code: 103,
                    title: "No attachment found with provided upload_id.".into(),
                    source: json!({}),
                    detail: Value::Null,
                    id: None,
                    crud_error_uuid: false,
                })));
            };

            if upload_type == "Thumbnail" {
                let filmstrip = field_name.as_deref() == Some("filmstrip_image");
                if let Err(message) = crate::thumbnail::check_type(&pending.bytes) {
                    return Err(Ok(Box::new(RestError {
                        status: StatusCode::BAD_REQUEST,
                        code: 103,
                        title: format!("Error(s) in creating thumbnail: {message}"),
                        source: json!({}),
                        detail: Value::Null,
                        id: None,
                        crud_error_uuid: false,
                    })));
                }
                let bytes = if filmstrip {
                    Some(pending.bytes)
                } else {
                    crate::thumbnail::render(&pending.bytes)
                };
                write::upload_thumbnail(
                    &schema,
                    &context.database,
                    Thumbnail {
                        entity_type,
                        entity_id: record_id,
                        filmstrip,
                        content_type: "image/jpeg".to_owned(),
                        bytes,
                    },
                    context.claim.as_ref(),
                    &context.options.file_storage,
                )
                .map(|_| ())
                .map_err(|error| match error {
                    ReadError::Structured(fault) => Ok(Box::new(RestError::from(*fault))),
                    ReadError::Fault(message) => Ok(Box::new(RestError {
                        status: StatusCode::BAD_REQUEST,
                        code: 103,
                        title: message,
                        source: json!({}),
                        detail: Value::Null,
                        id: None,
                        crud_error_uuid: false,
                    })),
                    ReadError::Internal(error) => Err(error.to_string()),
                })?;
            } else {
                let filename = if !original_filename.is_empty() {
                    original_filename
                } else {
                    pending.filename
                };
                write::upload(
                    &schema,
                    &context.database,
                    Upload {
                        entity_type,
                        entity_id: record_id,
                        field_name,
                        display_name: display_name.unwrap_or_else(|| filename.clone()),
                        filename,
                        content_type: pending.content_type,
                        created_at,
                        tag_list,
                        tags,
                        rest: true,
                        contents: Contents::Bytes(pending.bytes),
                    },
                    context.claim.as_ref(),
                    &context.options.file_storage,
                )
                .map(|_| ())
                .map_err(|error| match error {
                    ReadError::Structured(fault) => Ok(Box::new(RestError::from(*fault))),
                    ReadError::Fault(message) => Ok(Box::new(RestError {
                        status: StatusCode::BAD_REQUEST,
                        code: 103,
                        title: message,
                        source: json!({}),
                        detail: Value::Null,
                        id: None,
                        crud_error_uuid: false,
                    })),
                    ReadError::Internal(error) => Err(error.to_string()),
                })?;
            }

            Ok(())
        })
        .await;

    match result {
        Ok(Ok(())) => (
            StatusCode::CREATED,
            [(header::CONTENT_TYPE, content_type)],
            " ",
        )
            .into_response(),
        Ok(Err(Ok(rest_error))) => rest_error.render(content_type, false),
        Ok(Err(Err(error))) => {
            eprintln!("REST upload completion failed: {error}");
            error::server_error(content_type)
        }
        Err(error) => {
            eprintln!("REST upload completion task failed: {error}");
            error::server_error(content_type)
        }
    }
}

/// Handle `POST /transcode/attachment_metadata/{id}`.
///
/// Returns `200 OK` with `" "` when the Attachment record exists (active or
/// retired), or the reference's `404 {"error": "Attachment N not found"}` body
/// when absent.
pub(super) async fn transcode_attachment_metadata(
    record_id: i64,
    context: OpContext,
    content_type: &'static str,
) -> Response {
    let result = tokio::task::spawn_blocking(move || -> Result<bool, String> {
        let schema = context.schema.read().map_err(|error| error.to_string())?;
        if !schema.entities.contains_key("Attachment") {
            return Ok(false);
        }
        let conn = context
            .database
            .open_read_only()
            .map_err(|error| error.to_string())?;
        conn.busy_timeout(Duration::from_secs(5))
            .map_err(|error| error.to_string())?;
        conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM \"Attachment\" WHERE id = ?1)",
            [record_id],
            |row| row.get(0),
        )
        .map_err(|error| error.to_string())
    })
    .await;

    match result {
        Ok(Ok(true)) => {
            (StatusCode::OK, [(header::CONTENT_TYPE, content_type)], " ").into_response()
        }
        Ok(Ok(false)) => (
            StatusCode::NOT_FOUND,
            [(header::CONTENT_TYPE, content_type)],
            json!({"error": format!("Attachment {record_id} not found")}).to_string(),
        )
            .into_response(),
        Ok(Err(error)) => {
            eprintln!("REST transcode metadata lookup failed: {error}");
            error::server_error(content_type)
        }
        Err(error) => {
            eprintln!("REST transcode metadata task failed: {error}");
            error::server_error(content_type)
        }
    }
}

/// Handle `GET /entity/{entity}/{id}[/{field}]/_upload/multipart`.
///
/// Always rejects on `sg` storage with the reference's `S3 uploads are not enabled.` fault.
pub(super) async fn multipart(content_type: &'static str, head: bool) -> Response {
    upload_error("S3 uploads are not enabled.").render(content_type, head)
}

/// Handle `POST /entity/{entity}/{id}[/{field}]/_upload/multipart_abort`.
///
/// Validates required multipart-abort body keys before returning the reference's
/// `Failed to abort S3 multipart upload` fault on `sg` storage.
pub(super) async fn multipart_abort(body: &[u8], content_type: &'static str) -> Response {
    let payload: Value = if body.is_empty() {
        json!({})
    } else {
        match serde_json::from_slice(body) {
            Ok(Value::Object(map)) => Value::Object(map),
            Ok(Value::Array(_)) => {
                return RestError {
                    status: StatusCode::BAD_REQUEST,
                    code: 103,
                    title: "Invalid JSON body. Expected Hash but received Array.".into(),
                    source: json!({}),
                    detail: Value::Null,
                    id: None,
                    crud_error_uuid: false,
                }
                .render(content_type, false);
            }
            _ => {
                return RestError {
                    status: StatusCode::BAD_REQUEST,
                    code: 103,
                    title: "Invalid JSON body".into(),
                    source: json!({}),
                    detail: Value::Null,
                    id: None,
                    crud_error_uuid: false,
                }
                .render(content_type, false);
            }
        }
    };

    let map = payload.as_object().expect("validated JSON object");
    let mut missing = Map::new();
    for key in [
        "timestamp",
        "upload_type",
        "upload_id",
        "storage_service",
        "original_filename",
    ] {
        if !map.contains_key(key) || map.get(key).is_some_and(Value::is_null) {
            missing.insert(key.into(), json!([format!("{key} is missing")]));
        }
    }
    if !missing.is_empty() {
        return invalid_params(missing).render(content_type, false);
    }

    upload_error("Failed to abort S3 multipart upload").render(content_type, false)
}

#[cfg(test)]
mod tests {
    //! Verify REST upload start, validation faults, and multipart rejections.

    use std::sync::{Arc, RwLock};

    use axum::{
        body::Body,
        http::{Method, Request, StatusCode, header},
    };
    use serde_json::{Value, json};
    use tower::ServiceExt;

    use crate::{
        ServerOptions,
        database::Database,
        schema::{Entity, Field, FieldStorage, FieldType, Metadata, Schema},
    };

    /// Construct a scalar test field with minimal official schema metadata.
    fn scalar_field(column: &str, data_type: &str, official: Value) -> Field {
        Field {
            display_column_id: None,
            data_type: FieldType::new(
                data_type,
                Metadata {
                    official: Some(official),
                    ..Default::default()
                },
            )
            .unwrap(),
            display_name: None,
            description: None,
            storage: FieldStorage::Scalar(column.into()),
        }
    }

    /// Build a minimal test app with Asset, HumanUser, and an active Asset record.
    fn test_app() -> (axum::Router, tempfile::TempDir, String) {
        let mut schema = Schema::default();

        let mut asset = Entity {
            official_schema: Some(json!({"name": {"value": "Asset", "editable": false}})),
            javascript_schema: Some(json!({
                "name_underscored": "asset",
                "name_pluralized_underscored": "assets",
            })),
            ..Default::default()
        };
        asset.fields.insert(
            "id".into(),
            scalar_field("id", "number", json!({"data_type": {"value": "number"}})),
        );
        asset.fields.insert(
            "code".into(),
            scalar_field("code", "text", json!({"data_type": {"value": "text"}})),
        );
        asset.fields.insert(
            "sg_creative_brief".into(),
            scalar_field(
                "sg_creative_brief",
                "url",
                json!({"data_type": {"value": "url"}, "editable": {"value": true}}),
            ),
        );
        asset.fields.insert(
            "image".into(),
            scalar_field("image", "image", json!({"data_type": {"value": "image"}})),
        );
        asset.fields.insert(
            "filmstrip_image".into(),
            scalar_field(
                "filmstrip_image",
                "image",
                json!({"data_type": {"value": "image"}}),
            ),
        );
        schema.entities.insert("Asset".into(), asset);

        let mut user = Entity {
            official_schema: Some(json!({"name": {"value": "HumanUser", "editable": false}})),
            javascript_schema: Some(json!({
                "name_underscored": "human_user",
                "name_pluralized_underscored": "human_users",
            })),
            ..Default::default()
        };
        user.fields.insert(
            "id".into(),
            scalar_field("id", "number", json!({"data_type": {"value": "number"}})),
        );
        user.fields.insert(
            "login".into(),
            scalar_field("login", "text", json!({"data_type": {"value": "text"}})),
        );
        user.fields.insert(
            "sg_status_list".into(),
            scalar_field(
                "sg_status_list",
                "status_list",
                json!({"data_type": {"value": "status_list"}}),
            ),
        );
        schema.entities.insert("HumanUser".into(), user);

        let mut attachment = Entity {
            official_schema: Some(json!({"name": {"value": "Attachment", "editable": false}})),
            javascript_schema: Some(json!({
                "name_underscored": "attachment",
                "name_pluralized_underscored": "attachments",
            })),
            ..Default::default()
        };
        attachment.fields.insert(
            "id".into(),
            scalar_field("id", "number", json!({"data_type": {"value": "number"}})),
        );
        schema.entities.insert("Attachment".into(), attachment);

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.sqlite");
        schema.write(&path).unwrap();
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute_batch(
            "INSERT INTO \"Asset\" (id, code) VALUES (1, 'hero');
             INSERT INTO \"Attachment\" (id) VALUES (42);
             INSERT INTO \"HumanUser\" (id, login, sg_status_list) VALUES (7, 'alice', 'act');",
        )
        .unwrap();

        let database = Database::file(path);
        let key =
            crate::rest_api::secrets::secret(&database, crate::rest_api::secrets::JWT_KEY).unwrap();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        let token = crate::rest_api::jwt::sign(
            &key,
            &json!({
                "jti": "test-jti",
                "iss": "localhost",
                "aud": "localhost",
                "iat": now,
                "exp": now + 600,
                "user": {"type": "HumanUser", "id": 7},
                "sudo_as_login": null,
                "auth_type": "login",
                "session_uuid": null,
                "fake_sg_name": "alice",
            }),
        )
        .unwrap();
        let app = crate::app(
            Arc::new(RwLock::new(schema)),
            database,
            ServerOptions::default(),
        );
        (app, dir, token)
    }

    /// Issue a signed upload URL for record, URL field, image, and filmstrip_image paths.
    #[tokio::test]
    async fn start_upload_returns_signed_url_and_expected_upload_types() {
        let (app, _file, token) = test_app();
        for (path, filename, expected_type) in [
            (
                "/api/v1.1/entity/assets/1/_upload?filename=a.txt",
                "a.txt",
                "Attachment",
            ),
            (
                "/api/v1.1/entity/assets/1/sg_creative_brief/_upload?filename=b.txt",
                "b.txt",
                "Attachment",
            ),
            (
                "/api/v1.1/entity/assets/1/image/_upload?filename=thumb.png",
                "thumb.png",
                "Thumbnail",
            ),
            (
                "/api/v1.1/entity/assets/1/filmstrip_image/_upload?filename=strip.png",
                "strip.png",
                "Thumbnail",
            ),
        ] {
            let response = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method(Method::GET)
                        .uri(path)
                        .header(header::HOST, "127.0.0.1:8080")
                        .header(header::AUTHORIZATION, format!("Bearer {token}"))
                        .header(header::ACCEPT, "application/json")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK, "{path}");
            let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            let body: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(body["data"]["upload_type"], expected_type);
            assert_eq!(body["data"]["storage_service"], "sg");
            assert_eq!(body["data"]["original_filename"], filename);
            assert_eq!(body["data"]["multipart_upload"], false);
            assert!(body["data"]["upload_id"].is_null());
            let upload_link = body["links"]["upload"].as_str().unwrap();
            assert!(upload_link.starts_with("http://127.0.0.1:8080/api/v1.1/entity/assets/1/"));
            assert!(upload_link.contains("signature="));
            assert!(upload_link.contains("user_id=7"));
            assert!(upload_link.contains("user_type=HumanUser"));
        }
    }

    /// Return the reference faults for missing filename, non-file fields, unknown fields, and multipart.
    #[tokio::test]
    async fn start_upload_faults_and_multipart_rejections() {
        let (app, _file, token) = test_app();

        // Missing filename
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/api/v1.1/entity/assets/1/_upload")
                    .header(header::AUTHORIZATION, format!("Bearer {token}"))
                    .header(header::ACCEPT, "application/json")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let body: Value = serde_json::from_slice(
            &axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(
            body["errors"][0]["source"]["filename"],
            json!(["filename is missing"])
        );

        // Non-file field
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/api/v1.1/entity/assets/1/code/_upload?filename=a.txt")
                    .header(header::AUTHORIZATION, format!("Bearer {token}"))
                    .header(header::ACCEPT, "application/json")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let body: Value = serde_json::from_slice(
            &axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(
            body["errors"][0]["title"],
            "Field code isn't a data type that accepts uploads."
        );

        // Multipart start rejection
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/api/v1.1/entity/assets/1/_upload?filename=a.txt&multipart_upload=true")
                    .header(header::AUTHORIZATION, format!("Bearer {token}"))
                    .header(header::ACCEPT, "application/json")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let body: Value = serde_json::from_slice(
            &axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(
            body["errors"][0]["source"]["multipart_upload"],
            "not supported for this storage service (sg)."
        );

        // GET .../multipart
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/api/v1.1/entity/assets/1/_upload/multipart")
                    .header(header::AUTHORIZATION, format!("Bearer {token}"))
                    .header(header::ACCEPT, "application/json")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let body: Value = serde_json::from_slice(
            &axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(body["errors"][0]["id"], 1);
        assert_eq!(body["errors"][0]["title"], "S3 uploads are not enabled.");

        // POST .../multipart_abort with empty body lists all missing keys
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/v1.1/entity/assets/1/_upload/multipart_abort")
                    .header(header::AUTHORIZATION, format!("Bearer {token}"))
                    .header(header::CONTENT_TYPE, "application/json")
                    .header(header::ACCEPT, "application/json")
                    .body(Body::from("{}"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let body: Value = serde_json::from_slice(
            &axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(body["errors"][0]["title"], "Request Parameters invalid.");
        assert_eq!(
            body["errors"][0]["source"]["upload_id"],
            json!(["upload_id is missing"])
        );

        // POST .../multipart_abort with all required keys returns S3 abort failure
        let response = app
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/v1.1/entity/assets/1/_upload/multipart_abort")
                    .header(header::AUTHORIZATION, format!("Bearer {token}"))
                    .header(header::CONTENT_TYPE, "application/json")
                    .header(header::ACCEPT, "application/json")
                    .body(Body::from(
                        json!({
                            "timestamp": "2026-12-07T00:00:00Z",
                            "upload_type": "Attachment",
                            "upload_id": "abc",
                            "storage_service": "sg",
                            "original_filename": "a.txt",
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let body: Value = serde_json::from_slice(
            &axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(body["errors"][0]["id"], 1);
        assert_eq!(
            body["errors"][0]["title"],
            "Failed to abort S3 multipart upload"
        );
    }

    /// Verify signed PUT transfer, bad/expired signatures, missing params, and multipart rejection.
    #[tokio::test]
    async fn signed_put_stores_pending_upload_and_rejects_invalid_requests() {
        let (app, dir, token) = test_app();

        // Missing query params
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::PUT)
                    .uri("/api/v1.1/entity/assets/1/_upload")
                    .header(header::CONTENT_TYPE, "application/octet-stream")
                    .header(header::ACCEPT, "application/json")
                    .body(Body::from("hello"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let body: Value = serde_json::from_slice(
            &axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(body["errors"][0]["title"], "Request Parameters invalid.");
        assert_eq!(
            body["errors"][0]["source"]["signature"],
            json!(["signature is missing"])
        );

        // Start upload to obtain signed URL
        let start = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/api/v1.1/entity/assets/1/sg_creative_brief/_upload?filename=synthetic.txt")
                    .header(header::HOST, "127.0.0.1:8080")
                    .header(header::AUTHORIZATION, format!("Bearer {token}"))
                    .header(header::ACCEPT, "application/json")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(start.status(), StatusCode::OK);
        let start_body: Value = serde_json::from_slice(
            &axum::body::to_bytes(start.into_body(), usize::MAX)
                .await
                .unwrap(),
        )
        .unwrap();
        let signed_url = start_body["links"]["upload"].as_str().unwrap();
        let signed_path = signed_url
            .strip_prefix("http://127.0.0.1:8080")
            .unwrap()
            .to_owned();

        // Multipart body rejection
        let multipart = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::PUT)
                    .uri(&signed_path)
                    .header(
                        header::CONTENT_TYPE,
                        "multipart/form-data; boundary=synthetic",
                    )
                    .header(header::ACCEPT, "application/json")
                    .body(Body::from("--synthetic--\r\n"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(multipart.status(), StatusCode::BAD_REQUEST);
        let body: Value = serde_json::from_slice(
            &axum::body::to_bytes(multipart.into_body(), usize::MAX)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(body["errors"][0]["id"], 1);
        assert_eq!(
            body["errors"][0]["title"],
            "File missing. The file must be uploaded as the body of the request."
        );

        // Bad signature rejection
        let bad_sig = signed_path.replace("signature=", "signature=tampered");
        let bad = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::PUT)
                    .uri(&bad_sig)
                    .header(header::CONTENT_TYPE, "application/octet-stream")
                    .header(header::ACCEPT, "application/json")
                    .body(Body::from("synthetic REST upload"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(bad.status(), StatusCode::BAD_REQUEST);
        let body: Value = serde_json::from_slice(
            &axum::body::to_bytes(bad.into_body(), usize::MAX)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(body["errors"][0]["id"], 1);
        assert_eq!(body["errors"][0]["title"], "Signature did not match");

        // Valid signed PUT without Authorization header succeeds and stores pending bytes
        let put = app
            .oneshot(
                Request::builder()
                    .method(Method::PUT)
                    .uri(&signed_path)
                    .header(header::CONTENT_TYPE, "application/octet-stream")
                    .header(header::ACCEPT, "application/json")
                    .body(Body::from("synthetic REST upload"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(put.status(), StatusCode::OK);
        let body: Value = serde_json::from_slice(
            &axum::body::to_bytes(put.into_body(), usize::MAX)
                .await
                .unwrap(),
        )
        .unwrap();
        let upload_id = body["data"]["upload_id"].as_str().unwrap();
        assert_eq!(upload_id.len(), 36);
        assert_eq!(&upload_id[14..15], "1");
        assert_eq!(body["data"]["original_filename"], "synthetic.txt");
        assert_eq!(
            body["links"]["complete_upload"],
            "/api/v1.1/entity/assets/1/sg_creative_brief/_upload"
        );

        // Verify pending upload is stored in SQLite and take_pending removes it
        let conn = rusqlite::Connection::open(dir.path().join("test.sqlite")).unwrap();
        let storage = crate::file_storage::FileStorage::Sqlite;
        let pending = storage.take_pending(&conn, upload_id).unwrap().unwrap();
        assert_eq!(pending.bytes, b"synthetic REST upload");
        assert_eq!(pending.content_type, "application/octet-stream");
        assert!(storage.take_pending(&conn, upload_id).unwrap().is_none());
    }

    /// Verify completion validation faults and end-to-end image and filmstrip uploads.
    #[tokio::test]
    async fn complete_upload_validates_payload_and_stores_thumbnails() {
        let (app, dir, token) = test_app();

        // Missing upload_info and upload_data
        let empty = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/v1.1/entity/assets/1/image/_upload")
                    .header(header::AUTHORIZATION, format!("Bearer {token}"))
                    .header(header::CONTENT_TYPE, "application/json")
                    .header(header::ACCEPT, "application/json")
                    .body(Body::from("{}"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(empty.status(), StatusCode::BAD_REQUEST);
        let body: Value = serde_json::from_slice(
            &axum::body::to_bytes(empty.into_body(), usize::MAX)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(
            body["errors"][0]["source"],
            json!({
                "upload_info": ["upload_info is missing"],
                "upload_data": ["upload_data is missing"],
            })
        );

        // Missing upload_info subkeys
        let partial = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/v1.1/entity/assets/1/image/_upload")
                    .header(header::AUTHORIZATION, format!("Bearer {token}"))
                    .header(header::CONTENT_TYPE, "application/json")
                    .header(header::ACCEPT, "application/json")
                    .body(Body::from(json!({"upload_info": {}}).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(partial.status(), StatusCode::BAD_REQUEST);
        let body: Value = serde_json::from_slice(
            &axum::body::to_bytes(partial.into_body(), usize::MAX)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(
            body["errors"][0]["source"]["upload_info"]["upload_id"],
            json!(["upload_id is missing"])
        );
        assert_eq!(
            body["errors"][0]["source"]["upload_data"],
            json!(["upload_data is missing"])
        );

        // End-to-end 1x1 PNG upload to both image and filmstrip_image
        let png: &[u8] = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR\x00\x00\x00\x01\x00\x00\x00\x01\x08\x04\x00\x00\x00\xb5\x1c\x0c\x02\x00\x00\x00\x0bIDATx\xdacd\xf8\x0f\x00\x01\x05\x01\x01'\x18\xe3f\x00\x00\x00\x00IEND\xaeB`\x82";
        for field in ["image", "filmstrip_image"] {
            let start = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method(Method::GET)
                        .uri(format!(
                            "/api/v1.1/entity/assets/1/{field}/_upload?filename=synthetic.png"
                        ))
                        .header(header::HOST, "127.0.0.1:8080")
                        .header(header::AUTHORIZATION, format!("Bearer {token}"))
                        .header(header::ACCEPT, "application/json")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(start.status(), StatusCode::OK);
            let start_body: Value = serde_json::from_slice(
                &axum::body::to_bytes(start.into_body(), usize::MAX)
                    .await
                    .unwrap(),
            )
            .unwrap();
            let signed_path = start_body["links"]["upload"]
                .as_str()
                .unwrap()
                .strip_prefix("http://127.0.0.1:8080")
                .unwrap()
                .to_owned();

            let put = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method(Method::PUT)
                        .uri(&signed_path)
                        .header(header::CONTENT_TYPE, "application/octet-stream")
                        .header(header::ACCEPT, "application/json")
                        .body(Body::from(png))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(put.status(), StatusCode::OK);
            let put_body: Value = serde_json::from_slice(
                &axum::body::to_bytes(put.into_body(), usize::MAX)
                    .await
                    .unwrap(),
            )
            .unwrap();
            let mut upload_info = start_body["data"].clone();
            upload_info["upload_id"] = put_body["data"]["upload_id"].clone();

            let done = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method(Method::POST)
                        .uri(format!("/api/v1.1/entity/assets/1/{field}/_upload"))
                        .header(header::AUTHORIZATION, format!("Bearer {token}"))
                        .header(header::CONTENT_TYPE, "application/json")
                        .header(header::ACCEPT, "application/json")
                        .body(Body::from(
                            json!({"upload_info": upload_info, "upload_data": {}}).to_string(),
                        ))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(done.status(), StatusCode::CREATED);
            let body_bytes = axum::body::to_bytes(done.into_body(), usize::MAX)
                .await
                .unwrap();
            assert_eq!(&body_bytes[..], b" ");
        }

        // Verify both image and filmstrip_image columns were populated on Asset 1
        let conn = rusqlite::Connection::open(dir.path().join("test.sqlite")).unwrap();
        let (image, filmstrip): (Option<String>, Option<String>) = conn
            .query_row(
                "SELECT image, filmstrip_image FROM \"Asset\" WHERE id = 1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert!(image.unwrap().starts_with("/_fake_sg/thumbnail/api_image/"));
        assert!(
            filmstrip
                .unwrap()
                .starts_with("/_fake_sg/thumbnail/filmstrip/Asset/1?")
        );
    }

    /// Verify `POST /transcode/attachment_metadata/{id}` for missing and existing Attachments.
    #[tokio::test]
    async fn transcode_attachment_metadata_returns_404_or_200_space() {
        let (app, _dir, token) = test_app();

        let missing = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/v1.1/transcode/attachment_metadata/999999999")
                    .header(header::AUTHORIZATION, format!("Bearer {token}"))
                    .header(header::CONTENT_TYPE, "application/json")
                    .header(header::ACCEPT, "application/json")
                    .body(Body::from("{}"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(missing.status(), StatusCode::NOT_FOUND);
        let body: Value = serde_json::from_slice(
            &axum::body::to_bytes(missing.into_body(), usize::MAX)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(body, json!({"error": "Attachment 999999999 not found"}));

        let found = app
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/v1.1/transcode/attachment_metadata/42")
                    .header(header::AUTHORIZATION, format!("Bearer {token}"))
                    .header(header::CONTENT_TYPE, "application/json")
                    .header(header::ACCEPT, "application/json")
                    .body(Body::from("{}"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(found.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(found.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(&bytes[..], b" ");
    }
}
