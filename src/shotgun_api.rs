//! HTTP entry points used by the Python `shotgun_api3` client.
//!
//! Most routes report that their behavior is not implemented. Direct
//! cloud uploads and arbitrary attachment URLs are supplied at runtime by the
//! server or caller, so they do not have a fixed Shotgun route to register.
//! The Python client sends all fixed `/upload` POST requests through
//! `Shotgun._send_form`.

use std::{path::PathBuf, sync::Arc};

use axum::{
    Extension, Json, Router,
    body::Bytes,
    extract::{DefaultBodyLimit, Path},
    http::{HeaderMap, Method, StatusCode, Uri, header},
    response::{Html, IntoResponse, Response},
    routing::{get, post},
};
use rusqlite::{Connection, OpenFlags};
use serde_json::{Value, json};

use crate::{SharedSchema, permissions as permission_store, preferences::SitePreferences};

mod computed;
mod decimal;
mod dependency;
mod follow;
pub(crate) mod footage;
mod identity;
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
mod write;

/// Register the client's fixed server routes so both server entry points share them.
pub fn routes() -> Router {
    Router::new()
        .route("/api3/json", post(json_rpc))
        .route("/upload/share_thumbnail", post(upload::share_thumbnail))
        .route("/upload/api_link_file", post(link_file))
        .route(
            "/upload/publish_thumbnail",
            post(upload::publish_thumbnail).layer(DefaultBodyLimit::max(64 * 1024 * 1024)),
        )
        .route(
            "/upload/upload_file",
            post(upload::upload_file).layer(DefaultBodyLimit::max(64 * 1024 * 1024)),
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
        .route("/upload/get_thumbnail_url", get(thumbnail_url))
        .route(
            "/file_serve/attachment/{id}",
            get(upload::download_attachment),
        )
        .route("/thumbnail/api_image/{id}", get(upload::thumbnail_image))
        .route(
            "/thumbnail/filmstrip/{entity_type}/{id}",
            get(upload::thumbnail_filmstrip),
        )
        .route("/preferences/get_prefs", get(get_prefs).post(get_prefs))
        .route("/preferences/update_prefs", post(update_prefs))
        .route("/page/reload_schema", get(reload_schema))
        .route(
            "/page/simple_global_permissions",
            get(simple_global_permissions).post(simple_global_permissions),
        )
        .route("/page/get_permissions", post(get_permissions))
        .route("/page/set_permissions", post(set_permissions))
        .route(
            "/page/permissions_for_entity_type",
            post(permissions_for_entity_type),
        )
        .route("/permissions/data/{entity_type}", get(permission_data))
        .route(
            "/permissions/fields_data/{entity_type}",
            get(permission_fields_data),
        )
        .fallback(prefixed_json_rpc)
        .layer(Extension(Arc::new(identity::Sessions::default())))
}

/// Return an explicit HTTP error until a Shotgun endpoint is implemented.
fn not_implemented() -> (StatusCode, &'static str) {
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
}

impl RpcMethod {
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

/// Extract the unverified caller identity from the JSON-RPC authentication object.
fn request_claim(
    sessions: &identity::Sessions,
    payload: &Value,
) -> Result<Option<identity::Claim>, &'static str> {
    let auth = payload
        .get("params")
        .and_then(Value::as_array)
        .and_then(|params| params.first());
    let value = |name| auth.and_then(|auth| auth.get(name)).and_then(Value::as_str);
    if value("sudo_as_login").is_some_and(|value| !value.is_empty()) {
        return Err("sudo_as_login is not implemented");
    }
    sessions.resolve(
        value("user_login"),
        value("script_name"),
        value("session_token"),
    )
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
    Extension(sessions): Extension<Arc<identity::Sessions>>,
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
    match method {
        Some(RpcMethod::Info) => Json(json!({"results": {"version": [7, 10, 0]}})).into_response(),
        Some(RpcMethod::GetSessionToken) => {
            match request_claim(&sessions, &payload).and_then(|claim| sessions.issue(claim)) {
                Ok(token) => Json(json!({"results": {"session_id": token}})).into_response(),
                Err(message) => (StatusCode::INTERNAL_SERVER_ERROR, message).into_response(),
            }
        }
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
                let prefs = SitePreferences::load(&conn);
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
            let claim = match request_claim(&sessions, &payload) {
                Ok(claim) => claim,
                Err(message) => {
                    return (StatusCode::INTERNAL_SERVER_ERROR, message).into_response();
                }
            };
            let params = read_params(&payload).cloned();
            let result = tokio::task::spawn_blocking(move || {
                let schema = schema.read().unwrap_or_else(|e| e.into_inner());
                read::read(&schema, &database, params.as_ref(), claim.as_ref())
            })
            .await;
            match result {
                Ok(Ok(mut value)) => match upload::expand_urls(&mut value, origin.as_deref()) {
                    Ok(()) => Json(json!({"results": value})).into_response(),
                    Err(message) => (StatusCode::BAD_REQUEST, message).into_response(),
                },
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
            let claim = match request_claim(&sessions, &payload) {
                Ok(claim) => claim,
                Err(message) => {
                    return (StatusCode::INTERNAL_SERVER_ERROR, message).into_response();
                }
            };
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
                write::write(
                    &schema,
                    &database,
                    method,
                    params.as_ref(),
                    write_origin.as_deref(),
                    claim.as_ref(),
                )
            })
            .await;
            match result {
                Ok(Ok(mut value)) => match upload::expand_urls(&mut value, origin.as_deref()) {
                    Ok(()) => Json(json!({"results": value})).into_response(),
                    Err(message) => (StatusCode::BAD_REQUEST, message).into_response(),
                },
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
            let claim = match request_claim(&sessions, &payload) {
                Ok(claim) => claim,
                Err(message) => {
                    return (StatusCode::INTERNAL_SERVER_ERROR, message).into_response();
                }
            };
            let params = read_params(&payload).cloned();
            let result = tokio::task::spawn_blocking(move || {
                let schema = schema.read().unwrap_or_else(|e| e.into_inner());
                write::work_schedule_update(&schema, &database, params.as_ref(), claim.as_ref())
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
            let method_kind = method.expect("matched schema read method");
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
            let params = read_params(&payload).cloned();
            let method_kind = method.expect("matched schema change method");
            let method_name = match method_kind {
                RpcMethod::SchemaFieldCreate => "schema_field_create",
                RpcMethod::SchemaFieldUpdate => "schema_field_update",
                _ => "schema_field_delete",
            };
            let result = tokio::task::spawn_blocking(move || {
                let mut schema = schema.write().unwrap_or_else(|e| e.into_inner());
                match method_kind {
                    RpcMethod::SchemaFieldCreate => {
                        schema_ops::schema_field_create(&mut schema, &database, params.as_ref())
                    }
                    RpcMethod::SchemaFieldUpdate => {
                        schema_ops::schema_field_update(&mut schema, &database, params.as_ref())
                    }
                    _ => schema_ops::schema_field_delete(&mut schema, &database, params.as_ref()),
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
            let claim = match request_claim(&sessions, &payload) {
                Ok(claim) => claim,
                Err(message) => {
                    return (StatusCode::INTERNAL_SERVER_ERROR, message).into_response();
                }
            };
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
            let claim = match request_claim(&sessions, &payload) {
                Ok(claim) => claim,
                Err(message) => {
                    return (StatusCode::INTERNAL_SERVER_ERROR, message).into_response();
                }
            };
            let params = read_params(&payload).cloned();
            let result = tokio::task::spawn_blocking(move || {
                let schema = schema.read().unwrap_or_else(|e| e.into_inner());
                text_search::text_search(&schema, &database, params.as_ref(), claim.as_ref())
            })
            .await;
            match result {
                Ok(Ok(mut value)) => match upload::expand_urls(&mut value, origin.as_deref()) {
                    Ok(()) => Json(json!({"results": value})).into_response(),
                    Err(message) => (StatusCode::BAD_REQUEST, message).into_response(),
                },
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
        None => not_implemented().into_response(),
    }
}

/// Return the original JavaScript schema metadata needed when cloning this server.
async fn reload_schema(Extension(schema): Extension<SharedSchema>) -> Response {
    let schema = schema.read().unwrap_or_else(|e| e.into_inner());
    let entities: serde_json::Map<String, Value> = schema
        .entities
        .iter()
        .filter_map(|(name, entity)| {
            entity
                .javascript_schema
                .as_ref()
                .map(|metadata| (name.clone(), metadata.clone()))
        })
        .collect();
    let fields: serde_json::Map<String, Value> = schema
        .entities
        .iter()
        .filter_map(|(name, entity)| {
            let fields: serde_json::Map<String, Value> = entity
                .fields
                .iter()
                .filter_map(|(name, field)| {
                    field
                        .javascript_schema()
                        .map(|metadata| (name.clone(), metadata.clone()))
                })
                .collect();
            (!fields.is_empty()).then_some((name.clone(), Value::Object(fields)))
        })
        .collect();
    Json(json!({"schema": {"entity_types": entities, "entity_fields": fields}})).into_response()
}

/// Serve the preserved role data used by the permissions page and the cloner.
async fn permission_data(
    Extension(database): Extension<PathBuf>,
    Path(entity_type): Path<String>,
) -> Response {
    if !matches!(entity_type.as_str(), "HumanUser" | "ApiUser") {
        return Json(json!({})).into_response();
    }
    let result = tokio::task::spawn_blocking(move || {
        let connection = Connection::open_with_flags(database, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        permission_store::load(&connection, &entity_type)
    })
    .await;
    match result {
        Ok(Ok(Some(data))) => Json(data).into_response(),
        Ok(Ok(None)) => not_implemented().into_response(),
        Ok(Err(error)) => {
            eprintln!("Shotgun permission data internal error: {error}");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
        Err(error) => {
            eprintln!("Shotgun permission data task failed: {error}");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

/// Return cloned field-permission summaries for the requested role IDs.
async fn permission_fields_data(
    Extension(database): Extension<PathBuf>,
    Path(entity_type): Path<String>,
    uri: Uri,
) -> Response {
    let query = uri.query().unwrap_or("");
    let Ok(url) = reqwest::Url::parse(&format!("http://localhost/?{query}")) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let values: Vec<String> = url
        .query_pairs()
        .filter(|(key, _)| key == "rs_ids[]")
        .map(|(_, value)| value.into_owned())
        .collect();
    if values.is_empty() {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }
    if !matches!(entity_type.as_str(), "HumanUser" | "ApiUser") {
        return Json(json!({})).into_response();
    }
    let ids: Vec<i64> = values
        .iter()
        .filter_map(|value| value.parse().ok())
        .collect();
    let result = tokio::task::spawn_blocking(move || -> crate::schema::Result<Option<Value>> {
        let connection = Connection::open_with_flags(database, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        let catalog = permission_store::load(&connection, &entity_type)?;
        let fields = permission_store::load_fields(&connection, &entity_type)?;
        let (Some(catalog), Some(fields)) = (catalog, fields) else {
            return Ok(None);
        };
        let roles = catalog
            .get("permission_rule_sets")
            .and_then(Value::as_object)
            .ok_or_else(|| std::io::Error::other("invalid permission roles"))?;
        let defaults = catalog
            .get("reset_to_default")
            .and_then(Value::as_array)
            .ok_or_else(|| std::io::Error::other("invalid default permission roles"))?;
        let mut selected = serde_json::Map::new();
        for role in roles.values().chain(defaults.iter()) {
            let id = role
                .get("set_id")
                .and_then(Value::as_i64)
                .ok_or_else(|| std::io::Error::other("permission role ID is missing"))?;
            if !ids.contains(&id) {
                continue;
            }
            let code = role
                .get("code")
                .and_then(Value::as_str)
                .ok_or_else(|| std::io::Error::other("permission role code is missing"))?;
            let summary = fields
                .get(code)
                .ok_or_else(|| std::io::Error::other("field permissions for role are missing"))?;
            selected.insert(code.to_owned(), summary.clone());
        }
        Ok(Some(Value::Object(selected)))
    })
    .await;
    match result {
        Ok(Ok(Some(data))) => Json(data).into_response(),
        Ok(Ok(None)) => not_implemented().into_response(),
        Ok(Err(error)) => {
            eprintln!("Shotgun field permissions internal error: {error}");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
        Err(error) => {
            eprintln!("Shotgun field permissions task failed: {error}");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

/// Return cloned advanced and app permissions for human or script roles.
async fn simple_global_permissions(
    Extension(database): Extension<PathBuf>,
    uri: Uri,
    body: Bytes,
) -> Response {
    let Ok(body) = std::str::from_utf8(&body) else {
        return (StatusCode::BAD_REQUEST, "Invalid form body").into_response();
    };
    let params = format!("{}&{body}", uri.query().unwrap_or(""));
    let Ok(url) = reqwest::Url::parse(&format!("http://localhost/?{params}")) else {
        return (StatusCode::BAD_REQUEST, "Invalid form body").into_response();
    };
    let entity_type = url
        .query_pairs()
        .find(|(key, _)| key == "permission_rule_set_entity_type")
        .map_or_else(|| "HumanUser".to_owned(), |(_, value)| value.into_owned());
    if !matches!(entity_type.as_str(), "HumanUser" | "ApiUser") {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let result = tokio::task::spawn_blocking(move || -> crate::schema::Result<Option<Value>> {
        let connection = Connection::open_with_flags(database, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        permission_store::load(&connection, &entity_type)?
            .map(|data| permission_store::simple_global(&data))
            .transpose()
    })
    .await;
    match result {
        Ok(Ok(Some(data))) => Json(data).into_response(),
        Ok(Ok(None)) => not_implemented().into_response(),
        Ok(Err(error)) => {
            eprintln!("Shotgun global permissions internal error: {error}");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
        Err(error) => {
            eprintln!("Shotgun global permissions task failed: {error}");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

/// Return raw cloned permission rules selected by ID, preserving the requested order.
async fn get_permissions(Extension(database): Extension<PathBuf>, body: Bytes) -> Response {
    let Ok(body) = std::str::from_utf8(&body) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"status": "error", "error": "invalid ids"})),
        )
            .into_response();
    };
    let Ok(url) = reqwest::Url::parse(&format!("http://localhost/?{body}")) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"status": "error", "error": "invalid ids"})),
        )
            .into_response();
    };
    let ids = url
        .query_pairs()
        .find(|(key, _)| key == "ids")
        .map(|(_, value)| value.into_owned());
    let parsed = ids
        .as_deref()
        .and_then(|value| serde_json::from_str::<Value>(value).ok());
    let Some(parsed) = parsed else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"status": "error", "error": "invalid ids"})),
        )
            .into_response();
    };
    let Some(ids) = parsed.as_array() else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    let Some(ids) = ids.iter().map(Value::as_i64).collect::<Option<Vec<_>>>() else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"status": "error", "error": "invalid ids"})),
        )
            .into_response();
    };
    let result = tokio::task::spawn_blocking(move || -> crate::schema::Result<Option<Value>> {
        let connection = Connection::open_with_flags(database, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        let human = permission_store::load(&connection, "HumanUser")?;
        let script = permission_store::load(&connection, "ApiUser")?;
        match (human, script) {
            (Some(human), Some(script)) => Ok(Some(permission_store::requested_rules(
                &[human, script],
                &ids,
            )?)),
            _ => Ok(None),
        }
    })
    .await;
    match result {
        Ok(Ok(Some(data))) => Json(data).into_response(),
        Ok(Ok(None)) => not_implemented().into_response(),
        Ok(Err(error)) => {
            eprintln!("Shotgun get_permissions internal error: {error}");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
        Err(error) => {
            eprintln!("Shotgun get_permissions task failed: {error}");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

/// Apply entity-level permission checkbox edits to the cloned role catalogs.
async fn set_permissions(Extension(database): Extension<PathBuf>, body: Bytes) -> Response {
    let invalid = || Json(json!({"error_message": "invalid permission_changes"})).into_response();
    let Ok(body) = std::str::from_utf8(&body) else {
        return invalid();
    };
    let Ok(url) = reqwest::Url::parse(&format!("http://localhost/?{body}")) else {
        return invalid();
    };
    let changes = url
        .query_pairs()
        .find(|(key, _)| key == "permission_changes")
        .and_then(|(_, value)| serde_json::from_str::<Value>(&value).ok());
    let Some(changes) = changes.filter(Value::is_array) else {
        return invalid();
    };
    let result = tokio::task::spawn_blocking(
        move || -> crate::schema::Result<Result<Option<Value>, String>> {
            let mut connection = Connection::open(&database)?;
            let transaction = connection.transaction()?;
            let Some(human) = permission_store::load(&transaction, "HumanUser")? else {
                return Ok(Ok(None));
            };
            let Some(script) = permission_store::load(&transaction, "ApiUser")? else {
                return Ok(Ok(None));
            };
            let mut catalogs = vec![human, script];
            let response = match permission_store::set_entity_permissions(&mut catalogs, &changes) {
                Ok(response) => response,
                Err(error) => return Ok(Err(error)),
            };
            for (entity_type, catalog) in ["HumanUser", "ApiUser"].into_iter().zip(&catalogs) {
                transaction.execute(
                    "UPDATE _fake_sg_permission_data SET payload = ?1 WHERE entity_type = ?2",
                    (serde_json::to_string(catalog)?, entity_type),
                )?;
            }
            transaction.commit()?;
            Ok(Ok(Some(response)))
        },
    )
    .await;
    match result {
        Ok(Ok(Ok(Some(data)))) => Json(data).into_response(),
        Ok(Ok(Ok(None))) => not_implemented().into_response(),
        Ok(Ok(Err(error))) => Json(json!({"error_message": error})).into_response(),
        Ok(Err(error)) => {
            eprintln!("Shotgun set_permissions internal error: {error}");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
        Err(error) => {
            eprintln!("Shotgun set_permissions task failed: {error}");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

/// Return human-role permission summaries for one enabled entity type.
async fn permissions_for_entity_type(
    Extension(schema): Extension<SharedSchema>,
    Extension(database): Extension<PathBuf>,
    body: Bytes,
) -> Response {
    let Ok(body) = std::str::from_utf8(&body) else {
        return (StatusCode::BAD_REQUEST, "Invalid form body").into_response();
    };
    let Ok(url) = reqwest::Url::parse(&format!("http://localhost/?{body}")) else {
        return (StatusCode::BAD_REQUEST, "Invalid form body").into_response();
    };
    let entity = url
        .query_pairs()
        .find(|(key, _)| key == "entity_type")
        .map_or_else(String::new, |(_, value)| value.into_owned());
    let result =
        tokio::task::spawn_blocking(move || -> crate::schema::Result<Option<(bool, Value)>> {
            let connection =
                Connection::open_with_flags(database, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
            let prefs = SitePreferences::load(&connection);
            let schema = schema.read().unwrap_or_else(|error| error.into_inner());
            let valid = prefs.is_entity_enabled(&entity)
                && schema
                    .entities
                    .get(&entity)
                    .is_some_and(|item| item.official_schema.is_some());
            if !valid {
                return Ok(Some((
                    false,
                    json!({"status":"error","error":format!(
                        "Invalid entity type or user doesn't have permission. {entity}"
                    )}),
                )));
            }
            permission_store::load(&connection, "HumanUser")?
                .map(|data| {
                    permission_store::for_entity_type(&data, &entity).map(|result| (true, result))
                })
                .transpose()
        })
        .await;
    match result {
        Ok(Ok(Some((true, data)))) => Json(data).into_response(),
        Ok(Ok(Some((false, data)))) => (StatusCode::BAD_REQUEST, Json(data)).into_response(),
        Ok(Ok(None)) => not_implemented().into_response(),
        Ok(Err(error)) => {
            eprintln!("Shotgun entity permissions internal error: {error}");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
        Err(error) => {
            eprintln!("Shotgun entity permissions task failed: {error}");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

/// Return all stored site preferences in Shotgun's `/preferences/get_prefs` format.
async fn get_prefs(Extension(database): Extension<PathBuf>) -> Response {
    let result = tokio::task::spawn_blocking(move || -> Result<Value, rusqlite::Error> {
        let conn = Connection::open_with_flags(&database, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        Ok(SitePreferences::load(&conn).to_get_prefs_json())
    })
    .await;
    match result {
        Ok(Ok(value)) => Json(value).into_response(),
        Ok(Err(error)) => {
            eprintln!("Shotgun get_prefs internal error: {error}");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
        Err(error) => {
            eprintln!("Shotgun get_prefs task failed: {error}");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

/// Apply form-encoded site preference updates matching Shotgun's `POST /preferences/update_prefs`.
///
/// Requires `pref_type=site` in the form body (returning HTTP 500 when absent, matching
/// the real server). Ignores unknown keys and returns HTTP 200 `text/html` `" "` on success.
async fn update_prefs(Extension(database): Extension<PathBuf>, body: Bytes) -> Response {
    let Ok(body_str) = std::str::from_utf8(&body) else {
        return (StatusCode::BAD_REQUEST, "Invalid form body").into_response();
    };
    let Ok(parsed_url) = reqwest::Url::parse(&format!("http://localhost/?{body_str}")) else {
        return (StatusCode::BAD_REQUEST, "Invalid form body").into_response();
    };
    let pairs: Vec<(String, String)> = parsed_url.query_pairs().into_owned().collect();
    let has_pref_type = pairs
        .iter()
        .any(|(key, value)| key == "pref_type" && !value.is_empty());
    if !has_pref_type {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }
    let updates: Vec<(String, String)> = pairs
        .into_iter()
        .filter(|(key, _)| !matches!(key.as_str(), "pref_type" | "csrf_token" | "permissions"))
        .collect();
    let result = tokio::task::spawn_blocking(move || {
        let mut conn = Connection::open(&database)?;
        SitePreferences::apply_updates(&mut conn, &updates)
    })
    .await;
    match result {
        Ok(Ok(())) => Html(" ").into_response(),
        Ok(Err(error)) => {
            eprintln!("Shotgun update_prefs internal error: {error}");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
        Err(error) => {
            eprintln!("Shotgun update_prefs task failed: {error}");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

/// Support the client's optional base URL path while preserving ordinary 404s.
///
/// `Config.set_server_params` appends `api3/json` to a base URL ending in a
/// path. All JSON-RPC callers documented on `json_rpc` can use that path.
async fn prefixed_json_rpc(
    method: Method,
    uri: Uri,
    schema: Extension<SharedSchema>,
    database: Extension<PathBuf>,
    sessions: Extension<Arc<identity::Sessions>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if uri.path().ends_with("/api3/json") {
        if method == Method::POST {
            json_rpc(schema, database, sessions, headers, body).await
        } else {
            (StatusCode::METHOD_NOT_ALLOWED, [(header::ALLOW, "POST")]).into_response()
        }
    } else if uri.path().ends_with("/page/permissions_for_entity_type") {
        if method == Method::POST {
            permissions_for_entity_type(schema, database, body).await
        } else {
            (StatusCode::METHOD_NOT_ALLOWED, [(header::ALLOW, "POST")]).into_response()
        }
    } else if uri.path().ends_with("/page/get_permissions") {
        if method == Method::POST {
            get_permissions(database, body).await
        } else {
            (StatusCode::METHOD_NOT_ALLOWED, [(header::ALLOW, "POST")]).into_response()
        }
    } else if uri.path().ends_with("/page/set_permissions") {
        if method == Method::POST {
            set_permissions(database, body).await
        } else {
            (StatusCode::METHOD_NOT_ALLOWED, [(header::ALLOW, "POST")]).into_response()
        }
    } else if uri.path().ends_with("/page/simple_global_permissions") {
        if method == Method::GET || method == Method::POST {
            simple_global_permissions(database, uri, body).await
        } else {
            (
                StatusCode::METHOD_NOT_ALLOWED,
                [(header::ALLOW, "GET, POST")],
            )
                .into_response()
        }
    } else if let Some((_, entity_type)) = uri.path().rsplit_once("/permissions/fields_data/") {
        if method == Method::GET {
            permission_fields_data(database, Path(entity_type.to_owned()), uri).await
        } else {
            StatusCode::NOT_FOUND.into_response()
        }
    } else if let Some((_, entity_type)) = uri.path().rsplit_once("/permissions/data/") {
        if method == Method::GET {
            permission_data(database, Path(entity_type.to_owned())).await
        } else {
            StatusCode::NOT_FOUND.into_response()
        }
    } else if uri.path().ends_with("/page/reload_schema") {
        if method == Method::GET {
            reload_schema(schema).await
        } else {
            (StatusCode::METHOD_NOT_ALLOWED, [(header::ALLOW, "GET")]).into_response()
        }
    } else if uri.path().ends_with("/preferences/get_prefs") {
        if method == Method::GET || method == Method::POST {
            get_prefs(database).await
        } else {
            (
                StatusCode::METHOD_NOT_ALLOWED,
                [(header::ALLOW, "GET, POST")],
            )
                .into_response()
        }
    } else if uri.path().ends_with("/preferences/update_prefs") {
        if method == Method::POST {
            update_prefs(database, body).await
        } else {
            (StatusCode::METHOD_NOT_ALLOWED, [(header::ALLOW, "POST")]).into_response()
        }
    } else {
        StatusCode::NOT_FOUND.into_response()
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

/// Look up a thumbnail URL for clients talking to older Shotgun servers.
///
/// `Shotgun._build_thumb_url` is called by `_parse_records` from `find` and
/// `find_one`, `create`, `update`, `batch`, `update_project_last_accessed`,
/// `note_thread_read`, `text_search`, and `activity_stream_read`. Other
/// methods such as `authenticate_human_user` can reach it through `find_one`.
async fn thumbnail_url() -> (StatusCode, &'static str) {
    // TODO: Return the legacy thumbnail URL response for the requested entity.
    not_implemented()
}

#[cfg(test)]
mod tests {
    //! Verify JSON-RPC envelope parsing and parameter validation.

    use super::*;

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
        use std::{collections::BTreeMap, sync::RwLock};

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
            Extension(Arc::new(identity::Sessions::default())),
            HeaderMap::new(),
            Bytes::from(body),
        )
        .await;
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    }
}
