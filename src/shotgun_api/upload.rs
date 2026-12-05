//! Accept and serve uploaded Attachment files and thumbnails stored in SQLite.

use std::{
    collections::BTreeMap,
    path::PathBuf,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use axum::{
    Extension,
    body::Body,
    extract::{Form, Multipart, Path, Query},
    http::{HeaderMap, StatusCode, Uri, header},
    response::{IntoResponse, Response},
};
use rusqlite::{Connection, OpenFlags, OptionalExtension};
use serde_json::Value;
use sha2::{Digest, Sha256};

use super::{identity, permissions::ReadPermissions, read::ReadError, write};
use crate::{ServerOptions, SharedSchema, preferences::SitePreferences};

const STORED_URL_PREFIX: &str = "/_fake_sg/upload/";
const THUMBNAIL_PREFIX: &str = "/_fake_sg/thumbnail/";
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
    pub(super) fn load(database: &std::path::Path) -> Self {
        let Ok(conn) = Connection::open_with_flags(database, OpenFlags::SQLITE_OPEN_READ_ONLY)
        else {
            return Self::default();
        };
        let prefs = SitePreferences::load(&conn);
        Self {
            enable_ssl_urls: prefs.enable_ssl_urls(),
            media_expiration_minutes: prefs.media_expiration(),
        }
    }
}

impl Default for UrlOptions {
    fn default() -> Self {
        Self {
            enable_ssl_urls: false,
            media_expiration_minutes: 15,
        }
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

/// A decoded thumbnail upload and its target entity.
pub(super) struct Thumbnail {
    pub entity_type: String,
    pub entity_id: i64,
    pub filmstrip: bool,
    pub content_type: String,
    pub bytes: Vec<u8>,
}

/// Multipart metadata and one file received from the Python client.
struct UploadForm {
    fields: BTreeMap<String, String>,
    filename: String,
    content_type: String,
    bytes: Vec<u8>,
}

/// Authenticate an upload form with the same credentials as JSON-RPC requests.
///
/// Like the source server, a missing or rejected credential returns
/// `"0\nnot authorized\n"` before the form's other fields are checked.
async fn form_claim(
    schema: &SharedSchema,
    database: &std::path::Path,
    options: ServerOptions,
    fields: &BTreeMap<String, String>,
) -> Result<Option<identity::Claim>, Response> {
    let schema = schema.clone();
    let database = database.to_owned();
    let fields = fields.clone();
    let result = tokio::task::spawn_blocking(move || {
        let schema = schema.read().unwrap_or_else(|e| e.into_inner());
        identity::authenticate_form(&schema, &database, options.authentication, &fields)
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

/// Return an internal URL that can be resolved against each server's current origin.
pub(super) fn stored_url(id: i64) -> String {
    format!("{STORED_URL_PREFIX}{id}")
}

/// Build a stored URL for the thumbnail or entity-specific filmstrip.
pub(super) fn stored_thumbnail_url(
    id: i64,
    entity_type: &str,
    entity_id: i64,
    filmstrip: bool,
) -> String {
    if filmstrip {
        format!("{THUMBNAIL_PREFIX}filmstrip/{entity_type}/{entity_id}")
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
    Extension(database): Extension<PathBuf>,
    Extension(options): Extension<ServerOptions>,
    multipart: Multipart,
) -> Response {
    let form = match parse_form(multipart, "file").await {
        Ok(form) => form,
        Err(response) => return response,
    };
    let claim = match form_claim(&schema, &database, options, &form.fields).await {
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
                .unwrap_or(form.filename),
            content_type: form.content_type,
            created_at: form.fields.get("created_at").cloned(),
            tag_list: form.fields.get("tag_list").cloned(),
            bytes: form.bytes,
        })
    };
    let upload = match parsed() {
        Ok(upload) => upload,
        Err(message) => return format!("0:{message}").into_response(),
    };
    match tokio::task::spawn_blocking(move || {
        let schema = schema.read().unwrap_or_else(|e| e.into_inner());
        write::upload(&schema, &database, upload, claim.as_ref())
    })
    .await
    {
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

/// Read a multipart form with exactly one nonempty named file.
async fn parse_form(mut multipart: Multipart, file_field: &str) -> Result<UploadForm, Response> {
    let mut fields = BTreeMap::new();
    let mut file = None;
    loop {
        let field = match multipart.next_field().await {
            Ok(Some(field)) => field,
            Ok(None) => break,
            Err(error) => return Err((StatusCode::BAD_REQUEST, error.to_string()).into_response()),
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
            let filename = field.file_name().unwrap_or("").to_owned();
            let bytes = match field.bytes().await {
                Ok(bytes) => bytes.to_vec(),
                Err(error) => {
                    return Err((StatusCode::BAD_REQUEST, error.to_string()).into_response());
                }
            };
            file = Some((filename, content_type, bytes));
        } else {
            let value = match field.text().await {
                Ok(value) => value,
                Err(error) => {
                    return Err((StatusCode::BAD_REQUEST, error.to_string()).into_response());
                }
            };
            if fields.insert(name, value).is_some() {
                return Err((StatusCode::BAD_REQUEST, "Duplicate upload field").into_response());
            }
        }
    }
    let (filename, content_type, bytes) =
        file.ok_or_else(|| "0:Missing upload file".into_response())?;
    if bytes.is_empty() {
        return Err("0:Upload file is empty".into_response());
    }
    Ok(UploadForm {
        fields,
        filename,
        content_type,
        bytes,
    })
}

/// Publish a directly uploaded image or filmstrip for the requested entity.
pub(super) async fn publish_thumbnail(
    Extension(schema): Extension<SharedSchema>,
    Extension(database): Extension<PathBuf>,
    Extension(options): Extension<ServerOptions>,
    multipart: Multipart,
) -> Response {
    let form = match parse_form(multipart, "thumb_image").await {
        Ok(form) => form,
        Err(response) => return response,
    };
    let claim = match form_claim(&schema, &database, options, &form.fields).await {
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
    let result = tokio::task::spawn_blocking(move || -> Result<i64, ReadError> {
        let reader = image::ImageReader::new(std::io::Cursor::new(&form.bytes))
            .with_guessed_format()
            .map_err(|error| ReadError::Fault(format!("Invalid thumbnail: {error}")))?;
        let format = reader
            .format()
            .ok_or_else(|| ReadError::Fault("Unsupported thumbnail image".into()))?;
        let image = reader
            .decode()
            .map_err(|error| ReadError::Fault(format!("Invalid thumbnail: {error}")))?;
        let (content_type, bytes) = if filmstrip {
            (format.to_mime_type().to_owned(), form.bytes)
        } else {
            ("image/jpeg".to_owned(), render_thumbnail(image)?)
        };
        let schema = schema.read().unwrap_or_else(|e| e.into_inner());
        write::upload_thumbnail(
            &schema,
            &database,
            Thumbnail {
                entity_type,
                entity_id,
                filmstrip,
                content_type,
                bytes,
            },
            claim.as_ref(),
        )
    })
    .await;
    match result {
        Ok(Ok(id)) => format!("1:{id}").into_response(),
        Ok(Err(ReadError::Fault(message))) => format!("0:{message}").into_response(),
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

/// Render a static image at the source's observed width and JPEG quality.
fn render_thumbnail(image: image::DynamicImage) -> Result<Vec<u8>, ReadError> {
    let width = u64::from(image.width());
    let height = u64::from(image.height());
    if width == 0 || height == 0 {
        return Err(ReadError::Fault(
            "Thumbnail dimensions cannot be zero".into(),
        ));
    }
    let target_height = ((height * 232 + width / 2) / width).max(1);
    let target_height = u16::try_from(target_height)
        .map(u32::from)
        .map_err(|_| ReadError::Fault("Thumbnail dimensions exceed JPEG limits".into()))?;
    let rgba = image
        .resize_exact(232, target_height, image::imageops::FilterType::Lanczos3)
        .to_rgba8();
    let rgb = image::RgbImage::from_fn(232, target_height, |x, y| {
        let pixel = rgba.get_pixel(x, y).0;
        let alpha = u16::from(pixel[3]);
        image::Rgb([
            ((u16::from(pixel[0]) * alpha + 127) / 255) as u8,
            ((u16::from(pixel[1]) * alpha + 127) / 255) as u8,
            ((u16::from(pixel[2]) * alpha + 127) / 255) as u8,
        ])
    });
    let mut bytes = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut bytes, 90)
        .encode_image(&rgb)
        .map_err(|error| ReadError::Fault(format!("Could not encode thumbnail: {error}")))?;
    Ok(bytes)
}

/// Share an existing thumbnail using the form submitted by `Shotgun.share_thumbnail`.
pub(super) async fn share_thumbnail(
    Extension(schema): Extension<SharedSchema>,
    Extension(database): Extension<PathBuf>,
    Extension(options): Extension<ServerOptions>,
    Form(form): Form<BTreeMap<String, String>>,
) -> Response {
    let claim = match form_claim(&schema, &database, options, &form).await {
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
        )
    })
    .await
    {
        Ok(Ok(Some(id))) => format!("1:{id}").into_response(),
        Ok(Ok(None)) => "1:".into_response(),
        Ok(Err(ReadError::Fault(message))) => format!("0:{message}").into_response(),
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
    Extension(database): Extension<PathBuf>,
    Extension(options): Extension<ServerOptions>,
    headers: HeaderMap,
    uri: Uri,
    Path(id): Path<i64>,
) -> Response {
    let token = super::web::cookie(&headers, "_session_id").map(str::to_owned);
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
        let connection = Connection::open_with_flags(database, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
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
        if !table_exists("_fake_sg_uploads")? {
            return Ok(Err(Some(Unavailable::NoFile)));
        }
        let file: Option<(String, Vec<u8>)> = connection
            .query_row(
                "SELECT content_type, contents FROM _fake_sg_uploads WHERE attachment_id = ?1",
                [id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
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
        Ok(Ok(Ok(file))) => file_response(file),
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
        Ok(Ok(Err(Some(Unavailable::NoFile)))) => html(StatusCode::NOT_FOUND, "File not found"),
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

/// Return an uploaded file using its validated stored content type.
fn file_response((content_type, bytes): (String, Vec<u8>)) -> Response {
    match header::HeaderValue::from_str(&content_type) {
        Ok(content_type) => {
            ([(header::CONTENT_TYPE, content_type)], Body::from(bytes)).into_response()
        }
        Err(error) => {
            eprintln!("Invalid stored upload content type: {error}");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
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
    Extension(database): Extension<PathBuf>,
    Path(id): Path<i64>,
    Query(query): Query<BTreeMap<String, String>>,
) -> Response {
    let path = format!("api_image/{id}");
    if let Err(error) = verify_thumbnail_signature(&path, &query) {
        return error.into_response();
    }
    thumbnail_response(database, None, id).await
}

/// Serve the current filmstrip associated with a specific entity.
pub(super) async fn thumbnail_filmstrip(
    Extension(schema): Extension<SharedSchema>,
    Extension(database): Extension<PathBuf>,
    Path((entity_type, id)): Path<(String, i64)>,
) -> Response {
    thumbnail_response(database, Some((schema, entity_type)), id).await
}

/// Look up thumbnail bytes without exposing SQL errors as missing images.
async fn thumbnail_response(
    database: PathBuf,
    entity_type: Option<(SharedSchema, String)>,
    id: i64,
) -> Response {
    let result = tokio::task::spawn_blocking(move || -> Result<_, ReadError> {
            let connection = Connection::open_with_flags(database, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
            connection.busy_timeout(Duration::from_secs(5))?;
            let exists: bool = connection.query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = '_fake_sg_thumbnails')",
                [],
                |row| row.get(0),
            )?;
            if !exists {
                return Ok(None);
            }
            let row: Option<(String, Vec<u8>)> = if let Some((schema, entity_type)) = entity_type {
                let schema = schema.read().unwrap_or_else(|e| e.into_inner());
                let Some(column) = schema.entities.get(&entity_type)
                    .and_then(|entity| entity.fields.get("filmstrip_image"))
                    .filter(|field| matches!(field.data_type, crate::schema::FieldType::Image(_)))
                    .and_then(|field| field.storage.scalar_column())
                else {
                    return Ok(None);
                };
                let active: bool = connection.query_row(
                    &format!("SELECT EXISTS(SELECT 1 FROM {} e WHERE e.id = ?1 AND e.{} = ?2 \
                     AND NOT EXISTS (SELECT 1 FROM _fake_sg_retired_entities r WHERE r.entity_type = ?3 AND r.entity_id = e.id))",
                     crate::schema::quote(&entity_type), crate::schema::quote(column)),
                    (id, stored_thumbnail_url(0, &entity_type, id, true), &entity_type),
                    |row| row.get(0),
                )?;
                if !active {
                    return Ok(None);
                }
                connection.query_row(
                    "SELECT content_type, contents FROM _fake_sg_thumbnails WHERE entity_type = ?1 AND entity_id = ?2 AND filmstrip = 1 ORDER BY id DESC LIMIT 1",
                    (&entity_type, id),
                    |row| Ok((row.get(0)?, row.get(1)?)),
                ).optional()?
            } else {
                connection.query_row(
                    "SELECT content_type, contents FROM _fake_sg_thumbnails WHERE id = ?1 AND filmstrip = 0",
                    [id],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                ).optional()?
            };
            Ok(row)
        }).await;
    match result {
        Ok(Ok(Some(file))) => file_response(file),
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

#[cfg(test)]
mod tests {
    //! Check the source-observed static thumbnail format and dimensions.

    use super::*;

    /// Resize source-observed aspect ratios to JPEG without changing their shape.
    #[test]
    fn static_thumbnail_geometry_matches_source() {
        for (width, height, expected_height) in [
            (512, 300, 136),
            (512, 512, 232),
            (100, 300, 696),
            (500, 100, 46),
            (1, 1, 232),
            (100, 1, 2),
            (100, 50, 116),
        ] {
            let image = image::DynamicImage::new_rgb8(width, height);
            let bytes = render_thumbnail(image).unwrap();
            assert_eq!(
                image::guess_format(&bytes).unwrap(),
                image::ImageFormat::Jpeg
            );
            let rendered = image::load_from_memory(&bytes).unwrap();
            assert_eq!(
                (rendered.width(), rendered.height()),
                (232, expected_height)
            );
        }
    }

    /// Flatten transparent pixels onto black and reject dimensions JPEG cannot encode.
    #[test]
    fn static_thumbnail_handles_transparency_and_size_limits() {
        let rgba = image::RgbaImage::from_pixel(1, 1, image::Rgba([255, 0, 0, 0]));
        let bytes = render_thumbnail(image::DynamicImage::ImageRgba8(rgba)).unwrap();
        let rendered = image::load_from_memory(&bytes).unwrap().to_rgb8();
        assert_eq!(rendered.get_pixel(0, 0).0, [0, 0, 0]);
        let too_tall = image::DynamicImage::new_rgb8(1, 283);
        assert!(render_thumbnail(too_tall).is_err());
    }
}
