//! Serve the web-app endpoints that `shotgun_api3` does not expose.
//!
//! These are the permission, preference, and schema pages documented in
//! `UNOFFICIAL_APIS.md`. Like the source server, they identify the caller by
//! the `_session_id` cookie that `get_session_token` issues, redirect requests
//! without a valid session to the login page, and ignore `csrf_token` form
//! fields. Pages that change the site also check the caller's role when the
//! database has cloned permission data.

use axum::{
    Extension, Json, Router,
    body::Bytes,
    extract::{Path, Request},
    http::{HeaderMap, Method, StatusCode, Uri, header},
    middleware::{self, Next},
    response::{Html, IntoResponse, Response},
    routing::{MethodRouter, get, post},
};
use rusqlite::{Connection, TransactionBehavior};
use serde_json::{Value, json};

use super::{enablement, identity, not_implemented, permissions::ReadPermissions, read::ReadError};
use crate::{
    ServerOptions, SharedSchema, database::Database, permissions as permission_store,
    preferences::SitePreferences, schema::Schema,
};

mod roles;

/// The caller identified by a request's `_session_id` cookie.
#[derive(Clone)]
pub(super) struct WebCaller(pub identity::Caller);

/// Register the session-protected web routes.
pub(super) fn routes() -> Router {
    Router::new()
        .route("/page/reload_schema", page(get(reload_schema)))
        .route(
            "/page/simple_global_permissions",
            page(get(simple_global_permissions).post(simple_global_permissions)),
        )
        .route("/page/get_permissions", page(post(get_permissions)))
        .route("/page/set_permissions", page(post(set_permissions)))
        .route(
            "/page/set_page_exportable",
            page(get(page_export_method_not_allowed).post(set_page_exportable)),
        )
        .route(
            "/page/permissions_for_entity_type",
            page(post(permissions_for_entity_type)),
        )
        .route(
            "/permissions/data/{entity_type}",
            get(permission_data).fallback(not_found),
        )
        .route(
            "/permissions/fields_data/{entity_type}",
            get(permission_fields_data).fallback(not_found),
        )
        .route(
            "/preferences/get_prefs",
            page(get(get_prefs).post(get_prefs)),
        )
        .route("/preferences/update_prefs", page(post(update_prefs)))
        .merge(roles::routes())
        .route_layer(middleware::from_fn(require_session))
}

/// Answer other methods on a `/page` route like the source: `405` naming the method.
fn page(router: MethodRouter) -> MethodRouter {
    router.fallback(|method: Method| async move {
        (
            StatusCode::METHOD_NOT_ALLOWED,
            format!("Method '{method}' is not allowed."),
        )
    })
}

/// Answer other methods on a `/permissions` route like the source: `404`.
async fn not_found() -> StatusCode {
    StatusCode::NOT_FOUND
}

/// Find one cookie's value in a request's `Cookie` headers.
pub(super) fn cookie<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(';'))
        .filter_map(|pair| pair.trim().split_once('='))
        .find(|(key, _)| *key == name)
        .map(|(_, value)| value)
}

/// Escape a query value like Ruby's `CGI.escape`, which the source uses in redirects.
fn cgi_escape(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'*' | b'-' | b'.' | b'_' => {
                escaped.push(char::from(byte));
            }
            b' ' => escaped.push('+'),
            _ => escaped.push_str(&format!("%{byte:02X}")),
        }
    }
    escaped
}

/// Build the source's `302` page, which names its target in both `Location` and the body.
pub(super) fn redirect(headers: &HeaderMap, target: &str) -> Response {
    let host = headers
        .get(header::HOST)
        .and_then(|host| host.to_str().ok())
        .unwrap_or("localhost");
    let url = format!("http://{host}{target}");
    (
        StatusCode::FOUND,
        [
            (header::LOCATION, url.clone()),
            (header::CONTENT_TYPE, "text/html; charset=utf-8".to_owned()),
        ],
        format!(
            "<html><body>You are being <a href=\"{}\">redirected</a>.</body></html>",
            url.replace('&', "&amp;")
        ),
    )
        .into_response()
}

/// Send a request without a valid session to the login page.
///
/// The source's `return_path` leaves out the role type segment of
/// `/permissions/data/{type}` and `/permissions/fields_data/{type}`.
pub(super) fn login_redirect(headers: &HeaderMap, uri: &Uri) -> Response {
    let path = uri.path();
    let path = ["/permissions/data/", "/permissions/fields_data/"]
        .iter()
        .find_map(|prefix| {
            path.starts_with(prefix)
                .then(|| prefix.trim_end_matches('/'))
        })
        .unwrap_or(path);
    let return_path = match uri.query() {
        Some(query) => format!("{path}?{query}"),
        None => path.to_owned(),
    };
    redirect(
        headers,
        &format!("/user/login?return_path={}", cgi_escape(&return_path)),
    )
}

/// Require a valid `_session_id` cookie and record its caller for the handler.
///
/// Sessions are always checked, as for JSON-RPC session tokens; with
/// authentication on, the session's user must also still be active.
async fn require_session(mut request: Request, next: Next) -> Response {
    let schema = request.extensions().get::<SharedSchema>().cloned();
    let database = request.extensions().get::<Database>().cloned();
    let options = request
        .extensions()
        .get::<ServerOptions>()
        .cloned()
        .unwrap_or_default();
    let (Some(schema), Some(database)) = (schema, database) else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    let Some(token) = cookie(request.headers(), "_session_id").map(str::to_owned) else {
        return login_redirect(request.headers(), request.uri());
    };
    let result = tokio::task::spawn_blocking(move || {
        let schema = schema.read().unwrap_or_else(|error| error.into_inner());
        identity::authenticate_session(&schema, &database, options.authentication, &token)
    })
    .await;
    match result {
        Ok(Ok(caller)) => {
            request.extensions_mut().insert(WebCaller(caller));
            next.run(request).await
        }
        Ok(Err(identity::AuthError::Internal(error))) => {
            eprintln!("Shotgun web session internal error: {error}");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
        Ok(Err(_)) => login_redirect(request.headers(), request.uri()),
        Err(error) => {
            eprintln!("Shotgun web session task failed: {error}");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

/// Tell whether the session's caller has an allowing global rule, such as `set_permissions`.
///
/// Databases without cloned permission data allow everything. A caller with
/// no matching record or no role has no rules, so it is refused.
pub(super) fn caller_allows(
    schema: &Schema,
    connection: &Connection,
    caller: &WebCaller,
    rule_type: &str,
) -> crate::schema::Result<bool> {
    if !permission_store::has_data(connection)? {
        return Ok(true);
    }
    let caller = &caller.0;
    let Some(id) = caller.user_id else {
        return Ok(false);
    };
    let role = match ReadPermissions::for_actor(schema, connection, caller.claim.kind(), id) {
        Ok(Some(role)) => role,
        Ok(None) => return Ok(true),
        Err(ReadError::Fault(_) | ReadError::Structured(_)) => return Ok(false),
        Err(ReadError::Internal(error)) => return Err(error),
    };
    role.allows(rule_type).map_err(|error| match error {
        ReadError::Internal(error) => error,
        fault => Box::new(fault) as Box<dyn std::error::Error + Send + Sync>,
    })
}

/// Check a global rule for the session's caller off the async runtime.
///
/// Returns the internal-error response when the check itself fails.
async fn check_rule(
    schema: SharedSchema,
    database: Database,
    caller: WebCaller,
    rule_type: &'static str,
) -> Result<bool, Response> {
    let result = tokio::task::spawn_blocking(move || {
        let connection = database.open_read_only()?;
        let schema = schema.read().unwrap_or_else(|error| error.into_inner());
        caller_allows(&schema, &connection, &caller, rule_type)
    })
    .await;
    match result {
        Ok(Ok(allowed)) => Ok(allowed),
        Ok(Err(error)) => {
            eprintln!("Shotgun web permission check internal error: {error}");
            Err(StatusCode::INTERNAL_SERVER_ERROR.into_response())
        }
        Err(error) => {
            eprintln!("Shotgun web permission check task failed: {error}");
            Err(StatusCode::INTERNAL_SERVER_ERROR.into_response())
        }
    }
}

/// The source's reply when a caller without `set_permissions` changes roles.
pub(super) const NO_SET_PERMISSIONS: &str = "User doesn't have permission to set permissions.";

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
    Extension(database): Extension<Database>,
    Path(entity_type): Path<String>,
) -> Response {
    if !matches!(entity_type.as_str(), "HumanUser" | "ApiUser") {
        return Json(json!({})).into_response();
    }
    let result = tokio::task::spawn_blocking(move || {
        let connection = database.open_read_only()?;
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

/// Return field-permission summaries for the requested role IDs.
///
/// Summaries are recomputed from each role's rules and the current schema,
/// using the cloned field lists as the layout. Roles without a cloned summary
/// use another role's layout.
async fn permission_fields_data(
    Extension(schema): Extension<SharedSchema>,
    Extension(database): Extension<Database>,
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
        let connection = database.open_read_only()?;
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
            let template = fields
                .get(code)
                .or_else(|| fields.as_object().and_then(|fields| fields.values().next()))
                .ok_or_else(|| std::io::Error::other("field permission layout is missing"))?;
            let schema = schema.read().unwrap_or_else(|error| error.into_inner());
            selected.insert(
                code.to_owned(),
                permission_store::field_summaries(role, template, &schema),
            );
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
    Extension(database): Extension<Database>,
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
        let connection = database.open_read_only()?;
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
async fn get_permissions(Extension(database): Extension<Database>, body: Bytes) -> Response {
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
        let connection = database.open_read_only()?;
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

/// Apply permission editor changes to the stored rules (see `permissions::set_permissions`).
async fn set_permissions(
    Extension(schema): Extension<SharedSchema>,
    Extension(database): Extension<Database>,
    Extension(caller): Extension<WebCaller>,
    body: Bytes,
) -> Response {
    match check_rule(schema, database.clone(), caller, "set_permissions").await {
        Ok(true) => {}
        Ok(false) => return Json(json!({"error_message": NO_SET_PERMISSIONS})).into_response(),
        Err(response) => return response,
    }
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
    let Some(changes) = changes else {
        return invalid();
    };
    let result = tokio::task::spawn_blocking(
        move || -> crate::schema::Result<Result<Option<Value>, String>> {
            let mut connection = database.open_read_write()?;
            if !permission_store::has_data(&connection)? {
                return Ok(Ok(None));
            }
            let transaction = connection.transaction()?;
            let response = permission_store::set_permissions(&transaction, &changes)?;
            // The source keeps the changes before a failing one, so commit either way.
            transaction.commit()?;
            Ok(response.map(Some))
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
    Extension(database): Extension<Database>,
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
            let connection = database.open_read_only()?;
            let prefs = SitePreferences::load(&connection)?;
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
///
/// Callers without `admin_ui_access` are redirected to the source's forbidden page.
async fn get_prefs(
    Extension(schema): Extension<SharedSchema>,
    Extension(database): Extension<Database>,
    Extension(caller): Extension<WebCaller>,
    headers: HeaderMap,
) -> Response {
    match check_rule(schema, database.clone(), caller, "admin_ui_access").await {
        Ok(true) => {}
        Ok(false) => {
            return redirect(
                &headers,
                &format!(
                    "/page/bad_request?json=true&warning%5Bmessage%5D={}&warning%5Bmessage_type%5D=page_forbidden",
                    cgi_escape("ERROR: User does not have permission to access site preferences.")
                ),
            );
        }
        Err(response) => return response,
    }
    let result = tokio::task::spawn_blocking(move || -> Result<Value, rusqlite::Error> {
        let conn = database.open_read_only()?;
        Ok(SitePreferences::load(&conn)?.to_get_prefs_json())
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
/// An optional `permissions` JSON payload changes entity checkbox rules first
/// (see `permissions::apply_preference_permissions`); invalid JSON gets the
/// source's `400`, and a payload the source fails on gets `500` without
/// saving the preferences.
///
/// Changing a `use_<plural>` preference enables or disables that entity type
/// (see `enablement`), saving its schema changes in the same transaction.
///
/// Callers without `admin_ui_access` get the source's `401` with a blank page.
async fn update_prefs(
    Extension(schema): Extension<SharedSchema>,
    Extension(database): Extension<Database>,
    Extension(caller): Extension<WebCaller>,
    body: Bytes,
) -> Response {
    match check_rule(schema.clone(), database.clone(), caller, "admin_ui_access").await {
        Ok(true) => {}
        Ok(false) => return (StatusCode::UNAUTHORIZED, Html(" ")).into_response(),
        Err(response) => return response,
    }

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
    let permissions = match pairs
        .iter()
        .rev()
        .find(|(key, _)| key == "permissions")
        .map(|(_, value)| serde_json::from_str::<Value>(value))
    {
        None => None,
        Some(Ok(value)) => Some(value),
        // An empty value reaches the source's controller, which fails.
        Some(Err(_))
            if pairs
                .iter()
                .any(|(key, value)| key == "permissions" && value.is_empty()) =>
        {
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
        Some(Err(_)) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"status": "error", "error": "Invalid JSON in parameter(s)"})),
            )
                .into_response();
        }
    };
    let updates: Vec<(String, String)> = pairs
        .into_iter()
        .filter(|(key, _)| !matches!(key.as_str(), "pref_type" | "csrf_token" | "permissions"))
        .collect();
    let result = tokio::task::spawn_blocking(move || -> crate::schema::Result<bool> {
        let mut conn = database.open_read_write()?;
        if let Some(permissions) = permissions {
            // Like the source, entries before a failure stay applied.
            let transaction = conn.transaction()?;
            let applied =
                permission_store::apply_preference_permissions(&transaction, &permissions)?;
            transaction.commit()?;
            if applied.is_err() {
                return Ok(false);
            }
        }

        // Enabling or disabling entity types changes the schema, so the
        // preferences and schema commit together under the schema lock.
        let mut schema = schema.write().unwrap_or_else(|error| error.into_inner());
        let transaction = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let before = SitePreferences::load(&transaction)?;
        SitePreferences::apply_updates_in(&transaction, &updates)?;
        let after = SitePreferences::load(&transaction)?;
        let mut changed = schema.clone();
        let warnings = enablement::apply(&mut changed, &transaction, &before, &after)?;
        if changed != *schema {
            changed.save_changes(&schema, &transaction)?;
        }
        transaction.commit()?;
        *schema = changed;
        for warning in warnings {
            eprintln!("Shotgun update_prefs warning: {warning}");
        }
        Ok(true)
    })
    .await;
    match result {
        Ok(Ok(true)) => Html(" ").into_response(),
        Ok(Ok(false)) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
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

/// Store one Page's CSV export layout from `POST /page/set_page_exportable`.
///
/// The real endpoint does not validate the Page ID or CSV specification. It
/// returns `201` for the first layout and `200` when that layout is updated.
async fn set_page_exportable(Extension(database): Extension<Database>, body: Bytes) -> Response {
    let Ok(body_str) = std::str::from_utf8(&body) else {
        return (StatusCode::BAD_REQUEST, "Invalid form body").into_response();
    };
    let Ok(parsed_url) = reqwest::Url::parse(&format!("http://localhost/?{body_str}")) else {
        return (StatusCode::BAD_REQUEST, "Invalid form body").into_response();
    };
    let form: std::collections::BTreeMap<String, String> =
        parsed_url.query_pairs().into_owned().collect();
    let page_id = form.get("id").cloned().unwrap_or_default();
    let layout_name = form.get("layout_name").cloned().unwrap_or_default();
    let layout_display_name = form.get("layout_display_name").cloned().unwrap_or_default();
    let page_display_name = form.get("page_display_name").cloned().unwrap_or_default();
    let csv_spec = form.get("csv_spec").cloned();
    let exportable = form
        .get("exportable")
        .is_some_and(|value| value.eq_ignore_ascii_case("true"));
    let result = tokio::task::spawn_blocking(move || -> crate::schema::Result<bool> {
        let connection = database.open_read_write()?;
        connection.execute_batch(
            "CREATE TABLE IF NOT EXISTS _fake_sg_page_exports (
                page_id TEXT NOT NULL,
                layout_name TEXT NOT NULL,
                page_display_name TEXT NOT NULL,
                layout_display_name TEXT NOT NULL,
                exportable INTEGER NOT NULL,
                csv_spec TEXT,
                PRIMARY KEY (page_id, layout_name)
            )",
        )?;
        let exists: bool = connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM _fake_sg_page_exports WHERE page_id = ?1 AND layout_name = ?2)",
            rusqlite::params![page_id, layout_name],
            |row| row.get(0),
        )?;
        let page_table_exists: bool = connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'Page')",
            [],
            |row| row.get(0),
        )?;
        let page_exists = if page_table_exists {
            connection.query_row(
                "SELECT EXISTS(SELECT 1 FROM Page WHERE CAST(id AS TEXT) = ?1)",
                [&page_id],
                |row| row.get::<_, bool>(0),
            )?
        } else {
            false
        };
        connection.execute(
            "INSERT INTO _fake_sg_page_exports \
             (page_id, layout_name, page_display_name, layout_display_name, exportable, csv_spec) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6) \
             ON CONFLICT (page_id, layout_name) DO UPDATE SET \
             page_display_name = excluded.page_display_name, \
             layout_display_name = excluded.layout_display_name, \
             exportable = excluded.exportable, csv_spec = excluded.csv_spec",
            rusqlite::params![
                page_id,
                layout_name,
                page_display_name,
                layout_display_name,
                exportable,
                csv_spec
            ],
        )?;
        Ok(exists || !page_exists)
    })
    .await;
    match result {
        Ok(Ok(false)) => (StatusCode::CREATED, Html("Page available for export")).into_response(),
        Ok(Ok(true)) => (StatusCode::OK, Html("Page exportable status updated")).into_response(),
        Ok(Err(error)) => {
            eprintln!("Shotgun set_page_exportable internal error: {error}");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }

        Err(error) => {
            eprintln!("Shotgun set_page_exportable task failed: {error}");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

/// Return the source's HTML 405 response for unsupported Page export methods.
async fn page_export_method_not_allowed() -> Response {
    (
        StatusCode::METHOD_NOT_ALLOWED,
        Html("Method 'GET' is not allowed."),
    )
        .into_response()
}
