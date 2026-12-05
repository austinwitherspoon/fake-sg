//! HTTP entry points used by the Python `shotgun_api3` client.
//!
//! Most routes report that their behavior is not implemented. Direct
//! cloud uploads and arbitrary attachment URLs are supplied at runtime by the
//! server or caller, so they do not have a fixed Shotgun route to register.
//! The Python client sends all fixed `/upload` POST requests through
//! `Shotgun._send_form`.

use std::path::PathBuf;

use axum::{
    Extension, Json, Router,
    body::Bytes,
    extract::DefaultBodyLimit,
    http::{HeaderMap, StatusCode, Uri, header},
    response::{IntoResponse, Response},
    routing::{any, get, post},
};
use rusqlite::{Connection, OpenFlags};
use serde_json::{Value, json};

use crate::{ServerOptions, SharedSchema, preferences::SitePreferences};

mod activity;
mod computed;
mod decimal;
mod dependency;
mod event_log;
mod export_page;
mod follow;
pub(crate) mod footage;
mod identity;
mod nav;
mod note_thread;
mod permissions;
mod read;
mod ruby;
mod schedule;
mod schema_ops;
mod smart_cut;
mod subscriptions;
mod summarize;
mod text_search;
mod upload;
mod url;
mod user_state;
mod web;
mod write;

/// Register the client's fixed server routes so both server entry points share them.
///
/// Upload routes accept bodies up to the file storage's size limit: 64 MiB
/// for SQLite storage, and no limit with a storage directory.
pub fn routes(file_storage: &crate::file_storage::FileStorage) -> Router {
    let body_limit = || match file_storage.size_limit() {
        // Leave room for the multipart form's other fields and boundaries.
        Some(limit) => DefaultBodyLimit::max(limit + 1024 * 1024),
        None => DefaultBodyLimit::disable(),
    };
    Router::new()
        .route("/api3/json", post(json_rpc))
        .route("/upload/share_thumbnail", post(upload::share_thumbnail))
        .route("/upload/api_link_file", post(link_file))
        .route(
            "/upload/publish_thumbnail",
            post(upload::publish_thumbnail).layer(body_limit()),
        )
        .route(
            "/upload/upload_file",
            post(upload::upload_file).layer(body_limit()),
        )
        .route("/upload/api_get_upload_link_info", post(upload_link_info))
        .route(
            "/upload/api_get_upload_link_for_part",
            post(upload_part_link),
        )
        .route(
            "/upload/api_complete_multipart_upload",
            post(complete_multipart_upload),
        )
        .route("/upload/get_thumbnail_url", any(upload::get_thumbnail_url))
        .route(
            "/file_serve/attachment/{id}",
            get(upload::download_attachment),
        )
        .route("/thumbnail/api_image/{id}", get(upload::thumbnail_image))
        .route(
            "/thumbnail/filmstrip/{entity_type}/{id}",
            get(upload::thumbnail_filmstrip),
        )
        .merge(web::routes())
        .fallback(prefixed_route)
}

/// Return an explicit HTTP error until a Shotgun endpoint is implemented.
pub(super) fn not_implemented() -> (StatusCode, &'static str) {
    (
        StatusCode::NOT_IMPLEMENTED,
        "Shotgun API endpoint is not implemented",
    )
}

/// Supported Shotgun JSON-RPC method names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RpcMethod {
    Info,
    Read,
    Create,
    Update,
    Delete,
    Revive,
    Batch,
    GetSessionToken,
    PreferencesRead,
    WorkScheduleRead,
    WorkScheduleUpdate,
    SchemaRead,
    SchemaEntityRead,
    SchemaFieldRead,
    SchemaFieldCreate,
    SchemaFieldUpdate,
    SchemaFieldDelete,
    Summarize,
    QueryDisplayNameCache,
    Follow,
    Unfollow,
    Followers,
    Following,
    UserSubscriptionsRead,
    UserSubscriptionsCreate,
    NoteThreadContents,
    ActivityStream,
    NavExpand,
    NavSearch,
    ExportPage,
    UpdateProjectLastAccessed,
}

impl RpcMethod {
    /// Tell whether the source server checks this method's parameters before
    /// it rejects a supplied credential.
    ///
    /// Observed on a real site: schema reads, user subscriptions, and session
    /// requests check the credential first.
    fn validates_first(self) -> bool {
        !matches!(
            self,
            Self::Info
                | Self::GetSessionToken
                | Self::SchemaRead
                | Self::SchemaEntityRead
                | Self::UserSubscriptionsRead
                | Self::UserSubscriptionsCreate
        )
    }

    /// Parse a JSON-RPC `method_name` into a supported method variant.
    fn parse(name: &str) -> Option<Self> {
        match name {
            "info" => Some(Self::Info),
            "read" => Some(Self::Read),
            "create" => Some(Self::Create),
            "update" => Some(Self::Update),
            "delete" => Some(Self::Delete),
            "revive" => Some(Self::Revive),
            "batch" => Some(Self::Batch),
            "get_session_token" => Some(Self::GetSessionToken),
            "preferences_read" => Some(Self::PreferencesRead),
            "work_schedule_read" => Some(Self::WorkScheduleRead),
            "work_schedule_update" => Some(Self::WorkScheduleUpdate),
            "schema_read" => Some(Self::SchemaRead),
            "schema_entity_read" => Some(Self::SchemaEntityRead),
            "schema_field_read" => Some(Self::SchemaFieldRead),
            "schema_field_create" => Some(Self::SchemaFieldCreate),
            "schema_field_update" => Some(Self::SchemaFieldUpdate),
            "schema_field_delete" => Some(Self::SchemaFieldDelete),
            "summarize" => Some(Self::Summarize),
            "query_display_name_cache" => Some(Self::QueryDisplayNameCache),
            "follow" => Some(Self::Follow),
            "unfollow" => Some(Self::Unfollow),
            "followers" => Some(Self::Followers),
            "following" => Some(Self::Following),
            "user_subscriptions_read" => Some(Self::UserSubscriptionsRead),
            "user_subscriptions_create" => Some(Self::UserSubscriptionsCreate),
            "note_thread_contents" => Some(Self::NoteThreadContents),
            "activity_stream" => Some(Self::ActivityStream),
            "nav_expand" => Some(Self::NavExpand),
            "nav_search" => Some(Self::NavSearch),
            "export_page" => Some(Self::ExportPage),
            "update_project_last_accessed_by_current_user" => Some(Self::UpdateProjectLastAccessed),
            _ => None,
        }
    }
}

/// Extract the read parameters object from the expected `[auth, read_params]` tuple.
fn read_params(payload: &Value) -> Option<&Value> {
    let [_, params] = payload.get("params")?.as_array()?.as_slice() else {
        return None;
    };
    Some(params)
}

/// Convert an authentication failure into the source server's JSON-RPC fault.
fn auth_fault(error: identity::AuthError) -> Response {
    match error {
        identity::AuthError::Missing(message) => Json(json!({
            "exception": true, "message": message, "error_code": 103
        }))
        .into_response(),
        identity::AuthError::Denied(message) => Json(json!({
            "exception": true, "message": message, "error_code": 102
        }))
        .into_response(),
        identity::AuthError::Uncaught(message) => {
            Json(json!({"exception": true, "message": message})).into_response()
        }
        identity::AuthError::Internal(error) => {
            eprintln!("Shotgun authentication internal error: {error}");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

/// Return the `info()` payload, which needs no authentication.
///
/// Keys and order follow the source server. Values describe what `fake-sg`
/// supports: no S3 uploads, no browser or app-session-launcher login flows,
/// and only the default (password) authentication method. The page limit
/// comes from the cloned `api_max_entities_per_page` preference.
async fn server_info(database: PathBuf) -> Response {
    let result = tokio::task::spawn_blocking(move || -> Result<i64, rusqlite::Error> {
        let conn = Connection::open_with_flags(&database, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        Ok(SitePreferences::load(&conn)?.api_max_entities_per_page())
    })
    .await;
    match result {
        Ok(Ok(page_limit)) => Json(json!({
            "version": [8, 87, 0],
            "full_version": [8, 87, 0, 0],
            // S3 must stay off unless fake-sg implements the S3-style upload
            // endpoints (`/upload/api_get_upload_link_info`,
            // `api_get_upload_link_for_part`, `api_complete_multipart_upload`,
            // `api_link_file`) and the storage PUT target they hand out.
            // `shotgun_api3` sends `upload()` and thumbnail uploads through
            // those routes whenever `s3_direct_uploads_enabled` is true, and
            // they are 501 stubs; while it is false the client uses
            // `/upload/upload_file` and `/upload/publish_thumbnail` instead.
            "s3_uploads_enabled": false,
            "s3_direct_uploads_enabled": false,
            "s3_enabled_upload_types": {},
            "shotgunlocalhost_browser_integration_enabled": false,
            "unified_login_flow_enabled": false,
            "authentication_app_session_launcher_enabled": false,
            "analytics_site_id": null,
            "analytics_site_name": null,
            "user_authentication_method": "default",
            "api_max_entities_per_page": page_limit,
        }))
        .into_response(),
        Ok(Err(error)) => {
            eprintln!("Shotgun info internal error: {error}");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
        Err(error) => {
            eprintln!("Shotgun info task failed: {error}");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

/// Extract the optional `session_uuid` from the JSON-RPC authentication object.
fn request_session_uuid(payload: &Value) -> Option<String> {
    payload
        .get("params")
        .and_then(Value::as_array)
        .and_then(|params| params.first())
        .and_then(|auth| auth.get("session_uuid"))
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

/// Handle JSON-RPC requests carrying a `method_name` and parameters.
///
/// `Shotgun._call_rpc` uses this single endpoint for `info`, `find`/`find_one`
/// (`read`), `summarize`, `create`, `update`, `delete`, `revive`, `batch`,
/// `work_schedule_read`, `work_schedule_update`, `export_page`, `follow`,
/// `unfollow`, `followers`, `following`, `schema_entity_read`, `schema_read`,
/// `schema_field_read`, `schema_field_create`, `schema_field_update`,
/// `schema_field_delete`, `update_project_last_accessed` (RPC
/// `update_project_last_accessed_by_current_user`), `note_thread_read` (RPC
/// `note_thread_contents`), `text_search` (RPC `query_display_name_cache`),
/// `activity_stream_read` (RPC `activity_stream`), `nav_expand`,
/// `nav_search_string`/`nav_search_entity` (RPC `nav_search`),
/// `get_session_token`, `preferences_read`, `user_subscriptions_read`, and
/// `user_subscriptions_create`. `authenticate_human_user` calls `find_one`;
/// `Shotgun.__init__`, `server_info`, and `server_caps` can trigger `info`.
/// Attachment authentication and thumbnail uploads can also trigger
/// `get_session_token`, `find_one`, or other calls indirectly.
async fn json_rpc(
    Extension(schema): Extension<SharedSchema>,
    Extension(database): Extension<PathBuf>,
    Extension(options): Extension<ServerOptions>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if body.is_empty() {
        return not_implemented().into_response();
    }
    let payload: Value = match serde_json::from_slice(&body) {
        Ok(payload) => payload,
        Err(_) => return (StatusCode::BAD_REQUEST, "Invalid JSON").into_response(),
    };
    let method = payload
        .get("method_name")
        .and_then(Value::as_str)
        .and_then(RpcMethod::parse);
    let origin = headers
        .get(header::HOST)
        .and_then(|host| host.to_str().ok())
        .and_then(|host| host.parse::<axum::http::uri::Authority>().ok())
        .map(|authority| format!("http://{authority}"));
    let Some(rpc_method) = method else {
        return not_implemented().into_response();
    };
    if rpc_method == RpcMethod::Info {
        return server_info(database).await;
    }
    let auth_schema = schema.clone();
    let auth_database = database.clone();
    let auth_payload = payload.clone();
    let caller = tokio::task::spawn_blocking(move || {
        let schema = auth_schema.read().unwrap_or_else(|e| e.into_inner());
        let name = auth_payload
            .get("method_name")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let caller = identity::authenticate_rpc(
            &schema,
            &auth_database,
            options.authentication,
            name,
            &auth_payload,
        )?;
        if rpc_method == RpcMethod::GetSessionToken {
            identity::issue_session(&schema, &auth_database, &caller)
                .map(|session| (caller, Some(session)))
        } else {
            Ok((caller, None))
        }
    })
    .await;
    let caller = match caller {
        Ok(Ok((_, Some(session)))) => return Json(session).into_response(),
        Ok(Ok((caller, None))) => caller,
        Ok(Err(identity::AuthError::Denied(message))) if rpc_method.validates_first() => {
            return argument_fault_or_denied(
                rpc_method, schema, database, payload, origin, message,
            )
            .await;
        }
        Ok(Err(error)) => return auth_fault(error),
        Err(error) => {
            eprintln!("Shotgun authentication task failed: {error}");
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };
    let is_subscription = matches!(
        rpc_method,
        RpcMethod::UserSubscriptionsRead | RpcMethod::UserSubscriptionsCreate
    );
    if is_subscription && !options.user_subscriptions {
        // Like the reference server, any valid credential gets this fault before
        // the parameters are looked at.
        let name = payload["method_name"].as_str().unwrap_or_default();
        return Json(subscriptions::not_found(name)).into_response();
    }
    dispatch(
        rpc_method,
        schema,
        database,
        payload,
        Some(caller.claim),
        origin,
    )
    .await
}

/// Report a rejected credential, unless the request's parameters are invalid.
///
/// For most methods the source server validates parameters before it checks a
/// credential that was supplied but rejected, so an argument fault wins over
/// the authentication fault. Faults the source finds later, such as CRUD
/// errors and failed nested batch requests, leave the authentication fault in
/// place. To find out, the request runs without a caller or permissions
/// against a throwaway copy of the database and schema, so nothing it does is
/// kept or seen by anyone else.
async fn argument_fault_or_denied(
    rpc_method: RpcMethod,
    schema: SharedSchema,
    database: PathBuf,
    payload: Value,
    origin: Option<String>,
    denied: String,
) -> Response {
    let copy = tokio::task::spawn_blocking(move || scratch_copy(&schema, &database)).await;
    let (directory, scratch_schema, scratch_database) = match copy {
        Ok(Ok(copy)) => copy,
        Ok(Err(error)) => {
            eprintln!("Shotgun argument check copy failed: {error}");
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
        Err(error) => {
            eprintln!("Shotgun argument check task failed: {error}");
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };
    let name = payload
        .get("method_name")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let response = dispatch(
        rpc_method,
        scratch_schema,
        scratch_database,
        payload,
        None,
        origin,
    )
    .await;
    drop(directory);
    let (parts, body) = response.into_parts();
    let Ok(bytes) = axum::body::to_bytes(body, usize::MAX).await else {
        return auth_fault(identity::AuthError::Denied(denied));
    };
    let message = serde_json::from_slice::<Value>(&bytes)
        .ok()
        .and_then(|value| {
            (value.get("exception") == Some(&Value::Bool(true)))
                .then(|| value.get("message")?.as_str().map(str::to_owned))
                .flatten()
        });
    match message {
        Some(message) if is_argument_fault(&name, &message) => {
            Response::from_parts(parts, axum::body::Body::from(bytes))
        }
        _ => auth_fault(identity::AuthError::Denied(denied)),
    }
}

/// Copy the database and schema so a request can run without lasting effects.
///
/// The copy drops cloned permission data, because the request runs without a
/// caller whose role could be checked. The returned directory removes the copy
/// when dropped.
fn scratch_copy(
    schema: &SharedSchema,
    database: &std::path::Path,
) -> Result<(tempfile::TempDir, SharedSchema, PathBuf), Box<dyn std::error::Error + Send + Sync>> {
    let directory = tempfile::tempdir()?;
    let copy = directory.path().join("scratch.sqlite");
    let source = Connection::open_with_flags(database, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    source.execute("VACUUM INTO ?1", [copy.to_string_lossy()])?;
    drop(source);
    let scratch = Connection::open(&copy)?;
    scratch.execute_batch(
        "DROP TABLE IF EXISTS _fake_sg_permission_data;
         DROP TABLE IF EXISTS _fake_sg_permission_roles;
         DROP TABLE IF EXISTS _fake_sg_permission_rules;
         DROP TABLE IF EXISTS _fake_sg_permission_rule_types;",
    )?;
    drop(scratch);
    let schema = schema.read().unwrap_or_else(|e| e.into_inner()).clone();
    Ok((
        directory,
        std::sync::Arc::new(std::sync::RwLock::new(schema)),
        copy,
    ))
}

/// Tell whether a fault comes from the source server's parameter checks.
///
/// Those faults name the method (`API read() ...`) and are not CRUD errors,
/// failed nested batch requests, or features `fake-sg` has not implemented.
fn is_argument_fault(method: &str, message: &str) -> bool {
    message.starts_with(&format!("API {method}() "))
        && !message.contains("CRUD ERROR")
        && !message.contains(" failed.  All requests rolled back.")
        && !message.contains("is not implemented")
}

/// Run an authenticated JSON-RPC method and build its response.
///
/// `claim` is the caller writes are attributed to and whose permissions
/// apply; `None` runs the method without a caller, as the argument check does.
async fn dispatch(
    rpc_method: RpcMethod,
    schema: SharedSchema,
    database: PathBuf,
    payload: Value,
    claim: Option<identity::Claim>,
    origin: Option<String>,
) -> Response {
    let method = Some(rpc_method);
    match method {
        Some(RpcMethod::PreferencesRead) => {
            let params = read_params(&payload).cloned();
            let Some(raw_prefs) = params
                .as_ref()
                .and_then(|p| p.get("prefs"))
                .and_then(Value::as_array)
            else {
                return Json(json!({
                    "exception": true,
                    "error_code": 103,
                    "message": "API preferences_read() 'prefs' must be an array."
                }))
                .into_response();
            };
            let requested: Vec<String> = raw_prefs
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect();
            let result = tokio::task::spawn_blocking(move || -> Result<Value, rusqlite::Error> {
                let conn =
                    Connection::open_with_flags(&database, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
                let prefs = SitePreferences::load(&conn)?;
                Ok(Value::Object(prefs.preferences_read(&requested)))
            })
            .await;
            match result {
                Ok(Ok(value)) => Json(value).into_response(),
                Ok(Err(error)) => {
                    eprintln!("Shotgun preferences_read internal error: {error}");
                    StatusCode::INTERNAL_SERVER_ERROR.into_response()
                }
                Err(error) => {
                    eprintln!("Shotgun preferences_read task failed: {error}");
                    StatusCode::INTERNAL_SERVER_ERROR.into_response()
                }
            }
        }
        Some(RpcMethod::Read) => {
            let params = read_params(&payload).cloned();
            let result = tokio::task::spawn_blocking(move || {
                let schema = schema.read().unwrap_or_else(|e| e.into_inner());
                let url_options = upload::UrlOptions::load(&database)?;
                read::read(&schema, &database, params.as_ref(), claim.as_ref())
                    .map(|value| (value, url_options))
            })
            .await;
            match result {
                Ok(Ok((mut value, url_options))) => {
                    match upload::expand_urls(&mut value, origin.as_deref(), url_options) {
                        Ok(()) => Json(json!({"results": value})).into_response(),
                        Err(message) => (StatusCode::BAD_REQUEST, message).into_response(),
                    }
                }
                Ok(Err(read::ReadError::Fault(message))) => Json(json!({
                    "exception": true, "error_code": 104, "message": message
                }))
                .into_response(),
                Ok(Err(read::ReadError::Internal(error))) => {
                    eprintln!("Shotgun read internal error: {error}");
                    StatusCode::INTERNAL_SERVER_ERROR.into_response()
                }
                Err(error) => {
                    eprintln!("Shotgun read task failed: {error}");
                    StatusCode::INTERNAL_SERVER_ERROR.into_response()
                }
            }
        }
        Some(
            RpcMethod::Create
            | RpcMethod::Update
            | RpcMethod::Delete
            | RpcMethod::Revive
            | RpcMethod::Batch,
        ) => {
            let session_uuid = request_session_uuid(&payload);
            let params = read_params(&payload).cloned();
            let method = match method {
                Some(RpcMethod::Create) => "create",
                Some(RpcMethod::Update) => "update",
                Some(RpcMethod::Delete) => "delete",
                Some(RpcMethod::Batch) => "batch",
                _ => "revive",
            };
            let write_origin = origin.clone();
            let result = tokio::task::spawn_blocking(move || {
                let schema = schema.read().unwrap_or_else(|e| e.into_inner());
                let value = write::write(
                    &schema,
                    &database,
                    method,
                    params.as_ref(),
                    write_origin.as_deref(),
                    claim.as_ref(),
                    session_uuid.as_deref(),
                )?;
                let url_options = upload::UrlOptions::load(&database)?;
                Ok::<_, read::ReadError>((value, url_options))
            })
            .await;
            match result {
                Ok(Ok((mut value, url_options))) => {
                    match upload::expand_urls(&mut value, origin.as_deref(), url_options) {
                        Ok(()) => Json(json!({"results": value})).into_response(),
                        Err(message) => (StatusCode::BAD_REQUEST, message).into_response(),
                    }
                }
                Ok(Err(read::ReadError::Fault(message))) => Json(json!({
                    "exception": true, "error_code": 104, "message": message
                }))
                .into_response(),
                Ok(Err(read::ReadError::Internal(error))) => {
                    eprintln!("Shotgun {method} internal error: {error}");
                    StatusCode::INTERNAL_SERVER_ERROR.into_response()
                }
                Err(error) => {
                    eprintln!("Shotgun {method} task failed: {error}");
                    StatusCode::INTERNAL_SERVER_ERROR.into_response()
                }
            }
        }
        Some(RpcMethod::WorkScheduleRead) => {
            let params = read_params(&payload).cloned();
            let result = tokio::task::spawn_blocking(move || {
                let schema = schema.read().unwrap_or_else(|e| e.into_inner());
                schedule::work_schedule_read(&schema, &database, params.as_ref())
            })
            .await;
            match result {
                Ok(Ok(value)) => Json(json!({"results": value})).into_response(),
                Ok(Err(read::ReadError::Fault(message))) => Json(json!({
                    "exception": true, "error_code": 104, "message": message
                }))
                .into_response(),
                Ok(Err(read::ReadError::Internal(error))) => {
                    eprintln!("Shotgun work_schedule_read internal error: {error}");
                    StatusCode::INTERNAL_SERVER_ERROR.into_response()
                }
                Err(error) => {
                    eprintln!("Shotgun work_schedule_read task failed: {error}");
                    StatusCode::INTERNAL_SERVER_ERROR.into_response()
                }
            }
        }
        Some(RpcMethod::WorkScheduleUpdate) => {
            let session_uuid = request_session_uuid(&payload);
            let params = read_params(&payload).cloned();
            let result = tokio::task::spawn_blocking(move || {
                let schema = schema.read().unwrap_or_else(|e| e.into_inner());
                write::work_schedule_update(
                    &schema,
                    &database,
                    params.as_ref(),
                    claim.as_ref(),
                    session_uuid.as_deref(),
                )
            })
            .await;
            match result {
                Ok(Ok(value)) => Json(json!({"results": value})).into_response(),
                Ok(Err(read::ReadError::Fault(message))) => Json(json!({
                    "exception": true, "error_code": 104, "message": message
                }))
                .into_response(),
                Ok(Err(read::ReadError::Internal(error))) => {
                    eprintln!("Shotgun work_schedule_update internal error: {error}");
                    StatusCode::INTERNAL_SERVER_ERROR.into_response()
                }
                Err(error) => {
                    eprintln!("Shotgun work_schedule_update task failed: {error}");
                    StatusCode::INTERNAL_SERVER_ERROR.into_response()
                }
            }
        }
        Some(RpcMethod::SchemaRead | RpcMethod::SchemaEntityRead | RpcMethod::SchemaFieldRead) => {
            let params = read_params(&payload).cloned();
            let method_kind = rpc_method;
            let method_name = match method_kind {
                RpcMethod::SchemaRead => "schema_read",
                RpcMethod::SchemaEntityRead => "schema_entity_read",
                _ => "schema_field_read",
            };
            let result = tokio::task::spawn_blocking(move || {
                let schema = schema.read().unwrap_or_else(|e| e.into_inner());
                match method_kind {
                    RpcMethod::SchemaRead => {
                        schema_ops::schema_read(&schema, &database, params.as_ref())
                    }
                    RpcMethod::SchemaEntityRead => {
                        schema_ops::schema_entity_read(&schema, &database, params.as_ref())
                    }
                    _ => schema_ops::schema_field_read(&schema, &database, params.as_ref()),
                }
            })
            .await;
            match result {
                Ok(Ok(value)) => Json(json!({"results": value})).into_response(),
                Ok(Err(read::ReadError::Fault(message))) => Json(json!({
                    "exception": true, "error_code": 104, "message": message
                }))
                .into_response(),
                Ok(Err(read::ReadError::Internal(error))) => {
                    eprintln!("Shotgun {method_name} internal error: {error}");
                    StatusCode::INTERNAL_SERVER_ERROR.into_response()
                }
                Err(error) => {
                    eprintln!("Shotgun {method_name} task failed: {error}");
                    StatusCode::INTERNAL_SERVER_ERROR.into_response()
                }
            }
        }
        Some(
            RpcMethod::SchemaFieldCreate
            | RpcMethod::SchemaFieldUpdate
            | RpcMethod::SchemaFieldDelete,
        ) => {
            let session_uuid = request_session_uuid(&payload);
            let params = read_params(&payload).cloned();
            let method_kind = rpc_method;
            let method_name = match method_kind {
                RpcMethod::SchemaFieldCreate => "schema_field_create",
                RpcMethod::SchemaFieldUpdate => "schema_field_update",
                _ => "schema_field_delete",
            };
            let result = tokio::task::spawn_blocking(move || {
                let mut schema = schema.write().unwrap_or_else(|e| e.into_inner());
                match method_kind {
                    RpcMethod::SchemaFieldCreate => schema_ops::schema_field_create(
                        &mut schema,
                        &database,
                        params.as_ref(),
                        claim.as_ref(),
                        session_uuid.as_deref(),
                    ),
                    RpcMethod::SchemaFieldUpdate => schema_ops::schema_field_update(
                        &mut schema,
                        &database,
                        params.as_ref(),
                        claim.as_ref(),
                        session_uuid.as_deref(),
                    ),
                    _ => schema_ops::schema_field_delete(
                        &mut schema,
                        &database,
                        params.as_ref(),
                        claim.as_ref(),
                        session_uuid.as_deref(),
                    ),
                }
            })
            .await;
            match result {
                Ok(Ok(value)) => Json(json!({"results": value})).into_response(),
                Ok(Err(read::ReadError::Fault(message))) => Json(json!({
                    "exception": true, "error_code": 104, "message": message
                }))
                .into_response(),
                Ok(Err(read::ReadError::Internal(error))) => {
                    eprintln!("Shotgun {method_name} internal error: {error}");
                    StatusCode::INTERNAL_SERVER_ERROR.into_response()
                }
                Err(error) => {
                    eprintln!("Shotgun {method_name} task failed: {error}");
                    StatusCode::INTERNAL_SERVER_ERROR.into_response()
                }
            }
        }
        Some(RpcMethod::Summarize) => {
            let params = read_params(&payload).cloned();
            let result = tokio::task::spawn_blocking(move || {
                let schema = schema.read().unwrap_or_else(|e| e.into_inner());
                summarize::summarize(&schema, &database, params.as_ref(), claim.as_ref())
            })
            .await;
            match result {
                Ok(Ok(value)) => Json(json!({"results": value})).into_response(),
                Ok(Err(read::ReadError::Fault(message))) => Json(json!({
                    "exception": true, "error_code": 104, "message": message
                }))
                .into_response(),
                Ok(Err(read::ReadError::Internal(error))) => {
                    eprintln!("Shotgun summarize internal error: {error}");
                    StatusCode::INTERNAL_SERVER_ERROR.into_response()
                }
                Err(error) => {
                    eprintln!("Shotgun summarize task failed: {error}");
                    StatusCode::INTERNAL_SERVER_ERROR.into_response()
                }
            }
        }
        Some(RpcMethod::QueryDisplayNameCache) => {
            let params = read_params(&payload).cloned();
            let result = tokio::task::spawn_blocking(move || {
                let schema = schema.read().unwrap_or_else(|e| e.into_inner());
                let url_options = upload::UrlOptions::load(&database)?;
                text_search::text_search(&schema, &database, params.as_ref(), claim.as_ref())
                    .map(|value| (value, url_options))
            })
            .await;
            match result {
                Ok(Ok((mut value, url_options))) => {
                    match upload::expand_urls(&mut value, origin.as_deref(), url_options) {
                        Ok(()) => Json(json!({"results": value})).into_response(),
                        Err(message) => (StatusCode::BAD_REQUEST, message).into_response(),
                    }
                }
                Ok(Err(read::ReadError::Fault(message))) => Json(json!({
                    "exception": true, "error_code": 104, "message": message
                }))
                .into_response(),
                Ok(Err(read::ReadError::Internal(error))) => {
                    eprintln!("Shotgun query_display_name_cache internal error: {error}");
                    StatusCode::INTERNAL_SERVER_ERROR.into_response()
                }
                Err(error) => {
                    eprintln!("Shotgun query_display_name_cache task failed: {error}");
                    StatusCode::INTERNAL_SERVER_ERROR.into_response()
                }
            }
        }
        Some(RpcMethod::Follow) => {
            let params = read_params(&payload).cloned();
            let result = tokio::task::spawn_blocking(move || {
                let schema = schema.read().unwrap_or_else(|e| e.into_inner());
                follow::follow(&schema, &database, params.as_ref())
            })
            .await;
            match result {
                Ok(Ok(value)) => Json(value).into_response(),
                Ok(Err(read::ReadError::Fault(message))) => Json(json!({
                    "exception": true, "error_code": 103, "message": message
                }))
                .into_response(),
                Ok(Err(read::ReadError::Internal(error))) => {
                    eprintln!("Shotgun follow internal error: {error}");
                    StatusCode::INTERNAL_SERVER_ERROR.into_response()
                }
                Err(error) => {
                    eprintln!("Shotgun follow task failed: {error}");
                    StatusCode::INTERNAL_SERVER_ERROR.into_response()
                }
            }
        }
        Some(RpcMethod::Unfollow) => {
            let params = read_params(&payload).cloned();
            let result = tokio::task::spawn_blocking(move || {
                let schema = schema.read().unwrap_or_else(|e| e.into_inner());
                follow::unfollow(&schema, &database, params.as_ref())
            })
            .await;
            match result {
                Ok(Ok(value)) => Json(value).into_response(),
                Ok(Err(read::ReadError::Fault(message))) => Json(json!({
                    "exception": true, "error_code": 103, "message": message
                }))
                .into_response(),
                Ok(Err(read::ReadError::Internal(error))) => {
                    eprintln!("Shotgun unfollow internal error: {error}");
                    StatusCode::INTERNAL_SERVER_ERROR.into_response()
                }
                Err(error) => {
                    eprintln!("Shotgun unfollow task failed: {error}");
                    StatusCode::INTERNAL_SERVER_ERROR.into_response()
                }
            }
        }
        Some(RpcMethod::Followers) => {
            let params = read_params(&payload).cloned();
            let result = tokio::task::spawn_blocking(move || {
                let schema = schema.read().unwrap_or_else(|e| e.into_inner());
                follow::followers(&schema, &database, params.as_ref())
            })
            .await;
            match result {
                Ok(Ok(value)) => Json(json!({"results": value})).into_response(),
                Ok(Err(read::ReadError::Fault(message))) => Json(json!({
                    "exception": true, "error_code": 103, "message": message
                }))
                .into_response(),
                Ok(Err(read::ReadError::Internal(error))) => {
                    eprintln!("Shotgun followers internal error: {error}");
                    StatusCode::INTERNAL_SERVER_ERROR.into_response()
                }
                Err(error) => {
                    eprintln!("Shotgun followers task failed: {error}");
                    StatusCode::INTERNAL_SERVER_ERROR.into_response()
                }
            }
        }
        Some(RpcMethod::Following) => {
            let params = read_params(&payload).cloned();
            let result = tokio::task::spawn_blocking(move || {
                let schema = schema.read().unwrap_or_else(|e| e.into_inner());
                follow::following(&schema, &database, params.as_ref())
            })
            .await;
            match result {
                Ok(Ok(value)) => Json(json!({"results": value})).into_response(),
                Ok(Err(read::ReadError::Fault(message))) => Json(json!({
                    "exception": true, "error_code": 103, "message": message
                }))
                .into_response(),
                Ok(Err(read::ReadError::Internal(error))) => {
                    eprintln!("Shotgun following internal error: {error}");
                    StatusCode::INTERNAL_SERVER_ERROR.into_response()
                }
                Err(error) => {
                    eprintln!("Shotgun following task failed: {error}");
                    StatusCode::INTERNAL_SERVER_ERROR.into_response()
                }
            }
        }
        Some(RpcMethod::UserSubscriptionsRead) => {
            let result = tokio::task::spawn_blocking(move || {
                subscriptions::user_subscriptions_read(&database)
            })
            .await;
            match result {
                Ok(Ok(value)) => Json(json!({"results": value})).into_response(),
                Ok(Err(read::ReadError::Fault(message))) => Json(json!({
                    "exception": true, "error_code": 103, "message": message
                }))
                .into_response(),
                Ok(Err(read::ReadError::Internal(error))) => {
                    eprintln!("Shotgun user_subscriptions_read internal error: {error}");
                    StatusCode::INTERNAL_SERVER_ERROR.into_response()
                }
                Err(error) => {
                    eprintln!("Shotgun user_subscriptions_read task failed: {error}");
                    StatusCode::INTERNAL_SERVER_ERROR.into_response()
                }
            }
        }
        Some(RpcMethod::UserSubscriptionsCreate) => {
            let params = read_params(&payload).cloned();
            let result = tokio::task::spawn_blocking(move || {
                subscriptions::user_subscriptions_create(&database, params.as_ref())
            })
            .await;
            match result {
                Ok(Ok(value)) => Json(value).into_response(),
                Ok(Err(read::ReadError::Fault(message))) => Json(json!({
                    "exception": true, "error_code": 103, "message": message
                }))
                .into_response(),
                Ok(Err(read::ReadError::Internal(error))) => {
                    eprintln!("Shotgun user_subscriptions_create internal error: {error}");
                    StatusCode::INTERNAL_SERVER_ERROR.into_response()
                }
                Err(error) => {
                    eprintln!("Shotgun user_subscriptions_create task failed: {error}");
                    StatusCode::INTERNAL_SERVER_ERROR.into_response()
                }
            }
        }
        Some(
            RpcMethod::NoteThreadContents
            | RpcMethod::ActivityStream
            | RpcMethod::NavExpand
            | RpcMethod::NavSearch
            | RpcMethod::ExportPage
            | RpcMethod::UpdateProjectLastAccessed,
        ) => {
            let params = read_params(&payload).cloned();
            let result = tokio::task::spawn_blocking(move || {
                let schema = schema.read().unwrap_or_else(|e| e.into_inner());
                let params = params.as_ref();
                let claim = claim.as_ref();
                let body = match rpc_method {
                    RpcMethod::NoteThreadContents => {
                        note_thread::note_thread_contents(&schema, &database, params, claim)
                    }
                    RpcMethod::ActivityStream => {
                        activity::activity_stream(&schema, &database, params, claim)
                    }
                    RpcMethod::NavExpand => nav::nav_expand(&schema, &database, params, claim),
                    RpcMethod::NavSearch => nav::nav_search(&schema, &database, params, claim),
                    RpcMethod::ExportPage => {
                        export_page::export_page(&schema, &database, params, claim)
                    }
                    _ => {
                        user_state::update_project_last_accessed(&schema, &database, params, claim)
                    }
                }?;
                let url_options = upload::UrlOptions::load(&database)?;
                Ok::<_, read::ReadError>((body, url_options))
            })
            .await;
            match result {
                Ok(Ok((mut body, url_options))) => {
                    if body.get("exception") != Some(&Value::Bool(true))
                        && let Err(message) =
                            upload::expand_urls(&mut body, origin.as_deref(), url_options)
                    {
                        return (StatusCode::BAD_REQUEST, message).into_response();
                    }
                    Json(body).into_response()
                }
                Ok(Err(read::ReadError::Fault(message))) => Json(json!({
                    "exception": true, "message": message, "error_code": 104
                }))
                .into_response(),
                Ok(Err(read::ReadError::Internal(error))) => {
                    eprintln!("Shotgun {rpc_method:?} internal error: {error}");
                    StatusCode::INTERNAL_SERVER_ERROR.into_response()
                }
                Err(error) => {
                    eprintln!("Shotgun {rpc_method:?} task failed: {error}");
                    StatusCode::INTERNAL_SERVER_ERROR.into_response()
                }
            }
        }
        // These were answered before authentication, so this arm is never reached.
        Some(RpcMethod::Info | RpcMethod::GetSessionToken) | None => {
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

/// Support a site base URL with a path, such as `http://host/site`.
///
/// `Config.set_server_params` appends `api3/json` to a base URL ending in a
/// path, and the cloner joins web page paths to it the same way. This strips
/// everything before the first known route prefix and serves the request
/// through the normal routes, keeping ordinary 404s for other paths.
async fn prefixed_route(mut request: axum::extract::Request) -> Response {
    use tower::ServiceExt;

    let uri = request.uri().clone();
    let path = uri.path();
    let start = ["/api3/json", "/page/", "/permissions/", "/preferences/"]
        .iter()
        .filter_map(|prefix| path.find(prefix).filter(|index| *index > 0))
        .min();
    let Some(start) = start else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let stripped = match uri.query() {
        Some(query) => format!("{}?{query}", &path[start..]),
        None => path[start..].to_owned(),
    };
    let Ok(stripped) = stripped.parse::<Uri>() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    *request.uri_mut() = stripped;
    let router = Router::new()
        .route("/api3/json", post(json_rpc))
        .merge(web::routes());
    match router.oneshot(request).await {
        Ok(response) => response,
        Err(never) => match never {},
    }
}

/// Link a completed cloud upload to an Attachment and its target entity.
///
/// Used by `Shotgun._upload_to_storage`, reached through `upload`,
/// `upload_thumbnail`, `upload_filmstrip_thumbnail`, `share_thumbnail`, and
/// thumbnail uploads triggered by `create` or `update`.
async fn link_file() -> (StatusCode, &'static str) {
    // TODO: Create and link the Attachment for the uploaded storage object.
    not_implemented()
}

/// Request cloud-storage upload information for a file or thumbnail.
///
/// Used by `Shotgun._get_attachment_upload_info` via `_upload_to_storage` and
/// `upload`; `upload_thumbnail`, `upload_filmstrip_thumbnail`,
/// `share_thumbnail`, `create`, and `update` can reach it for thumbnails.
async fn upload_link_info() -> (StatusCode, &'static str) {
    // TODO: Provide upload information for single-part and multipart uploads.
    not_implemented()
}

/// Request the storage URL for one part of a multipart upload.
///
/// Used by `Shotgun._get_upload_part_link` via `_multipart_upload_file_to_storage`,
/// `_upload_to_storage`, and `upload`; thumbnail uploads via `upload_thumbnail`,
/// `upload_filmstrip_thumbnail`, `share_thumbnail`, `create`, and `update` can
/// also reach it when their files require multipart upload.
async fn upload_part_link() -> (StatusCode, &'static str) {
    // TODO: Provide an upload URL for the requested multipart part.
    not_implemented()
}

/// Complete a multipart cloud-storage upload.
///
/// Used by `Shotgun._complete_multipart_upload` via
/// `_multipart_upload_file_to_storage`, `_upload_to_storage`, and `upload`;
/// `upload_thumbnail`, `upload_filmstrip_thumbnail`, `share_thumbnail`,
/// `create`, and `update` can also reach it for thumbnail uploads.
async fn complete_multipart_upload() -> (StatusCode, &'static str) {
    // TODO: Finalize the uploaded parts using the supplied part identifiers.
    not_implemented()
}

#[cfg(test)]
mod tests {
    //! Verify JSON-RPC envelope parsing and parameter validation.

    use super::*;

    /// Let only parameter faults win over a rejected credential, as on the source.
    #[test]
    fn argument_faults_exclude_crud_and_batch_failures() {
        assert!(is_argument_fault(
            "read",
            "API read() invalid/missing hash 'paging':\n{}"
        ));
        assert!(!is_argument_fault(
            "update",
            "API update() CRUD ERROR #3: Entity HumanUser 1 not found."
        ));
        assert!(!is_argument_fault(
            "batch",
            "API batch() request with index 0 failed.  All requests rolled back."
        ));
        assert!(!is_argument_fault(
            "create",
            "API read() invalid/missing hash 'paging':\n{}"
        ));
    }

    /// Reject a read RPC call that omits the second read-parameters element.
    #[test]
    fn extract_read_params_rejects_auth_only_array() {
        let payload = json!({
            "method_name": "read",
            "params": [{"script_name": "s", "script_key": "k"}]
        });
        assert!(read_params(&payload).is_none());
    }

    /// Return HTTP 500 for internal database failures instead of a Shotgun API client fault.
    #[tokio::test]
    async fn json_rpc_returns_500_for_internal_database_errors() {
        use crate::schema::{Entity, Field, FieldStorage, FieldType, Metadata, Schema};
        use std::{
            collections::BTreeMap,
            sync::{Arc, RwLock},
        };

        let mut schema = Schema::default();
        schema.entities.insert(
            "Asset".into(),
            Entity {
                official_schema: Some(json!({})),
                fields: BTreeMap::from([(
                    "id".into(),
                    Field {
                        display_column_id: None,
                        data_type: FieldType::new(
                            "number",
                            Metadata::new(Some(json!({})), None, None),
                        )
                        .unwrap(),
                        display_name: None,
                        description: None,
                        storage: FieldStorage::Scalar("id".into()),
                    },
                )]),
                ..Entity::default()
            },
        );
        let dir = tempfile::tempdir().unwrap();
        let missing_db = dir.path().join("does-not-exist.sqlite");
        let body = serde_json::to_vec(&json!({
            "method_name": "read",
            "params": [
                {"script_name": "s", "script_key": "k"},
                {
                    "type": "Asset",
                    "return_fields": ["id"],
                    "filters": {"logical_operator": "and", "conditions": []},
                    "return_only": "active",
                    "paging": {"entities_per_page": 10, "current_page": 1}
                }
            ]
        }))
        .unwrap();
        let response = json_rpc(
            Extension(Arc::new(RwLock::new(schema))),
            Extension(missing_db),
            Extension(ServerOptions::default()),
            HeaderMap::new(),
            Bytes::from(body),
        )
        .await;
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    }
}
