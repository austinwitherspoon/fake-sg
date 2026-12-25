//! Accept uploaded Attachment files and thumbnails and serve their stored bytes.
//!
//! The server's [`FileStorage`] keeps the bytes: in SQLite by default, with a
//! 64 MiB limit per upload, or in a storage directory with no limit. Thumbnail
//! type checks and rendering live in `crate::thumbnail`.

use std::{
    collections::BTreeMap,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use axum::{
    Extension,
    body::{Body, Bytes},
    extract::{Form, Multipart, Path, Query},
    http::{HeaderMap, Method, StatusCode, Uri, header},
    response::{IntoResponse, Response},
};
use rusqlite::OptionalExtension;
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;

use super::{identity, permissions::ReadPermissions, read::ReadError, write};
use crate::{
    ServerOptions, SharedSchema,
    database::Database,
    file_storage::{Contents, FileStorage, SQLITE_FILE_LIMIT, StoredFile},
    preferences::SitePreferences,
};

const STORED_URL_PREFIX: &str = "/_fake_sg/upload/";
const THUMBNAIL_PREFIX: &str = "/_fake_sg/thumbnail/";
const PENDING_PATH: &str = "pending/";
const DEFAULT_MEDIA_ACCESS_KEY: &str = "fake_sg_media_key";
const MEDIA_SIGNING_SECRET: &str = "fake_sg_media_signing_secret";

/// Site-preference options controlling how uploaded attachment and thumbnail URLs are formatted.
#[derive(Clone, Copy, Debug)]
pub(super) struct UrlOptions {
    /// Whether to force `https://` on returned attachment and thumbnail URLs (`enable_ssl_urls`).
    pub enable_ssl_urls: bool,
    /// Signed thumbnail URL lifetime in minutes (`media_expiration`).
    pub media_expiration_minutes: i64,
}

impl UrlOptions {
    /// Load `enable_ssl_urls` and `media_expiration` from the database's site preferences.
    ///
    /// Opening the database or loading its preferences can fail; those errors
    /// are returned so responses never use silently substituted URL options.
    pub(super) fn load(database: &Database) -> rusqlite::Result<Self> {
        let conn = database.open_read_only()?;
        let prefs = SitePreferences::load(&conn)?;
        Ok(Self {
            enable_ssl_urls: prefs.enable_ssl_urls(),
            media_expiration_minutes: prefs.media_expiration(),
        })
    }
}

/// Return the current Unix timestamp in seconds.
fn now_unix_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_secs() as i64)
}

/// Apply `enable_ssl_urls` to a request origin (`http://...` -> `https://...`).
fn effective_origin(origin: &str, enable_ssl_urls: bool) -> String {
    if enable_ssl_urls && let Some(rest) = origin.strip_prefix("http://") {
        format!("https://{rest}")
    } else {
        origin.to_owned()
    }
}

/// Compute a deterministic hex SHA-256 signature for a thumbnail path and expiration timestamp.
fn sign_thumbnail_path(path: &str, expires: i64) -> String {
    let mut hasher = Sha256::new();
    hasher.update(MEDIA_SIGNING_SECRET.as_bytes());
    hasher.update(b":");
    hasher.update(path.as_bytes());
    hasher.update(b":");
    hasher.update(expires.to_string().as_bytes());
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    hex
}

/// The metadata and bytes submitted by a direct, non-thumbnail upload.
pub(crate) struct Upload {
    pub entity_type: String,
    pub entity_id: i64,
    pub field_name: Option<String>,
    /// Name of the uploaded file, which `display_name` may hide.
    pub filename: String,
    pub display_name: String,
    pub content_type: String,
    pub created_at: Option<String>,
    pub tag_list: Option<String>,
    pub tags: Option<Vec<Value>>,
    /// Whether the file came through the REST API, which logs its steps in another order.
    pub rest: bool,
    pub contents: Contents,
}

/// A checked thumbnail upload and its target entity.
pub(crate) struct Thumbnail {
    pub entity_type: String,
    pub entity_id: i64,
    pub filmstrip: bool,
    pub content_type: String,
    /// The bytes to serve, or `None` for an accepted image that couldn't be rendered.
    pub bytes: Option<Vec<u8>>,
}

/// Multipart metadata and one file received from the Python client.
struct UploadForm {
    fields: BTreeMap<String, String>,
    filename: String,
    content_type: String,
    contents: Contents,
}

/// Explain that SQLite storage can't hold a file this large, and how to store it.
fn too_large() -> Response {
    format!(
        "0:Upload is larger than the {} MiB limit for files stored in SQLite; \
         start fake-sg with a file storage directory to upload larger files",
        SQLITE_FILE_LIMIT / (1024 * 1024)
    )
    .into_response()
}

/// Authenticate an upload form with the same credentials as JSON-RPC requests.
///
/// Like the source server, a missing or rejected credential returns
/// `"0\nnot authorized\n"` before the form's other fields are checked.
async fn form_claim(
    schema: &SharedSchema,
    database: &Database,
    authentication: bool,
    fields: &BTreeMap<String, String>,
) -> Result<Option<identity::Claim>, Response> {
    let schema = schema.clone();
    let database = database.to_owned();
    let fields = fields.clone();
    let result = tokio::task::spawn_blocking(move || {
        let schema = schema.read().unwrap_or_else(|e| e.into_inner());
        identity::authenticate_form(&schema, &database, authentication, &fields)
    })
    .await;
    match result {
        Ok(Ok(caller)) => Ok(Some(caller.claim)),
        Ok(Err(
            identity::AuthError::Missing(_)
            | identity::AuthError::Denied(_)
            | identity::AuthError::Uncaught(_),
        )) => Err("0\nnot authorized\n".into_response()),
        Ok(Err(identity::AuthError::Internal(error))) => {
            eprintln!("Shotgun upload authentication internal error: {error}");
            Err(StatusCode::INTERNAL_SERVER_ERROR.into_response())
        }
        Err(error) => {
            eprintln!("Shotgun upload authentication task failed: {error}");
            Err(StatusCode::INTERNAL_SERVER_ERROR.into_response())
        }
    }
}

/// Return an existing static thumbnail URL for clients using the legacy route.
///
/// The real route accepts POST only, checks form credentials before parameters,
/// and reads either URL-encoded query parameters or a URL-encoded request body.
pub(super) async fn get_thumbnail_url(
    Extension(schema): Extension<SharedSchema>,
    Extension(database): Extension<Database>,
    Extension(options): Extension<ServerOptions>,
    method: Method,
    uri: Uri,
    body: Bytes,
) -> Response {
    if method != Method::POST {
        let response = format!("Method '{method}' is not allowed.");
        let mut result = (
            StatusCode::METHOD_NOT_ALLOWED,
            [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
            response,
        )
            .into_response();
        if method == Method::HEAD {
            *result.body_mut() = Body::empty();
        }
        return result;
    }

    let mut fields = BTreeMap::new();
    if let Some(query) = uri.query() {
        fields.extend(
            form_urlencoded::parse(query.as_bytes())
                .map(|(key, value)| (key.into_owned(), value.into_owned())),
        );
    }
    fields.extend(
        form_urlencoded::parse(&body).map(|(key, value)| (key.into_owned(), value.into_owned())),
    );
    if let Err(response) = form_claim(&schema, &database, options.authentication, &fields).await {
        return response;
    }
    let respond = |body: String| {
        (
            StatusCode::OK,
            [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
            body,
        )
            .into_response()
    };
    let (Some(entity_type), Some(entity_id)) = (
        fields.get("entity_type").filter(|value| !value.is_empty()),
        fields.get("entity_id").filter(|value| !value.is_empty()),
    ) else {
        return respond("0\nmissing required parameter [ 'entity_type', 'entity_id']\n".to_owned());
    };
    let response_entity_type = entity_type.clone();
    let entity_type = entity_type.clone();
    let entity_id = ruby_to_i64(entity_id);
    let lookup = tokio::task::spawn_blocking(move || -> Result<Option<String>, ReadError> {
        let schema = schema.read().unwrap_or_else(|error| error.into_inner());
        let Some(entity) = schema.entities.get(&entity_type) else {
            return Ok(None);
        };
        let connection = database.open_read_only()?;
        connection.busy_timeout(Duration::from_secs(5))?;
        let table = crate::schema::quote(&entity_type);
        let image_column = entity
            .fields
            .get("image")
            .and_then(|field| field.storage.scalar_column());
        let query = match image_column {
            Some(column) => format!(
                "SELECT {}, id FROM {table} WHERE id = ?1",
                crate::schema::quote(column)
            ),
            None => format!("SELECT NULL, id FROM {table} WHERE id = ?1"),
        };
        let record: Option<(Option<String>, i64)> = connection
            .query_row(&query, [entity_id], |row| Ok((row.get(0)?, row.get(1)?)))
            .optional()?;
        let Some((image, _)) = record else {
            return Ok(Some(format!(
                "0\nentity with entity_id {entity_id} and of entity_type {entity_type} not found\n\n"
            )));
        };
        Ok(Some(match image.as_deref().and_then(legacy_thumbnail_id) {
            Some(id) => format!("1\n/files/thumbnail/api_image/{id}\n"),
            None => "0\n1\n\n\n".to_owned(),
        }))
    })
    .await;
    match lookup {
        Ok(Ok(Some(message))) => respond(message),
        Ok(Ok(None)) => respond(format!(
            "0\nentity_type {response_entity_type} is not a valid class\n"
        )),
        Ok(Err(error)) => {
            eprintln!("Legacy thumbnail URL lookup failed: {error}");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
        Err(error) => {
            eprintln!("Legacy thumbnail URL lookup task failed: {error}");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

/// Parse the leading signed integer the way Ruby's `String#to_i` does.
fn ruby_to_i64(value: &str) -> i64 {
    let value = value.trim_start();
    let (sign, digits) = match value.as_bytes().first() {
        Some(b'-') => (-1i64, &value[1..]),
        Some(b'+') => (1i64, &value[1..]),
        _ => (1i64, value),
    };
    let digits: String = digits.chars().take_while(char::is_ascii_digit).collect();
    digits
        .parse::<i64>()
        .ok()
        .and_then(|number| number.checked_mul(sign))
        .unwrap_or(0)
}

/// Extract a numeric image thumbnail ID from the source or stored image URL.
fn legacy_thumbnail_id(image: &str) -> Option<i64> {
    let path = image.split('?').next()?.trim_end_matches('/');
    let mut segments = path.rsplit('/');
    let id = segments.next()?.parse().ok()?;
    (segments.next()? == "api_image").then_some(id)
}

/// Return an internal URL that can be resolved against each server's current origin.
pub(super) fn stored_url(id: i64) -> String {
    format!("{STORED_URL_PREFIX}{id}")
}

/// Path of the picture shown while the source makes a thumbnail from uploaded media.
pub(super) const PENDING_THUMBNAIL_PATH: &str = "/images/status/transient/thumbnail_pending.png";

/// Build the stored value of an image that reads as [`PENDING_THUMBNAIL_PATH`].
///
/// It keeps the ID of the thumbnail being waited for, which events report.
pub(super) fn stored_pending_url(id: i64) -> String {
    format!("{THUMBNAIL_PREFIX}{PENDING_PATH}{id}")
}

/// Tell whether a stored image value is still a placeholder.
pub(super) fn is_pending(stored: &str) -> bool {
    stored
        .strip_prefix(THUMBNAIL_PREFIX)
        .is_some_and(|path| path.starts_with(PENDING_PATH))
}

/// Read the thumbnail ID held by a stored image value of any kind.
pub(super) fn stored_thumbnail_id(stored: &str) -> Option<i64> {
    let (path, query) = stored.split_once('?').unwrap_or((stored, ""));
    if path.contains("/filmstrip/") {
        query.parse().ok()
    } else {
        path.rsplit('/').next()?.parse().ok()
    }
}

/// Tell whether a stored value is the given entity's own filmstrip.
pub(super) fn is_own_filmstrip(stored: &str, entity_type: &str, entity_id: i64) -> bool {
    stored.split('?').next()
        == Some(format!("{THUMBNAIL_PREFIX}filmstrip/{entity_type}/{entity_id}").as_str())
}

/// Draw a plain gray PNG in place of the source's "thumbnail pending" picture.
fn pending_picture() -> image::ImageResult<Vec<u8>> {
    let mut png = std::io::Cursor::new(Vec::new());
    image::GrayImage::from_pixel(232, 130, image::Luma([96]))
        .write_to(&mut png, image::ImageFormat::Png)?;
    Ok(png.into_inner())
}

/// Serve the picture shown while a thumbnail is pending.
pub(super) async fn pending_thumbnail() -> Response {
    match pending_picture() {
        Ok(png) => ([(header::CONTENT_TYPE, "image/png")], png).into_response(),
        Err(error) => {
            eprintln!("Pending thumbnail encoding error: {error}");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

/// Answer a REST download of an image whose thumbnail is still pending.
///
/// The source sends its placeholder PNG, labelled as a JPEG, as the thumbnail,
/// and a bare message instead of its usual fault for the original.
pub(super) fn pending_download(original: bool) -> Response {
    if original {
        return (
            StatusCode::NOT_FOUND,
            [(header::CONTENT_TYPE, "application/json; charset=utf-8")],
            "File not found",
        )
            .into_response();
    }
    match pending_picture() {
        Ok(png) => (
            [
                (header::CONTENT_TYPE, "image/jpeg"),
                (
                    header::CONTENT_DISPOSITION,
                    "inline; filename=\"thumbnail_pending.png\"",
                ),
            ],
            png,
        )
            .into_response(),
        Err(error) => {
            eprintln!("Pending thumbnail encoding error: {error}");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

/// Build a stored URL for the thumbnail or entity-specific filmstrip.
///
/// A filmstrip's path names its entity, and its query names the thumbnail.
pub(super) fn stored_thumbnail_url(
    id: i64,
    entity_type: &str,
    entity_id: i64,
    filmstrip: bool,
) -> String {
    if filmstrip {
        format!("{THUMBNAIL_PREFIX}filmstrip/{entity_type}/{entity_id}?{id}")
    } else {
        format!("{THUMBNAIL_PREFIX}api_image/{id}")
    }
}

/// Expand server-owned upload and thumbnail URLs in a JSON response using the
/// request's origin and site URL preferences (`enable_ssl_urls`, `media_expiration`).
pub(super) fn expand_urls(
    value: &mut Value,
    origin: Option<&str>,
    options: UrlOptions,
) -> Result<(), &'static str> {
    match value {
        Value::Array(values) => {
            for value in values {
                expand_urls(value, origin, options)?;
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
                let origin = effective_origin(origin, options.enable_ssl_urls);
                *url = Value::String(format!("{origin}/file_serve/attachment/{id}"));
            }
            let entity_record = object.get("type").and_then(Value::as_str).is_some()
                && object.get("id").and_then(Value::as_i64).is_some();
            for (name, value) in object.iter_mut() {
                if entity_record
                    && matches!(name.rsplit('.').next(), Some("image" | "filmstrip_image"))
                    && let Some(url) = value.as_str()
                    && let Some(path) = url.strip_prefix(THUMBNAIL_PREFIX)
                {
                    let origin =
                        origin.ok_or("A valid Host header is required for thumbnail URLs")?;
                    let origin = effective_origin(origin, options.enable_ssl_urls);
                    if path.starts_with("api_image/") {
                        let expires =
                            now_unix_secs().saturating_add(options.media_expiration_minutes * 60);
                        let signature = sign_thumbnail_path(path, expires);
                        *value = Value::String(format!(
                            "{origin}/thumbnail/{path}?AccessKeyId={DEFAULT_MEDIA_ACCESS_KEY}&Expires={expires}&Signature={signature}"
                        ));
                    } else if path.starts_with(PENDING_PATH) {
                        *value = Value::String(format!("{origin}{PENDING_THUMBNAIL_PATH}"));
                    } else {
                        *value = Value::String(format!("{origin}/thumbnail/{path}"));
                    }
                }
                expand_urls(value, origin, options)?;
            }
        }
        _ => {}
    }
    Ok(())
}

/// Parse a direct upload form and create its Attachment in one transaction.
pub(super) async fn upload_file(
    Extension(schema): Extension<SharedSchema>,
    Extension(database): Extension<Database>,
    Extension(options): Extension<ServerOptions>,
    multipart: Multipart,
) -> Response {
    let form = match parse_form(multipart, "file", &options.file_storage).await {
        Ok(form) => form,
        Err(response) => return response,
    };
    let claim = match form_claim(&schema, &database, options.authentication, &form.fields).await {
        Ok(claim) => claim,
        Err(response) => return response,
    };
    let parsed = || -> Result<Upload, &'static str> {
        let entity_type = form
            .fields
            .get("entity_type")
            .filter(|value| !value.is_empty())
            .ok_or("Missing entity type")?;
        let entity_id = form
            .fields
            .get("entity_id")
            .and_then(|value| value.parse::<i64>().ok())
            .filter(|id| *id > 0)
            .ok_or("Invalid entity ID")?;
        Ok(Upload {
            entity_type: entity_type.clone(),
            entity_id,
            field_name: form.fields.get("field_name").cloned(),
            display_name: form
                .fields
                .get("display_name")
                .cloned()
                .unwrap_or_else(|| form.filename.clone()),
            filename: form.filename,
            content_type: form.content_type,
            created_at: form.fields.get("created_at").cloned(),
            tag_list: form.fields.get("tag_list").cloned(),
            tags: None,
            rest: false,
            contents: form.contents,
        })
    };
    let upload = match parsed() {
        Ok(upload) => upload,
        Err(message) => return format!("0:{message}").into_response(),
    };
    match tokio::task::spawn_blocking(move || {
        let schema = schema.read().unwrap_or_else(|e| e.into_inner());
        write::upload(
            &schema,
            &database,
            upload,
            claim.as_ref(),
            &options.file_storage,
        )
    })
    .await
    {
        Ok(Ok(id)) => format!("1:{id}").into_response(),
        Ok(Err(ReadError::Fault(message))) => format!("0:{message}").into_response(),
        Ok(Err(ReadError::Structured(fault))) => format!("0:{}", fault.message).into_response(),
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

/// Read a multipart form with exactly one nonempty named file.
///
/// With a storage directory the file is streamed to a temporary file there,
/// so its size isn't limited by memory. SQLite storage reads it into memory
/// and rejects files over [`SQLITE_FILE_LIMIT`] with an explanation.
async fn parse_form(
    mut multipart: Multipart,
    file_field: &str,
    storage: &FileStorage,
) -> Result<UploadForm, Response> {
    let bad_request = |error: axum::extract::multipart::MultipartError| {
        if error.status() == StatusCode::PAYLOAD_TOO_LARGE {
            too_large()
        } else {
            (StatusCode::BAD_REQUEST, error.body_text()).into_response()
        }
    };
    let internal = |error: std::io::Error| {
        eprintln!("Shotgun upload storage error: {error}");
        StatusCode::INTERNAL_SERVER_ERROR.into_response()
    };
    let mut fields = BTreeMap::new();
    let mut file = None;
    loop {
        let mut field = match multipart.next_field().await {
            Ok(Some(field)) => field,
            Ok(None) => break,
            Err(error) => return Err(bad_request(error)),
        };
        let Some(name) = field.name().map(str::to_owned) else {
            return Err((StatusCode::BAD_REQUEST, "Missing upload field name").into_response());
        };
        if name == file_field {
            if file.is_some() {
                return Err((StatusCode::BAD_REQUEST, "Duplicate upload file").into_response());
            }
            let content_type = field
                .content_type()
                .unwrap_or("application/octet-stream")
                .to_owned();
            // On Windows the Python client sends the file's whole path.
            let filename = field
                .file_name()
                .and_then(|name| name.rsplit(['/', '\\']).next())
                .unwrap_or("")
                .to_owned();
            let contents = match storage.temporary_file().map_err(internal)? {
                Some(temporary) => {
                    let mut writer =
                        tokio::fs::File::from_std(temporary.reopen().map_err(internal)?);
                    while let Some(chunk) = field.chunk().await.map_err(bad_request)? {
                        writer.write_all(&chunk).await.map_err(internal)?;
                    }
                    writer.flush().await.map_err(internal)?;
                    Contents::File(temporary.into_temp_path())
                }
                None => {
                    let mut bytes = Vec::new();
                    while let Some(chunk) = field.chunk().await.map_err(bad_request)? {
                        if bytes.len() + chunk.len() > SQLITE_FILE_LIMIT {
                            return Err(too_large());
                        }
                        bytes.extend_from_slice(&chunk);
                    }
                    Contents::Bytes(bytes)
                }
            };
            file = Some((filename, content_type, contents));
        } else {
            let value = field.text().await.map_err(bad_request)?;
            if fields.insert(name, value).is_some() {
                return Err((StatusCode::BAD_REQUEST, "Duplicate upload field").into_response());
            }
        }
    }
    let (filename, content_type, contents) =
        file.ok_or_else(|| "0:Missing upload file".into_response())?;
    if contents.len().map_err(internal)? == 0 {
        return Err("0:Upload file is empty".into_response());
    }
    Ok(UploadForm {
        fields,
        filename,
        content_type,
        contents,
    })
}

/// Publish a directly uploaded image or filmstrip for the requested entity.
///
/// Like the source, a file whose contents aren't an image type it accepts is
/// rejected with `Error(s) in creating thumbnail: ...`. An accepted image that
/// can't be decoded, such as a PNG with a bad checksum, still becomes the
/// entity's thumbnail, but its URL serves `404 File not found`. Filmstrips
/// keep the uploaded bytes; static images are rendered like the source.
pub(super) async fn publish_thumbnail(
    Extension(schema): Extension<SharedSchema>,
    Extension(database): Extension<Database>,
    Extension(options): Extension<ServerOptions>,
    multipart: Multipart,
) -> Response {
    let form = match parse_form(multipart, "thumb_image", &options.file_storage).await {
        Ok(form) => form,
        Err(response) => return response,
    };
    let claim = match form_claim(&schema, &database, options.authentication, &form.fields).await {
        Ok(claim) => claim,
        Err(response) => return response,
    };
    let Some(entity_type) = form
        .fields
        .get("entity_type")
        .filter(|value| !value.is_empty())
        .cloned()
    else {
        return "0:Missing entity type".into_response();
    };
    let Some(entity_id) = form
        .fields
        .get("entity_id")
        .and_then(|id| id.parse::<i64>().ok())
        .filter(|id| *id > 0)
    else {
        return "0:Invalid entity ID".into_response();
    };
    let filmstrip = form
        .fields
        .get("filmstrip")
        .is_some_and(|value| value.eq_ignore_ascii_case("true") || value == "1");
    let storage = options.file_storage.clone();
    let contents = form.contents;
    let result = tokio::task::spawn_blocking(move || -> Result<Result<i64, String>, ReadError> {
        let bytes = match contents {
            Contents::Bytes(bytes) => bytes,
            Contents::File(path) => {
                std::fs::read(&path).map_err(|error| ReadError::Internal(error.into()))?
            }
        };
        if let Err(message) = crate::thumbnail::check_type(&bytes) {
            return Ok(Err(message));
        }
        let bytes = if filmstrip {
            Some(bytes)
        } else {
            crate::thumbnail::render(&bytes)
        };
        let schema = schema.read().unwrap_or_else(|e| e.into_inner());
        write::upload_thumbnail(
            &schema,
            &database,
            Thumbnail {
                entity_type,
                entity_id,
                filmstrip,
                content_type: "image/jpeg".to_owned(),
                bytes,
            },
            claim.as_ref(),
            &storage,
        )
        .map(Ok)
    })
    .await;
    match result {
        Ok(Ok(Ok(id))) => format!("1:{id}").into_response(),
        Ok(Ok(Err(message))) => format!(
            "0
Error(s) in creating thumbnail: {message}
"
        )
        .into_response(),
        Ok(Err(ReadError::Fault(message))) => format!("0:{message}").into_response(),
        Ok(Err(ReadError::Structured(fault))) => format!("0:{}", fault.message).into_response(),
        Ok(Err(ReadError::Internal(error))) => {
            eprintln!("Shotgun thumbnail internal error: {error}");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
        Err(error) => {
            eprintln!("Shotgun thumbnail task failed: {error}");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

/// Share an existing thumbnail using the form submitted by `Shotgun.share_thumbnail`.
pub(super) async fn share_thumbnail(
    Extension(schema): Extension<SharedSchema>,
    Extension(database): Extension<Database>,
    Extension(options): Extension<ServerOptions>,
    Form(form): Form<BTreeMap<String, String>>,
) -> Response {
    let claim = match form_claim(&schema, &database, options.authentication, &form).await {
        Ok(claim) => claim,
        Err(response) => return response,
    };
    let parse_entity = |value: &str| {
        let (entity_type, id) = value.rsplit_once('_')?;
        let id = id.parse::<i64>().ok().filter(|id| *id > 0)?;
        (!entity_type.is_empty()).then(|| (entity_type.to_owned(), id))
    };
    let Some(source) = form
        .get("source_entity")
        .and_then(|value| parse_entity(value))
    else {
        return "0:Invalid source entity".into_response();
    };
    let Some(targets) = form.get("entities").and_then(|value| {
        value
            .split(',')
            .map(parse_entity)
            .collect::<Option<Vec<_>>>()
    }) else {
        return "0:Invalid target entities".into_response();
    };
    let filmstrip = form
        .get("filmstrip_thumbnail")
        .is_some_and(|value| value.eq_ignore_ascii_case("true") || value == "1");
    match tokio::task::spawn_blocking(move || {
        let schema = schema.read().unwrap_or_else(|e| e.into_inner());
        write::share_thumbnail(
            &schema,
            &database,
            source,
            targets,
            filmstrip,
            claim.as_ref(),
            &options.file_storage,
        )
    })
    .await
    {
        Ok(Ok(Some(id))) => format!("1:{id}").into_response(),
        Ok(Ok(None)) => "1:".into_response(),
        // `shotgun_api3` raises `ShotgunThumbnailNotReady` for replies that start with 2.
        Ok(Err(ReadError::Fault(message))) if message == write::THUMBNAIL_PENDING => {
            format!("2:{message}").into_response()
        }
        Ok(Err(ReadError::Fault(message))) => format!("0:{message}").into_response(),
        Ok(Err(ReadError::Structured(fault))) => format!("0:{}", fault.message).into_response(),
        Ok(Err(ReadError::Internal(error))) => {
            eprintln!("Shotgun thumbnail sharing internal error: {error}");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
        Err(error) => {
            eprintln!("Shotgun thumbnail sharing task failed: {error}");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

/// Why an Attachment's file can't be served, with the source's responses.
enum Unavailable {
    /// No Attachment has the ID: `404 ERROR: Attachment not found.`
    Missing,
    /// The Attachment is retired: `404 Attachment deleted.`
    Retired,
    /// The session's caller can't see the Attachment: `403`.
    Hidden,
    /// The Attachment has no stored file, as for cloned ones: `404 File not found`.
    NoFile,
}

/// Serve a stored uploaded file like the source's `/file_serve/attachment/{id}`.
///
/// The source requires a `_session_id` cookie and checks that its caller can
/// see the Attachment. `shotgun_api3` sets that cookie for the server's host
/// including its port, which `urllib` never sends to a server on an explicit
/// port, so fake-sg serves requests without the cookie as before. A request
/// that sends one is checked like the source: an invalid session is sent to
/// the login page, and a caller who can't see the Attachment gets `403`.
pub(super) async fn download_attachment(
    Extension(schema): Extension<SharedSchema>,
    Extension(database): Extension<Database>,
    Extension(options): Extension<ServerOptions>,
    headers: HeaderMap,
    uri: Uri,
    Path(id): Path<i64>,
) -> Response {
    let token = super::web::cookie(&headers, "_session_id").map(str::to_owned);
    let storage = options.file_storage.clone();
    let result = tokio::task::spawn_blocking(move || -> Result<_, ReadError> {
        let schema = schema.read().unwrap_or_else(|e| e.into_inner());
        let caller = match token {
            None => None,
            Some(token) => match identity::authenticate_session(
                &schema,
                &database,
                options.authentication,
                &token,
            ) {
                Ok(caller) => Some(caller),
                Err(identity::AuthError::Internal(error)) => {
                    return Err(ReadError::Internal(error.into()));
                }
                Err(_) => return Ok(Err(None)),
            },
        };
        let connection = database.open_read_only()?;
        connection.busy_timeout(Duration::from_secs(5))?;
        let table_exists = |name: &str| -> rusqlite::Result<bool> {
            connection.query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1)",
                [name],
                |row| row.get(0),
            )
        };
        if schema.entities.contains_key("Attachment") {
            let exists: bool = connection.query_row(
                "SELECT EXISTS(SELECT 1 FROM Attachment WHERE id = ?1)",
                [id],
                |row| row.get(0),
            )?;
            if !exists {
                return Ok(Err(Some(Unavailable::Missing)));
            }
        }
        if table_exists("_fake_sg_retired_entities")?
            && connection.query_row(
                "SELECT EXISTS(SELECT 1 FROM _fake_sg_retired_entities \
                 WHERE entity_type = 'Attachment' AND entity_id = ?1)",
                [id],
                |row| row.get::<_, bool>(0),
            )?
        {
            return Ok(Err(Some(Unavailable::Retired)));
        }
        if let Some(identity::Caller {
            claim,
            user_id: Some(user),
        }) = &caller
            && let Some(permissions) =
                ReadPermissions::for_actor(&schema, &connection, claim.kind(), *user)?
            && !permissions.can_view(&schema, &connection, "Attachment", id)?
        {
            return Ok(Err(Some(Unavailable::Hidden)));
        }
        let file = storage.attachment(&connection, id)?;
        Ok(file.ok_or(Some(Unavailable::NoFile)))
    })
    .await;
    let html = |status: StatusCode, body: &'static str| {
        (
            status,
            [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
            body,
        )
            .into_response()
    };
    match result {
        Ok(Ok(Ok((content_type, file)))) => file_response(&content_type, file).await,
        Ok(Ok(Err(None))) => super::web::login_redirect(&headers, &uri),
        Ok(Ok(Err(Some(Unavailable::Missing)))) => {
            html(StatusCode::NOT_FOUND, "ERROR: Attachment not found.")
        }
        Ok(Ok(Err(Some(Unavailable::Retired)))) => {
            html(StatusCode::NOT_FOUND, "Attachment deleted.")
        }
        Ok(Ok(Err(Some(Unavailable::Hidden)))) => html(
            StatusCode::FORBIDDEN,
            "User does not have permission to view Attachment.",
        ),
        Ok(Ok(Err(Some(Unavailable::NoFile)))) => file_not_found(),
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

/// Answer like the source when a known file has no stored bytes: `404 File not found`.
fn file_not_found() -> Response {
    (
        StatusCode::NOT_FOUND,
        [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
        "File not found",
    )
        .into_response()
}

/// Find the stored bytes behind a server-owned file reference.
///
/// `reference` is an unexpanded value as the engine reads it: an upload URL
/// (`/_fake_sg/upload/{attachment}`) gives the Attachment's bytes and stored
/// content type, and a thumbnail URL (`api_image/{id}` or
/// `filmstrip/{type}/{id}`) gives its latest bytes as `image/jpeg`, which the
/// source reports for every image. Other references, such as links to
/// external files, and files without stored bytes give `None`.
pub(super) fn stored_file(
    database: &Database,
    storage: &FileStorage,
    reference: &str,
) -> Result<Option<(String, StoredFile)>, ReadError> {
    let connection = database.open_read_only()?;
    connection.busy_timeout(Duration::from_secs(5))?;
    if let Some(id) = reference
        .strip_prefix(STORED_URL_PREFIX)
        .and_then(|id| id.parse::<i64>().ok())
    {
        return Ok(storage.attachment(&connection, id)?);
    }
    let Some(path) = reference.strip_prefix(THUMBNAIL_PREFIX) else {
        return Ok(None);
    };
    if !crate::file_storage::table_exists(&connection, "_fake_sg_thumbnails")? {
        return Ok(None);
    }
    let path = path.split('?').next().unwrap_or_default();
    let thumbnail: Option<i64> = match path.split('/').collect::<Vec<_>>().as_slice() {
        ["api_image", id] => id.parse::<i64>().ok(),
        ["filmstrip", entity_type, id] => connection
            .query_row(
                "SELECT id FROM _fake_sg_thumbnails WHERE entity_type = ?1 AND entity_id = ?2                  AND filmstrip = 1 ORDER BY id DESC LIMIT 1",
                (entity_type, id.parse::<i64>().unwrap_or_default()),
                |row| row.get(0),
            )
            .optional()?,
        _ => None,
    };
    let Some(thumbnail) = thumbnail else {
        return Ok(None);
    };
    Ok(storage
        .thumbnail(&connection, thumbnail)?
        .map(|file| ("image/jpeg".to_owned(), file)))
}

/// Return stored bytes with their content type, streaming files from a storage directory.
pub(super) async fn file_response(content_type: &str, file: StoredFile) -> Response {
    let content_type = match header::HeaderValue::from_str(content_type) {
        Ok(content_type) => content_type,
        Err(error) => {
            eprintln!("Invalid stored upload content type: {error}");
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };
    match file {
        StoredFile::Bytes(bytes) => {
            ([(header::CONTENT_TYPE, content_type)], Body::from(bytes)).into_response()
        }
        StoredFile::Path(path) => {
            let opened = async {
                let file = tokio::fs::File::open(&path).await?;
                let length = file.metadata().await?.len();
                Ok::<_, std::io::Error>((file, length))
            };
            match opened.await {
                Ok((file, length)) => (
                    [
                        (header::CONTENT_TYPE, content_type),
                        (header::CONTENT_LENGTH, header::HeaderValue::from(length)),
                    ],
                    Body::from_stream(tokio_util::io::ReaderStream::new(file)),
                )
                    .into_response(),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => file_not_found(),
                Err(error) => {
                    eprintln!("Stored file read error: {error}");
                    StatusCode::INTERNAL_SERVER_ERROR.into_response()
                }
            }
        }
    }
}

/// Validate `AccessKeyId`, `Expires`, and `Signature` query parameters on a thumbnail URL.
///
/// Matches Shotgun's HTTP 403 responses: `"Forbidden"` when parameters are missing,
/// `"Url Expired"` when `Expires` is in the past, and `"Signature did not match"` when
/// the signature does not match the path and expiration timestamp.
fn verify_thumbnail_signature(
    path: &str,
    query: &BTreeMap<String, String>,
) -> Result<(), (StatusCode, &'static str)> {
    let (Some(access_key), Some(expires_raw), Some(signature)) = (
        query.get("AccessKeyId"),
        query.get("Expires"),
        query.get("Signature"),
    ) else {
        return Err((StatusCode::FORBIDDEN, "Forbidden"));
    };
    let Ok(expires) = expires_raw.parse::<i64>() else {
        return Err((StatusCode::FORBIDDEN, "Url Expired"));
    };
    if expires < now_unix_secs() {
        return Err((StatusCode::FORBIDDEN, "Url Expired"));
    }
    if access_key != DEFAULT_MEDIA_ACCESS_KEY || signature != &sign_thumbnail_path(path, expires) {
        return Err((StatusCode::FORBIDDEN, "Signature did not match"));
    }
    Ok(())
}

/// Serve a thumbnail by its generated ID after validating its signed URL parameters.
pub(super) async fn thumbnail_image(
    Extension(database): Extension<Database>,
    Extension(options): Extension<ServerOptions>,
    Path(id): Path<i64>,
    Query(query): Query<BTreeMap<String, String>>,
) -> Response {
    let path = format!("api_image/{id}");
    if let Err(error) = verify_thumbnail_signature(&path, &query) {
        return error.into_response();
    }
    thumbnail_response(database, options.file_storage, None, id).await
}

/// Serve the current filmstrip associated with a specific entity.
pub(super) async fn thumbnail_filmstrip(
    Extension(schema): Extension<SharedSchema>,
    Extension(database): Extension<Database>,
    Extension(options): Extension<ServerOptions>,
    Path((entity_type, id)): Path<(String, i64)>,
) -> Response {
    thumbnail_response(
        database,
        options.file_storage,
        Some((schema, entity_type)),
        id,
    )
    .await
}

/// Look up thumbnail bytes without exposing SQL errors as missing images.
///
/// A static thumbnail whose upload couldn't be rendered answers like the
/// source: `404 File not found`. Thumbnails are served as `image/jpeg`, which
/// the source also reports for filmstrips whatever their format.
async fn thumbnail_response(
    database: Database,
    storage: FileStorage,
    entity_type: Option<(SharedSchema, String)>,
    id: i64,
) -> Response {
    let result = tokio::task::spawn_blocking(move || -> Result<_, ReadError> {
            let connection = database.open_read_only()?;
            connection.busy_timeout(Duration::from_secs(5))?;
            let exists: bool = connection.query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = '_fake_sg_thumbnails')",
                [],
                |row| row.get(0),
            )?;
            if !exists {
                return Ok(None);
            }
            let row: Option<i64> = if let Some((schema, entity_type)) = entity_type {
                let schema = schema.read().unwrap_or_else(|e| e.into_inner());
                let Some(column) = schema.entities.get(&entity_type)
                    .and_then(|entity| entity.fields.get("filmstrip_image"))
                    .filter(|field| matches!(field.data_type, crate::schema::FieldType::Image(_)))
                    .and_then(|field| field.storage.scalar_column())
                else {
                    return Ok(None);
                };
                let shown: Option<String> = connection.query_row(
                    &format!("SELECT e.{} FROM {} e WHERE e.id = ?1 \
                     AND NOT EXISTS (SELECT 1 FROM _fake_sg_retired_entities r WHERE r.entity_type = ?2 AND r.entity_id = e.id)",
                     crate::schema::quote(column), crate::schema::quote(&entity_type)),
                    (id, &entity_type),
                    |row| row.get(0),
                ).optional()?.flatten();
                if !shown.is_some_and(|url| is_own_filmstrip(&url, &entity_type, id)) {
                    return Ok(None);
                }
                connection.query_row(
                    "SELECT id FROM _fake_sg_thumbnails WHERE entity_type = ?1 AND entity_id = ?2 AND filmstrip = 1 ORDER BY id DESC LIMIT 1",
                    (&entity_type, id),
                    |row| row.get(0),
                ).optional()?
            } else {
                connection.query_row(
                    "SELECT id FROM _fake_sg_thumbnails WHERE id = ?1 AND filmstrip = 0",
                    [id],
                    |row| row.get(0),
                ).optional()?
            };
            let Some(stored) = row else {
                return Ok(None);
            };
            Ok(Some(storage.thumbnail(&connection, stored)?))
        }).await;
    match result {
        Ok(Ok(Some(Some(file)))) => file_response("image/jpeg", file).await,
        Ok(Ok(Some(None))) => file_not_found(),
        Ok(Ok(None)) => StatusCode::NOT_FOUND.into_response(),
        Ok(Err(error)) => {
            eprintln!("Shotgun thumbnail download error: {error}");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
        Err(error) => {
            eprintln!("Shotgun thumbnail download task failed: {error}");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}
