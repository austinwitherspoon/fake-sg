//! HTTP entry points used by the Python `shotgun_api3` client.
//!
//! Most routes report that their behavior is not implemented. Direct
//! cloud uploads and arbitrary attachment URLs are supplied at runtime by the
//! server or caller, so they do not have a fixed Shotgun route to register.
//! The Python client sends all fixed `/upload` POST requests through
//! `Shotgun._send_form`.

use axum::{
    Extension, Json, Router,
    body::Bytes,
    extract::DefaultBodyLimit,
    http::{HeaderMap, StatusCode, Uri, header},
    response::{IntoResponse, Response},
    routing::{any, get, post},
};
use serde_json::{Value, json};

use crate::{ServerOptions, SharedSchema, database::Database, preferences::SitePreferences};

mod activity;
mod computed;
mod custom_entities;
mod decimal;
mod dependency;
mod derived;
mod enablement;
mod event_log;
mod export_page;
pub(crate) mod fault;
pub(crate) mod follow;
pub(crate) mod footage;
pub(crate) mod identity;
mod image_source;
pub(crate) mod json_text;
mod nav;
mod note_thread;
mod permission_groups;
mod permissions;
pub(crate) mod read;
pub(crate) mod ruby;
mod schedule;
mod schema_ops;
mod smart_cut;
mod subscriptions;
mod summarize;
mod text_search;
mod time_log;
pub(crate) mod upload;
mod url;
mod url_template;
mod user_state;
mod web;
pub(crate) mod write;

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
            upload::PENDING_THUMBNAIL_PATH,
            get(upload::pending_thumbnail),
        )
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
    CustomEntity(custom_entities::Action),
    SchemaPermissionGroupRead,
    SchemaPermissionEntityRead,
    SchemaPermissionFieldRead,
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
                | Self::CustomEntity(_)
                | Self::SchemaPermissionGroupRead
                | Self::SchemaPermissionEntityRead
                | Self::SchemaPermissionFieldRead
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
            "custom_entity_read" => Some(Self::CustomEntity(custom_entities::Action::Read)),
            "custom_entity_enable" => Some(Self::CustomEntity(custom_entities::Action::Enable)),
            "custom_entity_configure" => {
                Some(Self::CustomEntity(custom_entities::Action::Configure))
            }
            "custom_entity_disable" => Some(Self::CustomEntity(custom_entities::Action::Disable)),
            "schema_permission_group_read" => Some(Self::SchemaPermissionGroupRead),
            "schema_permission_entity_read" => Some(Self::SchemaPermissionEntityRead),
            "schema_permission_field_read" => Some(Self::SchemaPermissionFieldRead),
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

/// Build the `info()` payload without requiring authentication.
///
/// Keys and order follow the source server. Values describe what `fake-sg`
/// supports: no S3 uploads, no browser or app-session-launcher login flows,
/// and only the default (password) authentication method. The page limit
/// comes from the cloned `api_max_entities_per_page` preference.
pub(crate) fn op_info(context: &OpContext) -> Result<Value, fault::OpError> {
    let conn = context.database.open_read_only()?;
    let page_limit = SitePreferences::load(&conn)?.api_max_entities_per_page();
    Ok(json!({
            "version": [8, 91, 0],
            "full_version": [8, 91, 0, 0],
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
}

/// Return the unauthenticated `info()` result as a JSON-RPC response.
async fn server_info(context: OpContext) -> Response {
    let result = tokio::task::spawn_blocking(move || op_info(&context)).await;
    match result {
        Ok(Ok(value)) => Json(value).into_response(),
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

/// Word the source's fault for a missing, misshapen, or unknown `method_name`.
///
/// The source reports it before looking at the credentials, without an error code.
fn unknown_method(name: Option<&Value>) -> String {
    match name {
        Some(Value::String(name)) if !name.is_empty() => format!(
            "Uncaught exception! undefined method '{name}' for an instance of API3Handler"
        ),
        None | Some(Value::Null | Value::String(_)) => "Error: Missing required parameter \"method_name\". Please include a valid method_name in the request payload.".to_owned(),
        Some(name) => format!(
            "Uncaught exception! {} is not a symbol nor a string",
            read::ruby_value(name)
        ),
    }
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
    Extension(database): Extension<Database>,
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
        return Json(json!({
            "exception": true,
            "message": unknown_method(payload.get("method_name")),
        }))
        .into_response();
    };
    if rpc_method == RpcMethod::Info {
        return server_info(OpContext {
            schema,
            database,
            claim: None,
            origin,
            options,
        })
        .await;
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
                rpc_method, schema, database, payload, origin, options, message,
            )
            .await;
        }
        Ok(Err(error)) => return auth_fault(error),
        Err(error) => {
            eprintln!("Shotgun authentication task failed: {error}");
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };
    dispatch(
        rpc_method,
        payload,
        OpContext {
            schema,
            database,
            claim: Some(caller.claim),
            origin,
            options,
        },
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
    database: Database,
    payload: Value,
    origin: Option<String>,
    options: ServerOptions,
    denied: String,
) -> Response {
    let copy = tokio::task::spawn_blocking(move || scratch_copy(&schema, &database)).await;
    let (scratch_schema, scratch_database) = match copy {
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
        payload,
        OpContext {
            schema: scratch_schema,
            database: scratch_database,
            claim: None,
            origin,
            options,
        },
    )
    .await;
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

/// Copy the database and schema into memory so a request can run without lasting effects.
///
/// The copy drops cloned permission data, because the request runs without a
/// caller whose role could be checked.
fn scratch_copy(
    schema: &SharedSchema,
    database: &Database,
) -> Result<(SharedSchema, Database), Box<dyn std::error::Error + Send + Sync>> {
    let copy = database.copy_in_memory()?;
    {
        let scratch = copy.open_read_write()?;
        scratch.execute_batch(
            "DROP TABLE IF EXISTS _fake_sg_permission_data;
             DROP TABLE IF EXISTS _fake_sg_permission_roles;
             DROP TABLE IF EXISTS _fake_sg_permission_rules;
             DROP TABLE IF EXISTS _fake_sg_permission_rule_types;",
        )?;
    }
    let schema = schema.read().unwrap_or_else(|e| e.into_inner()).clone();
    Ok((std::sync::Arc::new(std::sync::RwLock::new(schema)), copy))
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

/// Shared state needed to execute an API operation for one caller.
#[derive(Clone)]
pub(crate) struct OpContext {
    pub(crate) schema: SharedSchema,
    pub(crate) database: Database,
    pub(crate) claim: Option<identity::Claim>,
    pub(crate) origin: Option<String>,
    pub(crate) options: ServerOptions,
}

/// Convert an engine result into a transport-neutral operation result.
fn operation_result(
    result: Result<Value, read::ReadError>,
    code: i64,
) -> Result<Value, fault::OpError> {
    result.map_err(|error| fault::OpError::from_read(error, code))
}

/// Tell whether the caller's role allows a site-wide rule, such as `api_webhooks_access`.
///
/// Callers without permission checks are allowed everything.
pub(crate) fn op_allows(context: &OpContext, rule_type: &str) -> Result<bool, fault::OpError> {
    let schema = context.schema.read().unwrap_or_else(|e| e.into_inner());
    let connection = context.database.open_read_only()?;
    write::initialize_actor(&schema, &connection, context.claim.as_ref())?;
    Ok(
        match permissions::ReadPermissions::load(&schema, &connection)? {
            Some(permissions) => permissions.allows(rule_type)?,
            None => true,
        },
    )
}

/// Read requested site preferences, rejecting a missing or invalid preference list.
pub(crate) fn op_preferences_read(
    context: &OpContext,
    params: Option<&Value>,
) -> Result<Value, fault::OpError> {
    let raw_prefs = params
        .and_then(|p| p.get("prefs"))
        .and_then(Value::as_array)
        .ok_or_else(|| {
            fault::OpError::from_read(
                read::fault("API preferences_read() 'prefs' must be an array."),
                103,
            )
        })?;
    let requested: Vec<String> = raw_prefs
        .iter()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect();
    let conn = context.database.open_read_only()?;
    let prefs = SitePreferences::load(&conn)?;
    Ok(Value::Object(prefs.preferences_read(&requested)))
}

/// Read records through the shared engine for the current caller.
pub(crate) fn op_read(
    context: &OpContext,
    params: Option<&Value>,
) -> Result<Value, fault::OpError> {
    let schema = context.schema.read().unwrap_or_else(|e| e.into_inner());
    operation_result(
        read::read(
            &schema,
            &context.database,
            params,
            context.claim.as_ref(),
            read::ReadStyle::JsonRpc,
        ),
        104,
    )
}

/// Read records for a REST request.
///
/// Unlike [`op_read`], string filter values for number, float, currency,
/// duration, and checkbox fields are converted the way the reference REST
/// API converts them, and the result's `statuses` lists dotted fields that
/// could not follow their links. Stored upload and thumbnail references become
/// absolute URLs for the caller's origin, following the site's
/// `enable_ssl_urls` and `media_expiration` preferences, exactly as JSON-RPC
/// reads return them. A URL that cannot be expanded is an internal error.
pub(crate) fn op_rest_read(
    context: &OpContext,
    params: Option<&Value>,
) -> Result<Value, fault::OpError> {
    let url_options = upload::UrlOptions::load(&context.database)?;
    let mut value = {
        let schema = context.schema.read().unwrap_or_else(|e| e.into_inner());
        operation_result(
            read::read(
                &schema,
                &context.database,
                params,
                context.claim.as_ref(),
                read::ReadStyle::Rest,
            ),
            104,
        )?
    };
    upload::expand_urls(&mut value, context.origin.as_deref(), url_options)
        .map_err(|message| fault::OpError::Internal(message.into()))?;
    Ok(value)
}

/// Find the stored bytes behind an unexpanded file reference that a read returned.
///
/// Used by REST `alt=original`; see `upload::stored_file` for the references
/// it understands. `None` means there are no bytes to serve.
pub(crate) fn op_stored_file(
    context: &OpContext,
    reference: &str,
) -> Result<Option<(String, crate::file_storage::StoredFile)>, fault::OpError> {
    Ok(upload::stored_file(
        &context.database,
        &context.options.file_storage,
        reference,
    )?)
}

/// Answer a REST download of an unexpanded image value whose thumbnail is pending.
///
/// Returns `None` for any other value; see `upload::pending_download`.
pub(crate) fn pending_download(reference: &str, original: bool) -> Option<Response> {
    upload::is_pending(reference).then(|| upload::pending_download(original))
}

/// Serve stored file bytes with their content type, streaming directory-backed files.
pub(crate) async fn stored_file_response(
    content_type: &str,
    file: crate::file_storage::StoredFile,
) -> Response {
    upload::file_response(content_type, file).await
}

/// Run a mutation through the shared engine with caller and session attribution.
///
/// `rules` picks the transport's value rules; see [`write::ValueRules`].
pub(crate) fn op_write(
    context: &OpContext,
    method: &str,
    params: Option<&Value>,
    session_uuid: Option<&str>,
    rules: write::ValueRules,
) -> Result<Value, fault::OpError> {
    let result = {
        let schema = context.schema.read().unwrap_or_else(|e| e.into_inner());
        operation_result(
            write::write(
                &schema,
                &context.database,
                method,
                params,
                context.origin.as_deref(),
                context.claim.as_ref(),
                session_uuid,
                rules,
                context.options.create_with_ids,
            ),
            104,
        )?
    };
    if params.is_some_and(names_step) {
        update_step_columns(context).map_err(fault::OpError::Internal)?;
    }
    Ok(result)
}

/// Tell whether mutation parameters, or any request of a batch, write a pipeline Step.
fn names_step(params: &Value) -> bool {
    match params {
        Value::Array(requests) => requests.iter().any(names_step),
        Value::Object(request) => {
            request.get("type").and_then(Value::as_str) == Some("Step")
                || request.get("requests").is_some_and(names_step)
        }
        _ => false,
    }
}

/// Bring the `step_<id>` columns in line with the site's pipeline Steps.
fn update_step_columns(
    context: &OpContext,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let mut connection = context.database.open_read_write()?;
    let mut schema = context.schema.write().unwrap_or_else(|e| e.into_inner());
    let transaction =
        connection.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let mut changed = schema.clone();
    enablement::sync_step_columns(&mut changed, &transaction)?;
    if changed != *schema {
        changed.save_changes(&schema, &transaction)?;
        transaction.commit()?;
        *schema = changed;
    }
    Ok(())
}

/// Run a JSON-RPC summary against the shared engine for the current caller.
pub(crate) fn op_summarize(
    context: &OpContext,
    params: Option<&Value>,
) -> Result<Value, fault::OpError> {
    summarize_as(context, params, read::ReadStyle::JsonRpc)
}

/// Run a REST summary, whose filters can't use the legacy `tag_list` field.
pub(crate) fn op_rest_summarize(
    context: &OpContext,
    params: Option<&Value>,
) -> Result<Value, fault::OpError> {
    summarize_as(context, params, read::ReadStyle::Rest)
}

/// Run a summary whose filters follow the given transport's rules.
fn summarize_as(
    context: &OpContext,
    params: Option<&Value>,
    style: read::ReadStyle,
) -> Result<Value, fault::OpError> {
    let schema = context.schema.read().unwrap_or_else(|e| e.into_inner());
    operation_result(
        summarize::summarize(
            &schema,
            &context.database,
            params,
            context.claim.as_ref(),
            style,
        ),
        104,
    )
}

/// Search display names through the shared search engine for the current caller.
pub(crate) fn op_text_search(
    context: &OpContext,
    params: Option<&Value>,
) -> Result<Value, fault::OpError> {
    let schema = context.schema.read().unwrap_or_else(|e| e.into_inner());
    operation_result(
        text_search::text_search(&schema, &context.database, params, context.claim.as_ref()),
        104,
    )
}

/// Follow an entity through the shared social engine.
pub(crate) fn op_follow(
    context: &OpContext,
    params: Option<&Value>,
) -> Result<Value, fault::OpError> {
    let schema = context.schema.read().unwrap_or_else(|e| e.into_inner());
    operation_result(follow::follow(&schema, &context.database, params), 103)
}

/// Remove a follow through the shared social engine.
pub(crate) fn op_unfollow(
    context: &OpContext,
    params: Option<&Value>,
) -> Result<Value, fault::OpError> {
    let schema = context.schema.read().unwrap_or_else(|e| e.into_inner());
    operation_result(follow::unfollow(&schema, &context.database, params), 103)
}

/// Read an entity's followers through the shared social engine.
pub(crate) fn op_followers(
    context: &OpContext,
    params: Option<&Value>,
) -> Result<Value, fault::OpError> {
    let schema = context.schema.read().unwrap_or_else(|e| e.into_inner());
    operation_result(follow::followers(&schema, &context.database, params), 103)
}

/// Read a user's followed entities through the shared social engine.
pub(crate) fn op_following(
    context: &OpContext,
    params: Option<&Value>,
) -> Result<Value, fault::OpError> {
    let schema = context.schema.read().unwrap_or_else(|e| e.into_inner());
    operation_result(follow::following(&schema, &context.database, params), 103)
}

/// Read the full schema through the shared schema engine, with the caller's `editable` values.
pub(crate) fn op_schema_read(
    context: &OpContext,
    params: Option<&Value>,
) -> Result<Value, fault::OpError> {
    let schema = context.schema.read().unwrap_or_else(|e| e.into_inner());
    operation_result(
        schema_ops::schema_read(&schema, &context.database, params, context.claim.as_ref()),
        104,
    )
}

/// Read entity metadata through the shared schema engine.
pub(crate) fn op_schema_entity_read(
    context: &OpContext,
    params: Option<&Value>,
) -> Result<Value, fault::OpError> {
    let schema = context.schema.read().unwrap_or_else(|e| e.into_inner());
    operation_result(
        schema_ops::schema_entity_read(&schema, &context.database, params),
        104,
    )
}

/// Read field metadata through the shared schema engine, with the caller's `editable` values.
pub(crate) fn op_schema_field_read(
    context: &OpContext,
    params: Option<&Value>,
) -> Result<Value, fault::OpError> {
    let schema = context.schema.read().unwrap_or_else(|e| e.into_inner());
    operation_result(
        schema_ops::schema_field_read(&schema, &context.database, params, context.claim.as_ref()),
        104,
    )
}

/// Create a schema field for the current caller and session.
pub(crate) fn op_schema_field_create(
    context: &OpContext,
    params: Option<&Value>,
    session_uuid: Option<&str>,
) -> Result<Value, fault::OpError> {
    let mut schema = context.schema.write().unwrap_or_else(|e| e.into_inner());
    operation_result(
        schema_ops::schema_field_create(
            &mut schema,
            &context.database,
            params,
            context.claim.as_ref(),
            session_uuid,
        ),
        104,
    )
}

/// Update a schema field for the current caller and session.
pub(crate) fn op_schema_field_update(
    context: &OpContext,
    params: Option<&Value>,
    session_uuid: Option<&str>,
) -> Result<Value, fault::OpError> {
    let mut schema = context.schema.write().unwrap_or_else(|e| e.into_inner());
    operation_result(
        schema_ops::schema_field_update(
            &mut schema,
            &context.database,
            params,
            context.claim.as_ref(),
            session_uuid,
        ),
        104,
    )
}

/// Retire a schema field for the current caller and session.
pub(crate) fn op_schema_field_delete(
    context: &OpContext,
    params: Option<&Value>,
    session_uuid: Option<&str>,
) -> Result<Value, fault::OpError> {
    let mut schema = context.schema.write().unwrap_or_else(|e| e.into_inner());
    operation_result(
        schema_ops::schema_field_delete(
            &mut schema,
            &context.database,
            params,
            context.claim.as_ref(),
            session_uuid,
        ),
        104,
    )
}

/// Revive a previously retired custom schema field for the REST API.
pub(crate) fn op_schema_field_revive(
    context: &OpContext,
    entity_type: &str,
    field_name: &str,
) -> Result<Value, fault::OpError> {
    let mut schema = context.schema.write().unwrap_or_else(|e| e.into_inner());
    operation_result(
        schema_ops::schema_field_revive(&mut schema, &context.database, entity_type, field_name),
        103,
    )
}

/// Read work schedules through the shared schedule engine.
pub(crate) fn op_work_schedule_read(
    context: &OpContext,
    params: Option<&Value>,
) -> Result<Value, fault::OpError> {
    let schema = context.schema.read().unwrap_or_else(|e| e.into_inner());
    operation_result(
        schedule::work_schedule_read(&schema, &context.database, params),
        104,
    )
}

/// Update a work schedule for the current caller and session.
pub(crate) fn op_work_schedule_update(
    context: &OpContext,
    params: Option<&Value>,
    session_uuid: Option<&str>,
) -> Result<Value, fault::OpError> {
    let schema = context.schema.read().unwrap_or_else(|e| e.into_inner());
    operation_result(
        write::work_schedule_update(
            &schema,
            &context.database,
            params,
            context.claim.as_ref(),
            session_uuid,
        ),
        104,
    )
}

/// Read locally stored user subscriptions.
pub(crate) fn op_user_subscriptions_read(context: &OpContext) -> Result<Value, fault::OpError> {
    if !context.options.user_subscriptions {
        return Err(fault::OpError::rpc_fault(
            "API user_subscriptions_read(): Not Found",
            Some(100),
        ));
    }
    operation_result(
        subscriptions::user_subscriptions_read(&context.database),
        103,
    )
}

/// Create locally stored user subscriptions.
pub(crate) fn op_user_subscriptions_create(
    context: &OpContext,
    params: Option<&Value>,
) -> Result<Value, fault::OpError> {
    if !context.options.user_subscriptions {
        return Err(fault::OpError::rpc_fault(
            "API user_subscriptions_create(): Not Found",
            Some(100),
        ));
    }
    operation_result(
        subscriptions::user_subscriptions_create(&context.database, params),
        103,
    )
}

/// List the permission groups the caller may inspect.
pub(crate) fn op_permission_groups(
    context: &OpContext,
    params: Option<&Value>,
) -> Result<Value, fault::OpError> {
    let schema = context.schema.read().unwrap_or_else(|e| e.into_inner());
    operation_result(
        permission_groups::group_read(&schema, &context.database, params, context.claim.as_ref()),
        103,
    )
}

/// Read a permission group's access to an entity type, or to its fields with `fields`.
pub(crate) fn op_permission_access(
    context: &OpContext,
    params: Option<&Value>,
    fields: bool,
) -> Result<Value, fault::OpError> {
    let schema = context.schema.read().unwrap_or_else(|e| e.into_inner());
    operation_result(
        permission_groups::access_read(
            &schema,
            &context.database,
            params,
            context.claim.as_ref(),
            fields,
        ),
        103,
    )
}

/// Read a Note conversation using the shared activity engine.
pub(crate) fn op_note_thread(
    context: &OpContext,
    params: Option<&Value>,
) -> Result<Value, fault::OpError> {
    let schema = context.schema.read().unwrap_or_else(|e| e.into_inner());
    note_thread::note_thread_contents(&schema, &context.database, params, context.claim.as_ref())
}

/// Read an activity stream for the current caller.
pub(crate) fn op_activity_stream(
    context: &OpContext,
    params: Option<&Value>,
) -> Result<Value, fault::OpError> {
    let schema = context.schema.read().unwrap_or_else(|e| e.into_inner());
    activity::activity_stream(&schema, &context.database, params, context.claim.as_ref())
}

/// Expand project navigation for the current caller.
pub(crate) fn op_nav_expand(
    context: &OpContext,
    params: Option<&Value>,
) -> Result<Value, fault::OpError> {
    let schema = context.schema.read().unwrap_or_else(|e| e.into_inner());
    nav::nav_expand(&schema, &context.database, params, context.claim.as_ref())
}

/// Search project navigation for the current caller.
pub(crate) fn op_nav_search(
    context: &OpContext,
    params: Option<&Value>,
) -> Result<Value, fault::OpError> {
    let schema = context.schema.read().unwrap_or_else(|e| e.into_inner());
    nav::nav_search(&schema, &context.database, params, context.claim.as_ref())
}

/// Export a Page layout for the current caller.
pub(crate) fn op_export_page(
    context: &OpContext,
    params: Option<&Value>,
) -> Result<Value, fault::OpError> {
    let schema = context.schema.read().unwrap_or_else(|e| e.into_inner());
    export_page::export_page(&schema, &context.database, params, context.claim.as_ref())
}

/// Update the current caller's last-accessed Project state.
pub(crate) fn op_update_project_last_accessed(
    context: &OpContext,
    params: Option<&Value>,
) -> Result<Value, fault::OpError> {
    let schema = context.schema.read().unwrap_or_else(|e| e.into_inner());
    user_state::update_project_last_accessed(
        &schema,
        &context.database,
        params,
        context.claim.as_ref(),
    )
}

/// Run an authenticated JSON-RPC method and build its response.
///
/// The context's claim identifies the caller for writes and permissions;
/// `None` runs without a caller, as the argument check does.
async fn dispatch(rpc_method: RpcMethod, payload: Value, context: OpContext) -> Response {
    if matches!(
        rpc_method,
        RpcMethod::UserSubscriptionsRead | RpcMethod::UserSubscriptionsCreate
    ) && !context.options.user_subscriptions
    {
        let name = payload["method_name"].as_str().unwrap_or_default();
        return Json(subscriptions::not_found(name)).into_response();
    }
    let OpContext {
        schema,
        database,
        claim,
        origin,
        options,
    } = context;
    let method = Some(rpc_method);
    match method {
        Some(RpcMethod::PreferencesRead) => {
            let params = read_params(&payload).cloned();
            let context = OpContext {
                schema,
                database,
                claim,
                origin,
                options,
            };
            let result =
                tokio::task::spawn_blocking(move || op_preferences_read(&context, params.as_ref()))
                    .await;
            match result {
                Ok(Ok(value)) => Json(value).into_response(),
                Ok(Err(fault::OpError::Fault(fault))) => Json(json!({
                    "exception": true, "error_code": fault.code, "message": fault.message
                }))
                .into_response(),
                Ok(Err(fault::OpError::Internal(error))) => {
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
            let context = OpContext {
                schema,
                database,
                claim,
                origin: origin.clone(),
                options,
            };
            let result = tokio::task::spawn_blocking(move || {
                let url_options = upload::UrlOptions::load(&context.database)?;
                op_read(&context, params.as_ref()).map(|value| (value, url_options))
            })
            .await;
            match result {
                Ok(Ok((mut value, url_options))) => {
                    match upload::expand_urls(&mut value, origin.as_deref(), url_options) {
                        Ok(()) => Json(json!({"results": value})).into_response(),
                        Err(message) => (StatusCode::BAD_REQUEST, message).into_response(),
                    }
                }
                Ok(Err(fault::OpError::Fault(fault))) => Json(json!({
                    "exception": true, "error_code": fault.code, "message": fault.message
                }))
                .into_response(),
                Ok(Err(fault::OpError::Internal(error))) => {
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
            let context = OpContext {
                schema,
                database,
                claim,
                origin: origin.clone(),
                options,
            };
            let result = tokio::task::spawn_blocking(move || {
                let value = op_write(
                    &context,
                    method,
                    params.as_ref(),
                    session_uuid.as_deref(),
                    write::ValueRules::Rpc,
                )?;
                let url_options = upload::UrlOptions::load(&context.database)?;
                Ok::<_, fault::OpError>((value, url_options))
            })
            .await;
            match result {
                Ok(Ok((mut value, url_options))) => {
                    match upload::expand_urls(&mut value, origin.as_deref(), url_options) {
                        Ok(()) => Json(json!({"results": value})).into_response(),
                        Err(message) => (StatusCode::BAD_REQUEST, message).into_response(),
                    }
                }
                Ok(Err(fault::OpError::Fault(fault))) => Json(json!({
                    "exception": true, "error_code": fault.code, "message": fault.message
                }))
                .into_response(),
                Ok(Err(fault::OpError::Internal(error))) => {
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
            let context = OpContext {
                schema,
                database,
                claim,
                origin,
                options,
            };
            let result = tokio::task::spawn_blocking(move || {
                op_work_schedule_read(&context, params.as_ref())
            })
            .await;
            match result {
                Ok(Ok(value)) => Json(json!({"results": value})).into_response(),
                Ok(Err(fault::OpError::Fault(fault))) => Json(json!({
                    "exception": true, "error_code": fault.code, "message": fault.message
                }))
                .into_response(),
                Ok(Err(fault::OpError::Internal(error))) => {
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
            let context = OpContext {
                schema,
                database,
                claim,
                origin,
                options,
            };
            let result = tokio::task::spawn_blocking(move || {
                op_work_schedule_update(&context, params.as_ref(), session_uuid.as_deref())
            })
            .await;
            match result {
                Ok(Ok(value)) => Json(json!({"results": value})).into_response(),
                Ok(Err(fault::OpError::Fault(fault))) => Json(json!({
                    "exception": true, "error_code": fault.code, "message": fault.message
                }))
                .into_response(),
                Ok(Err(fault::OpError::Internal(error))) => {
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
            let context = OpContext {
                schema,
                database,
                claim,
                origin,
                options,
            };
            let result = tokio::task::spawn_blocking(move || match method_kind {
                RpcMethod::SchemaRead => op_schema_read(&context, params.as_ref()),
                RpcMethod::SchemaEntityRead => op_schema_entity_read(&context, params.as_ref()),
                _ => op_schema_field_read(&context, params.as_ref()),
            })
            .await;
            match result {
                Ok(Ok(value)) => Json(json!({"results": value})).into_response(),
                Ok(Err(fault::OpError::Fault(fault))) => Json(json!({
                    "exception": true, "error_code": fault.code, "message": fault.message
                }))
                .into_response(),
                Ok(Err(fault::OpError::Internal(error))) => {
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
            let context = OpContext {
                schema,
                database,
                claim,
                origin,
                options,
            };
            let result = tokio::task::spawn_blocking(move || match method_kind {
                RpcMethod::SchemaFieldCreate => {
                    op_schema_field_create(&context, params.as_ref(), session_uuid.as_deref())
                }
                RpcMethod::SchemaFieldUpdate => {
                    op_schema_field_update(&context, params.as_ref(), session_uuid.as_deref())
                }
                _ => op_schema_field_delete(&context, params.as_ref(), session_uuid.as_deref()),
            })
            .await;
            match result {
                Ok(Ok(value)) => Json(json!({"results": value})).into_response(),
                Ok(Err(fault::OpError::Fault(fault))) => Json(json!({
                    "exception": true, "error_code": fault.code, "message": fault.message
                }))
                .into_response(),
                Ok(Err(fault::OpError::Internal(error))) => {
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
            let context = OpContext {
                schema,
                database,
                claim,
                origin,
                options,
            };
            let result =
                tokio::task::spawn_blocking(move || op_summarize(&context, params.as_ref())).await;
            match result {
                Ok(Ok(value)) => Json(json!({"results": value})).into_response(),
                Ok(Err(fault::OpError::Fault(fault))) => Json(json!({
                    "exception": true, "error_code": fault.code, "message": fault.message
                }))
                .into_response(),
                Ok(Err(fault::OpError::Internal(error))) => {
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
            let context = OpContext {
                schema,
                database,
                claim,
                origin: origin.clone(),
                options,
            };
            let result = tokio::task::spawn_blocking(move || {
                let url_options = upload::UrlOptions::load(&context.database)?;
                op_text_search(&context, params.as_ref()).map(|value| (value, url_options))
            })
            .await;
            match result {
                Ok(Ok((mut value, url_options))) => {
                    match upload::expand_urls(&mut value, origin.as_deref(), url_options) {
                        // Unlike most methods, this one's answer isn't wrapped in `results`.
                        Ok(()) => Json(value).into_response(),
                        Err(message) => (StatusCode::BAD_REQUEST, message).into_response(),
                    }
                }
                Ok(Err(fault::OpError::Fault(fault))) => Json(json!({
                    "exception": true, "message": fault.message, "error_code": fault.code
                }))
                .into_response(),
                Ok(Err(fault::OpError::Internal(error))) => {
                    eprintln!("Shotgun query_display_name_cache internal error: {error}");
                    StatusCode::INTERNAL_SERVER_ERROR.into_response()
                }
                Err(error) => {
                    eprintln!("Shotgun query_display_name_cache task failed: {error}");
                    StatusCode::INTERNAL_SERVER_ERROR.into_response()
                }
            }
        }
        Some(
            RpcMethod::Follow | RpcMethod::Unfollow | RpcMethod::Followers | RpcMethod::Following,
        ) => {
            let params = read_params(&payload).cloned();
            let context = OpContext {
                schema,
                database,
                claim,
                origin,
                options,
            };
            let method_name = match rpc_method {
                RpcMethod::Follow => "follow",
                RpcMethod::Unfollow => "unfollow",
                RpcMethod::Followers => "followers",
                _ => "following",
            };
            let result = tokio::task::spawn_blocking(move || match rpc_method {
                RpcMethod::Follow => op_follow(&context, params.as_ref()),
                RpcMethod::Unfollow => op_unfollow(&context, params.as_ref()),
                RpcMethod::Followers => op_followers(&context, params.as_ref()),
                _ => op_following(&context, params.as_ref()),
            })
            .await;
            match result {
                Ok(Ok(value)) if matches!(rpc_method, RpcMethod::Follow | RpcMethod::Unfollow) => {
                    Json(value).into_response()
                }
                Ok(Ok(value)) => Json(json!({"results": value})).into_response(),
                Ok(Err(fault::OpError::Fault(fault))) => Json(json!({
                    "exception": true, "error_code": fault.code, "message": fault.message
                }))
                .into_response(),
                Ok(Err(fault::OpError::Internal(error))) => {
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
            RpcMethod::CustomEntity(_)
            | RpcMethod::SchemaPermissionGroupRead
            | RpcMethod::SchemaPermissionEntityRead
            | RpcMethod::SchemaPermissionFieldRead,
        ) => {
            let params = read_params(&payload).cloned();
            let context = OpContext {
                schema,
                database,
                claim,
                origin,
                options,
            };
            let result = tokio::task::spawn_blocking(move || match rpc_method {
                RpcMethod::CustomEntity(action) => custom_entities::run(
                    action,
                    &context.schema,
                    &context.database,
                    params.as_ref(),
                    context.claim.as_ref(),
                ),
                RpcMethod::SchemaPermissionGroupRead => {
                    op_permission_groups(&context, params.as_ref())
                }
                kind => op_permission_access(
                    &context,
                    params.as_ref(),
                    kind == RpcMethod::SchemaPermissionFieldRead,
                ),
            })
            .await;
            match result {
                Ok(Ok(value)) => Json(json!({"results": value})).into_response(),
                Ok(Err(fault::OpError::Fault(fault))) => Json(json!({
                    "exception": true, "error_code": fault.code, "message": fault.message
                }))
                .into_response(),
                Ok(Err(fault::OpError::Internal(error))) => {
                    eprintln!("Shotgun site configuration internal error: {error}");
                    StatusCode::INTERNAL_SERVER_ERROR.into_response()
                }
                Err(error) => {
                    eprintln!("Shotgun site configuration task failed: {error}");
                    StatusCode::INTERNAL_SERVER_ERROR.into_response()
                }
            }
        }
        Some(RpcMethod::UserSubscriptionsRead) => {
            let context = OpContext {
                schema,
                database,
                claim,
                origin,
                options,
            };
            let result =
                tokio::task::spawn_blocking(move || op_user_subscriptions_read(&context)).await;
            match result {
                Ok(Ok(value)) => Json(json!({"results": value})).into_response(),
                Ok(Err(fault::OpError::Fault(fault))) => Json(json!({
                    "exception": true, "error_code": fault.code, "message": fault.message
                }))
                .into_response(),
                Ok(Err(fault::OpError::Internal(error))) => {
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
            let context = OpContext {
                schema,
                database,
                claim,
                origin,
                options,
            };
            let result = tokio::task::spawn_blocking(move || {
                op_user_subscriptions_create(&context, params.as_ref())
            })
            .await;
            match result {
                Ok(Ok(value)) => Json(value).into_response(),
                Ok(Err(fault::OpError::Fault(fault))) => Json(json!({
                    "exception": true, "error_code": fault.code, "message": fault.message
                }))
                .into_response(),
                Ok(Err(fault::OpError::Internal(error))) => {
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
            let context = OpContext {
                schema,
                database,
                claim,
                origin: origin.clone(),
                options,
            };
            let result = tokio::task::spawn_blocking(move || {
                let params = params.as_ref();
                let body = match rpc_method {
                    RpcMethod::NoteThreadContents => op_note_thread(&context, params),
                    RpcMethod::ActivityStream => op_activity_stream(&context, params),
                    RpcMethod::NavExpand => op_nav_expand(&context, params),
                    RpcMethod::NavSearch => op_nav_search(&context, params),
                    RpcMethod::ExportPage => op_export_page(&context, params),
                    _ => op_update_project_last_accessed(&context, params),
                }?;
                let url_options = upload::UrlOptions::load(&context.database)?;
                Ok::<_, fault::OpError>((body, url_options))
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
                    if matches!(
                        rpc_method,
                        RpcMethod::ExportPage | RpcMethod::UpdateProjectLastAccessed
                    ) {
                        Json(json!({"results": body})).into_response()
                    } else {
                        Json(body).into_response()
                    }
                }
                Ok(Err(fault::OpError::Fault(fault))) => {
                    let mut body = json!({"exception": true, "message": fault.message});
                    if !fault.omit_rpc_code {
                        body["error_code"] = json!(fault.code);
                    }
                    Json(body).into_response()
                }
                Ok(Err(fault::OpError::Internal(error))) => {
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
    let start = [
        "/api3/json",
        "/api/v1",
        "/page/",
        "/permissions/",
        "/preferences/",
    ]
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
        .merge(crate::rest_api::routes())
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

    /// Keep the exact JSON-RPC fault envelope after converting to structured faults.
    #[tokio::test]
    async fn structured_fault_preserves_rpc_response_bytes() {
        use std::{path::PathBuf, sync::Arc, sync::RwLock};

        let context = OpContext {
            schema: Arc::new(RwLock::new(crate::schema::Schema::default())),
            database: Database::file(PathBuf::from("unused.sqlite")),
            claim: None,
            origin: None,
            options: ServerOptions::default(),
        };
        let response = dispatch(
            RpcMethod::PreferencesRead,
            json!({"method_name": "preferences_read", "params": [{}, {}]}),
            context,
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(
            body.as_ref(),
            br#"{"exception":true,"error_code":103,"message":"API preferences_read() 'prefs' must be an array."}"#
        );
    }

    /// Keep thread faults structured and preserve envelopes with and without a code.
    #[tokio::test]
    async fn note_thread_faults_preserve_rpc_envelopes() {
        use std::{path::PathBuf, sync::Arc, sync::RwLock};

        let context = || OpContext {
            schema: Arc::new(RwLock::new(crate::schema::Schema::default())),
            database: Database::file(PathBuf::from("unused.sqlite")),
            claim: None,
            origin: None,
            options: ServerOptions::default(),
        };
        let error = op_note_thread(&context(), Some(&json!({"note_id": -1}))).unwrap_err();
        let fault::OpError::Fault(fault) = error else {
            panic!("expected a structured fault");
        };
        assert!(fault.omit_rpc_code);
        assert_eq!(
            fault.message,
            "Uncaught exception! Every request must contain a note_id"
        );
        for (params, expected) in [
            (
                json!({"note_id": -1}),
                br#"{"exception":true,"message":"Uncaught exception! Every request must contain a note_id"}"#.as_slice(),
            ),
            (
                json!({}),
                br#"{"exception":true,"message":"API note_thread_contents() 'note_id' missing:\n{}","error_code":103}"#.as_slice(),
            ),
        ] {
            let response = dispatch(
                RpcMethod::NoteThreadContents,
                json!({"method_name": "note_thread_contents", "params": [{}, params]}),
                context(),
            )
            .await;
            assert_eq!(response.status(), StatusCode::OK);
            let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            assert_eq!(body.as_ref(), expected);
        }
    }

    /// Keep activity validation faults structured and preserve optional RPC codes.
    #[tokio::test]
    async fn activity_faults_preserve_rpc_envelopes() {
        use std::{path::PathBuf, sync::Arc, sync::RwLock};

        let context = || OpContext {
            schema: Arc::new(RwLock::new(crate::schema::Schema::default())),
            database: Database::file(PathBuf::from("unused.sqlite")),
            claim: None,
            origin: None,
            options: ServerOptions::default(),
        };
        let error = op_activity_stream(&context(), Some(&json!({}))).unwrap_err();
        let fault::OpError::Fault(fault) = error else {
            panic!("expected a structured fault");
        };
        assert_eq!(fault.code, 103);
        assert!(!fault.omit_rpc_code);
        for (params, expected) in [
            (
                json!({}),
                br#"{"exception":true,"message":"Invalid parameter: type","error_code":103}"#.as_slice(),
            ),
            (
                json!("invalid"),
                br#"{"exception":true,"message":"Uncaught exception! no implicit conversion of String into Integer"}"#.as_slice(),
            ),
        ] {
            let response = dispatch(
                RpcMethod::ActivityStream,
                json!({"method_name": "activity_stream", "params": [{}, params]}),
                context(),
            )
            .await;
            assert_eq!(response.status(), StatusCode::OK);
            let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            assert_eq!(body.as_ref(), expected);
        }
    }

    /// Keep Page export failures structured without changing the RPC envelope.
    #[tokio::test]
    async fn export_page_fault_preserves_rpc_envelope() {
        use std::{path::PathBuf, sync::Arc, sync::RwLock};

        let context = || OpContext {
            schema: Arc::new(RwLock::new(crate::schema::Schema::default())),
            database: Database::file(PathBuf::from("unused.sqlite")),
            claim: None,
            origin: None,
            options: ServerOptions::default(),
        };
        let error = op_export_page(&context(), Some(&json!({}))).unwrap_err();
        let fault::OpError::Fault(fault) = error else {
            panic!("expected a structured fault");
        };
        assert_eq!(fault.code, 103);
        assert!(!fault.omit_rpc_code);
        let response = dispatch(
            RpcMethod::ExportPage,
            json!({"method_name": "export_page", "params": [{}, {}]}),
            context(),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(
            body.as_ref(),
            br#"{"exception":true,"message":"API export_page() 'format' missing:\n{}","error_code":103}"#
        );
    }

    /// Keep Project access validation failures structured and RPC-compatible.
    #[tokio::test]
    async fn project_access_fault_preserves_rpc_envelope() {
        use std::{path::PathBuf, sync::Arc, sync::RwLock};

        let context = || OpContext {
            schema: Arc::new(RwLock::new(crate::schema::Schema::default())),
            database: Database::file(PathBuf::from("unused.sqlite")),
            claim: None,
            origin: None,
            options: ServerOptions::default(),
        };
        let error = op_update_project_last_accessed(&context(), Some(&json!({}))).unwrap_err();
        let fault::OpError::Fault(fault) = error else {
            panic!("expected a structured fault");
        };
        assert_eq!(fault.code, 103);
        assert!(!fault.omit_rpc_code);
        let response = dispatch(
            RpcMethod::UpdateProjectLastAccessed,
            json!({"method_name": "update_project_last_accessed_by_current_user", "params": [{}, {}]}),
            context(),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(
            body.as_ref(),
            br#"{"exception":true,"message":"API update_project_last_accessed_by_current_user() invalid/missing integer entity 'project_id':\n{}","error_code":103}"#
        );
    }

    /// Keep navigation faults structured while preserving RPC's optional codes.
    #[tokio::test]
    async fn navigation_faults_preserve_rpc_envelopes() {
        use std::{path::PathBuf, sync::Arc, sync::RwLock};

        let context = || OpContext {
            schema: Arc::new(RwLock::new(crate::schema::Schema::default())),
            database: Database::file(PathBuf::from("unused.sqlite")),
            claim: None,
            origin: None,
            options: ServerOptions::default(),
        };
        let error = op_nav_expand(&context(), Some(&json!({}))).unwrap_err();
        let fault::OpError::Fault(fault) = error else {
            panic!("expected a structured fault");
        };
        assert_eq!(fault.code, 107);
        for (method, params, expected) in [
            (
                RpcMethod::NavExpand,
                json!("invalid"),
                br#"{"exception":true,"message":"Uncaught exception! no implicit conversion of String into Integer"}"#.as_slice(),
            ),
            (
                RpcMethod::NavExpand,
                json!({}),
                br#"{"exception":true,"message":"Invalid seed entity type field provided.","error_code":107}"#.as_slice(),
            ),
            (
                RpcMethod::NavSearch,
                json!({"root_path": "/", "search_criteria": {"search_string": "test"}}),
                br#"{"exception":true,"message":"Invalid seed entity type field provided.","error_code":107}"#.as_slice(),
            ),
        ] {
            let response = dispatch(method, json!({"params": [{}, params]}), context()).await;
            assert_eq!(response.status(), StatusCode::OK);
            let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            assert_eq!(body.as_ref(), expected);
        }
    }

    /// Honor the subscription feature flag even when operations are called directly.
    #[test]
    fn subscription_operations_respect_server_option() {
        use std::{path::PathBuf, sync::Arc, sync::RwLock};

        let mut context = OpContext {
            schema: Arc::new(RwLock::new(crate::schema::Schema::default())),
            database: Database::file(PathBuf::from("unused.sqlite")),
            claim: None,
            origin: None,
            options: ServerOptions::default(),
        };
        for error in [
            op_user_subscriptions_read(&context).unwrap_err(),
            op_user_subscriptions_create(&context, None).unwrap_err(),
        ] {
            let fault::OpError::Fault(fault) = error else {
                panic!("expected a structured fault");
            };
            assert_eq!(fault.code, 100);
            assert!(fault.message.ends_with("(): Not Found"));
        }
        context.options.user_subscriptions = true;
        let error = op_user_subscriptions_create(&context, None).unwrap_err();
        let fault::OpError::Fault(fault) = error else {
            panic!("expected a validation fault");
        };
        assert_eq!(
            fault.message,
            "Uncaught exception! no implicit conversion of NilClass into Hash"
        );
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
            Extension(Database::file(missing_db)),
            Extension(ServerOptions::default()),
            HeaderMap::new(),
            Bytes::from(body),
        )
        .await;
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    }
}
