//! REST API routing and protocol handling shared by both server entry points.

use axum::{
    Extension, Router,
    body::Bytes,
    extract::DefaultBodyLimit,
    http::{HeaderMap, HeaderValue, Method, StatusCode, Uri, header},
    response::{IntoResponse, Response},
    routing::any,
};
use serde_json::json;

mod bearer;
mod entity;
mod envelope;
mod error;
mod inflect;
mod jwt;
mod params;
mod query;
mod schema;
mod search;
mod secrets;
mod site;
mod token;
mod upload;
mod webhooks;
mod write;

/// Register REST version prefixes, including the reference's unknown-version response.
pub(crate) fn routes() -> Router {
    Router::new()
        .route("/api/v1", any(dispatch))
        .route("/api/v1/", any(dispatch))
        .route("/api/v1/{*path}", any(dispatch))
        .route("/api/v1.1", any(dispatch))
        .route("/api/v1.1/", any(dispatch))
        .route("/api/v1.1/{*path}", any(dispatch))
        .route("/api/v2", any(dispatch))
        .route("/api/v2/", any(dispatch))
        .route("/api/v2/{*path}", any(dispatch))
        .layer(DefaultBodyLimit::disable())
}

/// Handle the unauthenticated info route and unmatched REST paths.
#[allow(clippy::too_many_arguments)]
async fn dispatch(
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    Extension(schema): Extension<crate::SharedSchema>,
    Extension(database): Extension<crate::database::Database>,
    Extension(server_options): Extension<crate::ServerOptions>,
    Extension(dispatcher): Extension<crate::webhooks::Dispatcher>,
    body: Bytes,
) -> Response {
    let is_json = headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(';').next())
        .is_some_and(|value| value.trim().eq_ignore_ascii_case("application/json"));
    if is_json && !body.is_empty() {
        let text = String::from_utf8_lossy(&body);
        match crate::shotgun_api::json_text::request_parse_error(&text) {
            Some(crate::shotgun_api::json_text::RequestParseError::InvalidJson(detail)) => {
                return error::RestError {
                    status: StatusCode::BAD_REQUEST,
                    code: 103,
                    title: "Invalid JSON body".into(),
                    source: json!({"body": detail}),
                    detail: serde_json::Value::Null,
                    id: Some(serde_json::Value::Null),
                    crud_error_uuid: false,
                }
                .render("application/json", method == Method::HEAD);
            }
            Some(crate::shotgun_api::json_text::RequestParseError::InvalidFloat) => {
                eprintln!("REST JSON body parsing failed: invalid float");
                return StatusCode::INTERNAL_SERVER_ERROR.into_response();
            }
            None => {}
        }
    }
    if method == Method::OPTIONS {
        return options(&headers);
    }
    let accept = headers
        .get(header::ACCEPT)
        .and_then(|value| value.to_str().ok());
    let supported_accept = accept.map(normalize_accept);
    if accept.is_some_and(|value| !value.trim().is_empty())
        && supported_accept.as_deref() == Some("")
    {
        return (
            StatusCode::NOT_ACCEPTABLE,
            [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
            " ",
        )
            .into_response();
    }
    let accept = supported_accept.as_deref();
    let rest_path = RestPath::parse(uri.path());
    let route = rest_path.map(|path| path.route);
    if method == Method::POST && route == Some("auth/access_token") {
        return token::grant(
            schema,
            database,
            server_options,
            &headers,
            &body,
            content_type(accept),
        )
        .await;
    }
    let info = route == Some("");
    if info && (method == Method::GET || method == Method::HEAD) {
        let body = json!({
            "data": {
                "shotgun_version": "fake-sg",
                "api_version": "1.1",
                "shotgun_version_number": "8.91.0.0",
                "shotgun_build_number": "fake-sg",
                "commit_hash_id": "fake-sg",
                "portfolio_version": "fake-sg",
                "unified_login_flow_enabled": false,
                "authentication_app_session_launcher_enabled": false,
                "user_authentication_method": "default",
                "site_id": null,
                "site_name": "fake-sg",
                "os": std::env::consts::OS,
            }
        });
        let mut response = (
            StatusCode::OK,
            [(header::CONTENT_TYPE, content_type(accept))],
            body.to_string(),
        )
            .into_response();
        if method == Method::HEAD {
            *response.body_mut() = axum::body::Body::empty();
        }
        return response;
    }
    if info {
        return (
            StatusCode::NOT_ACCEPTABLE,
            [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
            " ",
        )
            .into_response();
    }
    let route = route.unwrap_or_default();
    let head = method == Method::HEAD;
    let claim = if requires_authentication(&method, route) {
        match bearer::authenticate(
            schema.clone(),
            database.clone(),
            server_options.authentication,
            &headers,
            content_type(accept),
            method == Method::HEAD,
        )
        .await
        {
            Ok(claim) => Some(claim),
            Err(response) => return response,
        }
    } else {
        None
    };
    let context = crate::shotgun_api::OpContext {
        schema,
        database,
        claim,
        origin: request_origin(&headers),
        options: server_options,
    };
    if is_entity_write(&method, route)
        && let Some(response) = validate_entity_write_body(&headers, &body, content_type(accept))
    {
        return response;
    }
    if webhooks::is_route(&method, route) {
        let request = webhooks::WebhookRequest {
            method: &method,
            route,
            prefix: rest_path.map_or("/api/v1.1", |path| path.prefix),
            query: uri.query(),
            body: &body,
            content_type: content_type(accept),
        };
        let mut response = webhooks::dispatch(request, context, dispatcher).await;
        if head {
            *response.body_mut() = axum::body::Body::empty();
        }
        return response;
    }
    if site::is_route(&method, route) {
        let mut response = site::dispatch(
            &method,
            route,
            rest_path.map_or("/api/v1.1", |path| path.prefix),
            uri.query(),
            &body,
            context,
            content_type(accept),
            accept,
        )
        .await;
        if head {
            *response.body_mut() = axum::body::Body::empty();
        }
        return response;
    }
    if let Some(rest_path) = rest_path {
        let parts: Vec<_> = rest_path.route.split('/').collect();
        match parts.as_slice() {
            ["entity", "_batch"] if method == Method::POST => {
                return write::batch(rest_path.prefix, context, &body, content_type(accept)).await;
            }
            ["entity", entity]
                if method == Method::POST
                    && !entity.is_empty()
                    && *entity != "_batch"
                    && *entity != "_text_search" =>
            {
                return write::create(
                    rest_path.prefix,
                    entity,
                    uri.query(),
                    context,
                    &body,
                    content_type(accept),
                )
                .await;
            }
            ["entity", entity, id]
                if method == Method::PUT
                    && !entity.is_empty()
                    && !id.is_empty()
                    && id.bytes().all(|byte| byte.is_ascii_digit()) =>
            {
                if let Ok(record_id) = id.parse::<i64>() {
                    return write::update(
                        rest_path.prefix,
                        entity,
                        record_id,
                        uri.query(),
                        context,
                        &body,
                        content_type(accept),
                    )
                    .await;
                }
            }
            ["entity", entity, id]
                if method == Method::DELETE
                    && !entity.is_empty()
                    && !id.is_empty()
                    && id.bytes().all(|byte| byte.is_ascii_digit()) =>
            {
                if let Ok(record_id) = id.parse::<i64>() {
                    return write::delete(entity, record_id, context, content_type(accept)).await;
                }
            }
            ["entity", entity, id]
                if method == Method::POST
                    && !entity.is_empty()
                    && !id.is_empty()
                    && id.bytes().all(|byte| byte.is_ascii_digit()) =>
            {
                if let Ok(record_id) = id.parse::<i64>() {
                    return write::revive(
                        rest_path.prefix,
                        entity,
                        record_id,
                        uri.query(),
                        context,
                        content_type(accept),
                    )
                    .await;
                }
            }
            _ => {}
        }
    }
    if is_query(&method, route)
        && let Some(response) = validate_query_body(&body, is_json, content_type(accept))
    {
        return response;
    }
    let prefix = rest_path.map_or("/api/v1.1", |path| path.prefix);
    let query = uri.query().unwrap_or_default().to_owned();
    let read_request = |segment: &str| entity::ReadRequest {
        prefix,
        segment: segment.to_owned(),
        content_type: content_type(accept),
        head,
    };
    match route.split('/').collect::<Vec<_>>().as_slice() {
        ["entity", segment]
            if inflect::is_entity_segment(segment) && (method == Method::GET || head) =>
        {
            return entity::list(context, read_request(segment), query).await;
        }
        ["entity", segment, id]
            if inflect::is_entity_segment(segment)
                && is_record_id(id)
                && (method == Method::GET || head) =>
        {
            let request = entity::RecordRequest {
                read: read_request(segment),
                id: (*id).to_owned(),
                query,
            };
            return entity::single(context, request).await;
        }
        ["entity", segment, id, "relationships", field]
            if inflect::is_entity_segment(segment)
                && is_record_id(id)
                && !field.is_empty()
                && (method == Method::GET || head) =>
        {
            let request = entity::RecordRequest {
                read: read_request(segment),
                id: (*id).to_owned(),
                query,
            };
            return entity::relationship(context, request, (*field).to_owned()).await;
        }
        ["entity", segment, id, field]
            if inflect::is_entity_segment(segment)
                && is_record_id(id)
                && !field.is_empty()
                && !matches!(
                    *field,
                    "activity_stream" | "thread_contents" | "followers" | "following" | "_upload"
                )
                && (method == Method::GET || head) =>
        {
            let request = entity::RecordRequest {
                read: read_request(segment),
                id: (*id).to_owned(),
                query,
            };
            return entity::file_field(context, request, (*field).to_owned()).await;
        }
        ["entity", segment, id, "_upload"]
            if inflect::is_entity_segment(segment)
                && is_record_id(id)
                && (method == Method::GET || head) =>
        {
            if let Ok(record_id) = id.parse::<i64>() {
                return upload::start(
                    prefix,
                    segment,
                    record_id,
                    None,
                    uri.query(),
                    context,
                    content_type(accept),
                    head,
                )
                .await;
            }
        }
        ["entity", segment, id, "_upload"]
            if inflect::is_entity_segment(segment) && is_record_id(id) && method == Method::PUT =>
        {
            if let Ok(record_id) = id.parse::<i64>() {
                return upload::transfer(
                    prefix,
                    segment,
                    record_id,
                    None,
                    uri.query(),
                    &headers,
                    body,
                    context,
                    content_type(accept),
                )
                .await;
            }
        }
        ["entity", segment, id, "_upload"]
            if inflect::is_entity_segment(segment)
                && is_record_id(id)
                && method == Method::POST =>
        {
            if let Ok(record_id) = id.parse::<i64>() {
                return upload::complete(
                    segment,
                    record_id,
                    None,
                    &body,
                    context,
                    content_type(accept),
                )
                .await;
            }
        }
        ["entity", segment, id, "_upload", "multipart"]
            if inflect::is_entity_segment(segment)
                && is_record_id(id)
                && (method == Method::GET || head) =>
        {
            return upload::multipart(content_type(accept), head).await;
        }
        ["entity", segment, id, "_upload", "multipart_abort"]
            if inflect::is_entity_segment(segment)
                && is_record_id(id)
                && method == Method::POST =>
        {
            return upload::multipart_abort(&body, content_type(accept)).await;
        }
        ["entity", segment, id, field, "_upload"]
            if inflect::is_entity_segment(segment)
                && is_record_id(id)
                && !field.is_empty()
                && (method == Method::GET || head) =>
        {
            if let Ok(record_id) = id.parse::<i64>() {
                return upload::start(
                    prefix,
                    segment,
                    record_id,
                    Some(field),
                    uri.query(),
                    context,
                    content_type(accept),
                    head,
                )
                .await;
            }
        }
        ["entity", segment, id, field, "_upload"]
            if inflect::is_entity_segment(segment)
                && is_record_id(id)
                && !field.is_empty()
                && method == Method::PUT =>
        {
            if let Ok(record_id) = id.parse::<i64>() {
                return upload::transfer(
                    prefix,
                    segment,
                    record_id,
                    Some(field),
                    uri.query(),
                    &headers,
                    body,
                    context,
                    content_type(accept),
                )
                .await;
            }
        }
        ["entity", segment, id, field, "_upload"]
            if inflect::is_entity_segment(segment)
                && is_record_id(id)
                && !field.is_empty()
                && method == Method::POST =>
        {
            if let Ok(record_id) = id.parse::<i64>() {
                return upload::complete(
                    segment,
                    record_id,
                    Some(field),
                    &body,
                    context,
                    content_type(accept),
                )
                .await;
            }
        }
        ["entity", segment, id, field, "_upload", "multipart"]
            if inflect::is_entity_segment(segment)
                && is_record_id(id)
                && !field.is_empty()
                && (method == Method::GET || head) =>
        {
            return upload::multipart(content_type(accept), head).await;
        }
        ["entity", segment, id, field, "_upload", "multipart_abort"]
            if inflect::is_entity_segment(segment)
                && is_record_id(id)
                && !field.is_empty()
                && method == Method::POST =>
        {
            return upload::multipart_abort(&body, content_type(accept)).await;
        }
        ["entity", segment, "_search"]
            if inflect::is_entity_segment(segment) && method == Method::POST =>
        {
            let media = query_media(&headers, content_type(accept));
            return entity::search(context, read_request(segment), query, body, media).await;
        }
        ["entity", "_text_search"] if method == Method::POST => {
            let media = query_media(&headers, content_type(accept));
            return query::text_search(prefix, context, body, media, content_type(accept)).await;
        }
        ["entity", segment, "_summarize"]
            if inflect::is_entity_segment(segment) && method == Method::POST =>
        {
            let media = query_media(&headers, content_type(accept));
            return query::summarize(context, segment, body, media, content_type(accept)).await;
        }
        ["transcode", "attachment_metadata", id] if is_record_id(id) && method == Method::POST => {
            if let Ok(record_id) = id.parse::<i64>() {
                return upload::transcode_attachment_metadata(
                    record_id,
                    context,
                    content_type(accept),
                )
                .await;
            }
        }
        ["schema"] if method == Method::GET || head => {
            return schema::list_entities(prefix, uri.query(), context, content_type(accept), head)
                .await;
        }
        ["schema", segment] if !segment.is_empty() && (method == Method::GET || head) => {
            return schema::get_entity(
                prefix,
                segment,
                uri.query(),
                context,
                content_type(accept),
                head,
            )
            .await;
        }
        ["schema", segment, "fields"] if !segment.is_empty() && (method == Method::GET || head) => {
            return schema::list_fields(
                prefix,
                segment,
                uri.query(),
                context,
                content_type(accept),
                head,
            )
            .await;
        }
        ["schema", segment, "fields"] if !segment.is_empty() && method == Method::POST => {
            return schema::create_field(prefix, segment, context, &body, content_type(accept))
                .await;
        }
        ["schema", segment, "fields", field]
            if !segment.is_empty() && !field.is_empty() && (method == Method::GET || head) =>
        {
            return schema::get_field(
                prefix,
                segment,
                field,
                uri.query(),
                context,
                content_type(accept),
                head,
            )
            .await;
        }
        ["schema", segment, "fields", field]
            if !segment.is_empty() && !field.is_empty() && method == Method::PUT =>
        {
            return schema::update_field(
                prefix,
                segment,
                field,
                context,
                &body,
                content_type(accept),
            )
            .await;
        }
        ["schema", segment, "fields", field]
            if !segment.is_empty() && !field.is_empty() && method == Method::DELETE =>
        {
            return schema::delete_field(segment, field, context, content_type(accept)).await;
        }
        ["schema", segment, "fields", field]
            if !segment.is_empty() && !field.is_empty() && method == Method::POST =>
        {
            return schema::revive_field(
                segment,
                field,
                uri.query(),
                context,
                content_type(accept),
            )
            .await;
        }
        _ => {}
    }
    // The reference validates query parameters before this media check.
    if is_query(&method, route)
        && let Err(response) = query_media(&headers, content_type(accept))
    {
        return response;
    }
    if redirects_to_login(accept) {
        let response_type = if accept.is_some_and(|value| {
            value
                .split(',')
                .any(|media| matches!(media, "text/html" | "application/*" | "text/*"))
        }) {
            "text/html; charset=utf-8"
        } else {
            content_type(accept)
        };
        return (
            StatusCode::FOUND,
            [
                (header::LOCATION, "/user/login"),
                (header::CONTENT_TYPE, response_type),
            ],
        )
            .into_response();
    }
    error::not_found(content_type(accept), method == Method::HEAD)
}

/// A supported REST path split into the version prefix the client called and its route.
///
/// `/api/v1` and `/api/v1.1` behave the same, but the reference builds every
/// link with the prefix the client used, so the prefix is kept with the route.
/// `/api/v2` and other prefixes are not supported and only reach the generic
/// unknown-route responses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct RestPath<'a> {
    /// The called version prefix, either `/api/v1` or `/api/v1.1`.
    prefix: &'static str,
    /// The path below the prefix, without leading or trailing slashes.
    route: &'a str,
}

impl<'a> RestPath<'a> {
    /// Split a request path, accepting trailing slashes but no other version.
    fn parse(path: &'a str) -> Option<Self> {
        ["/api/v1.1", "/api/v1"].into_iter().find_map(|prefix| {
            let rest = path.strip_prefix(prefix)?;
            if !rest.is_empty() && !rest.starts_with('/') {
                return None;
            }
            Some(Self {
                prefix,
                route: rest.strip_prefix('/').unwrap_or(rest).trim_end_matches('/'),
            })
        })
    }
}

/// Build the request origin URL from a valid `Host` header.
fn request_origin(headers: &HeaderMap) -> Option<String> {
    headers
        .get(header::HOST)
        .and_then(|host| host.to_str().ok())
        .and_then(|host| host.parse::<axum::http::uri::Authority>().ok())
        .map(|authority| format!("http://{authority}"))
}

/// Run a shared engine operation for a REST caller and render any fault as a REST error.
#[allow(
    dead_code,
    reason = "REST data endpoints will call run_op in Phases 3-7"
)]
pub(super) async fn run_op<F>(
    context: crate::shotgun_api::OpContext,
    content_type: &'static str,
    head: bool,
    operation: F,
) -> Result<serde_json::Value, Response>
where
    F: FnOnce(
            &crate::shotgun_api::OpContext,
        ) -> Result<serde_json::Value, crate::shotgun_api::fault::OpError>
        + Send
        + 'static,
{
    let result = tokio::task::spawn_blocking(move || operation(&context)).await;
    match result {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(crate::shotgun_api::fault::OpError::Fault(fault))) => {
            Err(error::RestError::from(fault).render(content_type, head))
        }
        Ok(Err(crate::shotgun_api::fault::OpError::Internal(error))) => {
            eprintln!("REST operation internal error: {error}");
            let mut response = error::server_error(content_type);
            if head {
                *response.body_mut() = axum::body::Body::empty();
            }
            Err(response)
        }
        Err(error) => {
            eprintln!("REST operation task failed: {error}");
            let mut response = error::server_error(content_type);
            if head {
                *response.body_mut() = axum::body::Body::empty();
            }
            Err(response)
        }
    }
}

/// Identify create, batch, and update routes whose body uses ordinary JSON.
fn is_entity_write(method: &Method, route: &str) -> bool {
    let parts: Vec<_> = route.split('/').collect();
    match parts.as_slice() {
        ["entity", entity] => {
            *method == Method::POST && !entity.is_empty() && *entity != "_text_search"
        }
        ["entity", entity, id] => {
            *method == Method::PUT
                && !entity.is_empty()
                && !id.is_empty()
                && id.bytes().all(|byte| byte.is_ascii_digit())
        }
        _ => false,
    }
}

/// Match the query endpoints whose bodies are parsed after bearer authentication.
fn is_query(method: &Method, route: &str) -> bool {
    if *method != Method::POST {
        return false;
    }
    match route.split('/').collect::<Vec<_>>().as_slice() {
        ["entity", "_text_search"] => true,
        ["entity", entity, "_search" | "_summarize"] => !entity.is_empty(),
        _ => false,
    }
}

/// Parse query bodies and check their top-level shape before parameter or media checks.
fn validate_query_body(
    body: &[u8],
    parsed_early: bool,
    content_type: &'static str,
) -> Option<Response> {
    if body.is_empty() || (!parsed_early && body.iter().all(u8::is_ascii_whitespace)) {
        return Some(no_data_in_body(content_type));
    }
    if !parsed_early && let Some(response) = deferred_body_error(body, content_type) {
        return Some(response);
    }
    validate_json_hash_shape(body, content_type)
}

/// Return the api3 filter media type of a query request, or the reference's 415.
///
/// The type must match exactly: the reference rejects a `charset` parameter
/// and other letter cases here. Requests without a Content-Type header are
/// treated as array filters, because the reference capture does not cover them.
fn query_media(
    headers: &HeaderMap,
    content_type: &'static str,
) -> Result<search::FilterMedia, Response> {
    let Some(media_type) = headers.get(header::CONTENT_TYPE) else {
        return Ok(search::FilterMedia::Array);
    };
    match media_type.as_bytes() {
        b"application/vnd+shotgun.api3_array+json" => return Ok(search::FilterMedia::Array),
        b"application/vnd+shotgun.api3_hash+json" => return Ok(search::FilterMedia::Hash),
        _ => {}
    }
    let media_type = String::from_utf8_lossy(media_type.as_bytes());
    Err(
        error::RestError {
            status: StatusCode::UNSUPPORTED_MEDIA_TYPE,
            code: 103,
            title: format!("Unsupported Content-Type '{media_type}'"),
            source: json!({"content_type": "Content-Type must be one of: 'application/vnd+shotgun.api3_array+json', 'application/vnd+shotgun.api3_hash+json'."}),
            detail: serde_json::Value::Null,
            id: None,
            crud_error_uuid: false,
        }
        .render(content_type, false),
    )
}

/// Return the common empty request body fault.
fn no_data_in_body(content_type: &'static str) -> Response {
    error::RestError {
        status: StatusCode::BAD_REQUEST,
        code: 103,
        title: "No data in request body.".into(),
        source: json!({}),
        detail: serde_json::Value::Null,
        id: None,
        crud_error_uuid: false,
    }
    .render(content_type, false)
}

/// Render deferred JSON parser failures after authentication.
fn deferred_body_error(body: &[u8], content_type: &'static str) -> Option<Response> {
    let text = String::from_utf8_lossy(body);
    match crate::shotgun_api::json_text::body_parse_error(&text) {
        Some(crate::shotgun_api::json_text::RequestParseError::InvalidJson(detail)) => Some(
            error::RestError {
                status: StatusCode::BAD_REQUEST,
                code: 103,
                title: "Invalid JSON body".into(),
                source: json!({"body": detail}),
                detail: serde_json::Value::Null,
                id: None,
                crud_error_uuid: false,
            }
            .render(content_type, false),
        ),
        Some(crate::shotgun_api::json_text::RequestParseError::InvalidFloat) => {
            eprintln!("REST JSON body parsing failed: invalid float");
            Some(error::server_error(content_type))
        }
        None => None,
    }
}

/// Check write body presence and explicit media types after bearer authentication.
fn validate_entity_write_body(
    headers: &HeaderMap,
    body: &[u8],
    content_type: &'static str,
) -> Option<Response> {
    if body.is_empty()
        || (headers.get(header::CONTENT_TYPE).is_none() && body.iter().all(u8::is_ascii_whitespace))
    {
        return Some(no_data_in_body(content_type));
    }
    if let Some(media_type) = headers.get(header::CONTENT_TYPE)
        && media_type.as_bytes() != b"application/json"
    {
        let media_type = String::from_utf8_lossy(media_type.as_bytes());
        return Some(
            error::RestError {
                status: StatusCode::UNSUPPORTED_MEDIA_TYPE,
                code: 103,
                title: format!("Unsupported Content-Type '{media_type}'"),
                source: json!({"content_type": "Content-Type must be one of: 'application/json'."}),
                detail: serde_json::Value::Null,
                id: None,
                crud_error_uuid: false,
            }
            .render(content_type, false),
        );
    }
    if headers.get(header::CONTENT_TYPE).is_none()
        && let Some(response) = deferred_body_error(body, content_type)
    {
        return Some(response);
    }
    validate_json_hash_shape(body, content_type)
}

/// Reject valid JSON values that are not the hash expected by mutation and query routes.
fn validate_json_hash_shape(body: &[u8], content_type: &'static str) -> Option<Response> {
    let text = String::from_utf8_lossy(body);
    let text = text.trim_start();
    let kind = match text.as_bytes().first() {
        Some(b'{') => return None,
        Some(b'[') => "Array",
        Some(b'"') => "String",
        Some(b't') => "TrueClass",
        Some(b'f') => "FalseClass",
        Some(b'n') if !text.starts_with("nan") => "NilClass",
        Some(b'N' | b'I') => "Float",
        Some(b'n') => "Float",
        Some(b'-') if text.starts_with("-Infinity") => "Float",
        Some(b'-' | b'0'..=b'9') => {
            if text.contains(['.', 'e', 'E']) {
                "Float"
            } else {
                "Integer"
            }
        }
        _ => {
            eprintln!("REST JSON body parser accepted an unknown top-level value");
            return Some(StatusCode::INTERNAL_SERVER_ERROR.into_response());
        }
    };
    Some(
        error::RestError {
            status: StatusCode::BAD_REQUEST,
            code: 103,
            title: format!("Invalid JSON body. Expected Hash but received {kind}."),
            source: json!({}),
            detail: serde_json::Value::Null,
            id: None,
            crud_error_uuid: false,
        }
        .render(content_type, false),
    )
}

/// Return whether a path segment is a record ID: one or more ASCII digits.
///
/// Other segments, such as negative IDs, never match a record route.
fn is_record_id(segment: &str) -> bool {
    !segment.is_empty() && segment.bytes().all(|byte| byte.is_ascii_digit())
}

/// Match only reference routes that authenticate before validating their parameters.
fn requires_authentication(method: &Method, route: &str) -> bool {
    let parts: Vec<_> = route.split('/').collect();
    let read = *method == Method::GET || *method == Method::HEAD;
    let post = *method == Method::POST;
    let put = *method == Method::PUT;
    let delete = *method == Method::DELETE;
    let id = is_record_id;
    let name = |value: &str| !value.is_empty();
    let entity_name = |value: &str| inflect::is_entity_segment(value);
    match parts.as_slice() {
        ["entity", entity] if entity_name(entity) => read || post,
        ["entity", entity, "_search" | "_summarize"] if entity_name(entity) => post,
        ["entity", entity, record] if entity_name(entity) && id(record) => {
            read || post || put || delete
        }
        ["entity", entity, record, field] if entity_name(entity) && id(record) && name(field) => {
            read || (post
                && (*field == "_upload" || (*entity == "human_users" && *field == "follow")))
                || (put
                    && (*field == "unfollow"
                        || (*entity == "projects" && *field == "_update_last_accessed")))
        }
        ["entity", entity, record, "relationships", field]
            if entity_name(entity) && id(record) && name(field) =>
        {
            read
        }
        ["entity", entity, record, "_upload", "multipart"] if entity_name(entity) && id(record) => {
            read
        }
        ["entity", entity, record, "_upload", "multipart_abort"]
            if entity_name(entity) && id(record) =>
        {
            post
        }
        ["entity", entity, record, field, "_upload"]
            if entity_name(entity) && id(record) && name(field) =>
        {
            read || post
        }
        ["entity", entity, record, field, "_upload", "multipart"]
            if entity_name(entity) && id(record) && name(field) =>
        {
            read
        }
        [
            "entity",
            entity,
            record,
            field,
            "_upload",
            "multipart_abort",
        ] if entity_name(entity) && id(record) && name(field) => post,
        ["schema"] => read,
        ["schema", entity] if name(entity) => read,
        ["schema", "permission_groups", ..] => site::is_route(method, route),
        ["schema", entity, "fields"] if name(entity) => read || post,
        ["schema", entity, "fields", field] if name(entity) && name(field) => {
            read || post || put || delete
        }
        ["hierarchy", "_expand" | "_search"] => post,
        ["preferences"] => read,
        ["preferences", "update"] => put,
        ["schedule", "work_day_rules"] => read || put,
        ["license_info"] => read,
        ["webhook", ..] => webhooks::is_route(method, route),
        ["subscription_seat", "user_subscriptions"] => read || post,
        ["transcode", "attachment_metadata", record] if id(record) => post,
        ["exports", "page", page] if name(page) => read && export_format(page),
        ["exports", "page", page, layout] if name(page) && name(layout) => {
            read && export_format(layout)
        }
        _ => false,
    }
}

/// Match export extensions observed to pass format negotiation before auth.
fn export_format(segment: &str) -> bool {
    segment.rsplit_once('.').is_some_and(|(stem, format)| {
        !stem.is_empty()
            && matches!(
                format,
                "csv" | "html" | "json" | "pdf" | "png" | "txt" | "xml"
            )
    })
}

/// Normalize the media types and aliases observed in the reference site's registry.
fn canonical_media(media: &str) -> Option<&'static str> {
    Some(match media {
        "application/xhtml+xml" | "text/html" => "text/html",
        "text/xml" | "application/x-xml" | "application/xml" => "application/xml",
        "text/x-json" | "application/jsonrequest" | "application/json" => "application/json",
        "application/javascript" | "application/x-javascript" | "text/javascript" => {
            "text/javascript"
        }
        "text/yaml" | "application/x-yaml" => "application/x-yaml",
        "text/plain" => "text/plain",
        "text/css" => "text/css",
        "text/calendar" => "text/calendar",
        "text/csv" => "text/csv",
        "image/png" => "image/png",
        "image/jpeg" => "image/jpeg",
        "image/gif" => "image/gif",
        "image/bmp" => "image/bmp",
        "image/tiff" => "image/tiff",
        "video/mpeg" => "video/mpeg",
        "application/rss+xml" => "application/rss+xml",
        "application/atom+xml" => "application/atom+xml",
        "multipart/form-data" => "multipart/form-data",
        "application/x-www-form-urlencoded" => "application/x-www-form-urlencoded",
        "application/pdf" => "application/pdf",
        "application/zip" => "application/zip",
        "application/*" => "application/*",
        "text/*" => "text/*",
        "*/*" => "*/*",
        _ => return None,
    })
}

/// Discard unregistered media and non-quality parameters, then order by quality.
fn normalize_accept(accept: &str) -> String {
    let mut parts = Vec::new();
    for (index, part) in accept.split(',').enumerate() {
        let mut segments = part.trim().split(';');
        let Some(media) = canonical_media(segments.next().unwrap_or("").trim()) else {
            continue;
        };
        let quality = match segments.next().map(str::trim) {
            None => 1.0,
            Some(parameter) => {
                let Some(value) = parameter.strip_prefix("q=") else {
                    continue;
                };
                value
                    .parse::<f64>()
                    .ok()
                    .filter(|value| value.is_finite())
                    .unwrap_or(0.0)
            }
        };
        parts.push((media, quality, index));
    }
    parts.sort_by(|left, right| {
        right
            .1
            .total_cmp(&left.1)
            .then_with(|| left.2.cmp(&right.2))
    });
    parts
        .iter()
        .map(|(media, _, _)| *media)
        .collect::<Vec<_>>()
        .join(",")
}

/// Decide whether an unmatched route chooses the reference's login redirect.
fn redirects_to_login(accept: Option<&str>) -> bool {
    if let Some(accept) = accept {
        for media in accept.split(',').map(str::trim) {
            match media {
                "text/html" | "application/*" | "text/*" => return true,
                "application/json" | "application/xml" | "*/*" => return false,
                _ => {}
            }
        }
    }
    true
}

/// Return the reference's content type for an observed canonical media type.
fn media_content_type(media: &str) -> &'static str {
    match media {
        "application/json" | "*/*" => "application/json; charset=utf-8",
        "application/xml" | "application/*" | "text/*" => "application/xml; charset=utf-8",
        "text/plain" => "text/plain; charset=utf-8",
        "text/javascript" => "text/javascript; charset=utf-8",
        "text/css" => "text/css; charset=utf-8",
        "text/calendar" => "text/calendar; charset=utf-8",
        "text/csv" => "text/csv; charset=utf-8",
        "image/png" => "image/png; charset=utf-8",
        "image/jpeg" => "image/jpeg; charset=utf-8",
        "image/gif" => "image/gif; charset=utf-8",
        "image/bmp" => "image/bmp; charset=utf-8",
        "image/tiff" => "image/tiff; charset=utf-8",
        "video/mpeg" => "video/mpeg; charset=utf-8",
        "application/rss+xml" => "application/rss+xml; charset=utf-8",
        "application/atom+xml" => "application/atom+xml; charset=utf-8",
        "application/x-yaml" => "application/x-yaml; charset=utf-8",
        "multipart/form-data" => "multipart/form-data; charset=utf-8",
        "application/x-www-form-urlencoded" => "application/x-www-form-urlencoded; charset=utf-8",
        "application/pdf" => "application/pdf; charset=utf-8",
        "application/zip" => "application/zip; charset=utf-8",
        _ => "text/html; charset=utf-8",
    }
}

/// Choose the reference's JSON or XML response media type before other alternatives.
fn content_type(accept: Option<&str>) -> &'static str {
    if let Some(accept) = accept {
        for media in accept.split(',').map(str::trim) {
            if matches!(
                media,
                "application/json" | "application/xml" | "application/*" | "text/*" | "*/*"
            ) {
                return media_content_type(media);
            }
        }
    }
    media_content_type(
        accept
            .and_then(|value| value.split(',').next())
            .unwrap_or(""),
    )
}

/// Return an empty preflight response and echo a valid CORS origin.
fn options(headers: &HeaderMap) -> Response {
    let mut response = StatusCode::OK.into_response();
    if let (Some(origin), Some(_)) = (
        headers.get(header::ORIGIN),
        headers.get(header::ACCESS_CONTROL_REQUEST_METHOD),
    ) {
        let output = response.headers_mut();
        output.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, origin.clone());
        output.insert(
            header::ACCESS_CONTROL_ALLOW_CREDENTIALS,
            HeaderValue::from_static("true"),
        );
        output.insert(
            header::ACCESS_CONTROL_ALLOW_METHODS,
            HeaderValue::from_static("GET, POST, PUT, PATCH, DELETE"),
        );
        output.insert(
            header::ACCESS_CONTROL_MAX_AGE,
            HeaderValue::from_static("3600"),
        );
        output.insert(
            header::VARY,
            HeaderValue::from_static("Origin,Access-Control-Request-Method"),
        );
    }
    response
}

#[cfg(test)]
mod tests {
    //! Check the initial REST routes against captured protocol behavior.

    use axum::{body::Body, http::Request};
    use tower::ServiceExt;

    use super::*;
    use crate::{ServerOptions, database::Database, schema::Schema};

    /// Build the complete application so prefix forwarding and routes are exercised together.
    fn app() -> Router {
        crate::app(
            std::sync::Arc::new(std::sync::RwLock::new(Schema::default())),
            Database::file(std::path::PathBuf::from("unused.sqlite")),
            ServerOptions::default(),
        )
    }

    /// Check both REST versions and site-prefixed access to the info endpoint.
    #[tokio::test]
    async fn info_is_available_without_authentication() {
        for path in ["/api/v1", "/api/v1.1/", "/site/api/v1.1/"] {
            let request = Request::builder()
                .uri(path)
                .header(header::ACCEPT, "application/json")
                .body(Body::empty())
                .unwrap();
            let response = app().oneshot(request).await.unwrap();
            assert_eq!(response.status(), StatusCode::OK, "{path}");
            assert_eq!(
                response.headers()[header::CONTENT_TYPE],
                "application/json; charset=utf-8"
            );
            let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            let data: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(data["data"]["api_version"], "1.1");
            assert_eq!(data["data"]["site_name"], "fake-sg");
            assert_eq!(data["data"].as_object().unwrap().len(), 12);
        }
    }

    /// Preserve generic unknown-route faults, HTML redirects, and unsupported media errors.
    #[tokio::test]
    async fn unknown_paths_negotiate_reference_faults() {
        for path in [
            "/api/v1/missing",
            "/api/v1.1/missing",
            "/api/v2/missing",
            "/site/api/v1/missing",
        ] {
            let request = Request::builder()
                .uri(path)
                .header(header::ACCEPT, "application/json")
                .body(Body::empty())
                .unwrap();
            let response = app().oneshot(request).await.unwrap();
            assert_eq!(response.status(), StatusCode::NOT_FOUND, "{path}");
            let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            let error = &body["errors"][0];
            let id = error["id"].as_str().unwrap();
            assert_eq!(id.len(), 32);
            assert!(id.bytes().all(|byte| byte.is_ascii_hexdigit()));
            assert_eq!(error["code"], 103);
            assert_eq!(error["title"], "Not Found");
            assert_eq!(error["source"], serde_json::Value::Null);
        }
        let response = app()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/missing")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::FOUND);
        assert_eq!(response.headers()[header::LOCATION], "/user/login");
        for accept in [
            "application/vnd+shotgun.api3_hash+json",
            "application/vnd+shotgun.api3_array+json",
        ] {
            let response = app()
                .oneshot(
                    Request::builder()
                        .uri("/api/v1/missing")
                        .header(header::ACCEPT, accept)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::NOT_ACCEPTABLE);
        }
        let response = app()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/missing")
                    .header(
                        header::ACCEPT,
                        "application/vnd+shotgun.api3_hash+json,application/json",
                    )
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        let response = app()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/missing")
                    .header(
                        header::ACCEPT,
                        "application/vnd+shotgun.api3_array+json,text/html",
                    )
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::FOUND);
        let response = app()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/missing")
                    .header(header::ACCEPT, "")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::FOUND);
    }

    /// Honor observed Accept weights and reject media parameters before routing.
    #[tokio::test]
    async fn accept_weights_and_parameters_follow_reference() {
        for (accept, info_status, info_type, missing_status, missing_type) in [
            (
                "application/xml,application/json",
                200,
                "application/xml; charset=utf-8",
                404,
                "application/xml; charset=utf-8",
            ),
            (
                "application/json;q=0.1,application/xml;q=0.9",
                200,
                "application/xml; charset=utf-8",
                404,
                "application/xml; charset=utf-8",
            ),
            (
                "text/html;q=0.9,application/json;q=0.1",
                200,
                "application/json; charset=utf-8",
                302,
                "text/html; charset=utf-8",
            ),
            (
                "text/html;q=0.1,application/json;q=0.9",
                200,
                "application/json; charset=utf-8",
                404,
                "application/json; charset=utf-8",
            ),
            (
                "application/json; charset=utf-8",
                406,
                "text/html; charset=utf-8",
                406,
                "text/html; charset=utf-8",
            ),
            (
                "application/json; charset=utf-8, text/html",
                200,
                "text/html; charset=utf-8",
                302,
                "text/html; charset=utf-8",
            ),
            (
                "application/json;q=0.5; charset=utf-8",
                200,
                "application/json; charset=utf-8",
                404,
                "application/json; charset=utf-8",
            ),
            (
                "text/plain,application/json",
                200,
                "application/json; charset=utf-8",
                404,
                "application/json; charset=utf-8",
            ),
            (
                "text/plain",
                200,
                "text/plain; charset=utf-8",
                302,
                "text/plain; charset=utf-8",
            ),
            (
                "application/*",
                200,
                "application/xml; charset=utf-8",
                302,
                "text/html; charset=utf-8",
            ),
            (
                "foo/bar",
                406,
                "text/html; charset=utf-8",
                406,
                "text/html; charset=utf-8",
            ),
            (
                "foo/bar,text/x-json",
                200,
                "application/json; charset=utf-8",
                404,
                "application/json; charset=utf-8",
            ),
            (
                "text/xml",
                200,
                "application/xml; charset=utf-8",
                404,
                "application/xml; charset=utf-8",
            ),
            (
                "text/plain,text/html",
                200,
                "text/plain; charset=utf-8",
                302,
                "text/html; charset=utf-8",
            ),
            (
                "text/csv,application/pdf",
                200,
                "text/csv; charset=utf-8",
                302,
                "text/csv; charset=utf-8",
            ),
            (
                "application/json;q=wat,text/html;q=0.5",
                200,
                "application/json; charset=utf-8",
                302,
                "text/html; charset=utf-8",
            ),
            (
                " ",
                200,
                "text/html; charset=utf-8",
                302,
                "text/html; charset=utf-8",
            ),
        ] {
            for (path, status, response_type) in [
                ("/api/v1.1", info_status, info_type),
                ("/api/v1.1/missing", missing_status, missing_type),
            ] {
                let response = app()
                    .oneshot(
                        Request::builder()
                            .uri(path)
                            .header(header::ACCEPT, accept)
                            .body(Body::empty())
                            .unwrap(),
                    )
                    .await
                    .unwrap();
                assert_eq!(response.status(), status, "{path}: {accept}");
                assert_eq!(
                    response.headers()[header::CONTENT_TYPE],
                    response_type,
                    "{path}: {accept}"
                );
            }
        }
    }

    /// Keep HEAD bodies empty and return the observed CORS preflight headers.
    #[tokio::test]
    async fn head_and_preflight_have_empty_bodies() {
        for path in ["/api/v1", "/api/v1/missing"] {
            let request = Request::builder()
                .method(Method::HEAD)
                .uri(path)
                .header(header::ACCEPT, "application/json")
                .body(Body::empty())
                .unwrap();
            let response = app().oneshot(request).await.unwrap();
            assert_eq!(
                response.status(),
                if path.ends_with("missing") {
                    StatusCode::NOT_FOUND
                } else {
                    StatusCode::OK
                }
            );
            assert!(
                axum::body::to_bytes(response.into_body(), usize::MAX)
                    .await
                    .unwrap()
                    .is_empty()
            );
        }
        let request = Request::builder()
            .method(Method::OPTIONS)
            .uri("/api/v1.1/entity/assets")
            .header(header::ORIGIN, "https://example.invalid")
            .header(header::ACCESS_CONTROL_REQUEST_METHOD, "GET")
            .body(Body::empty())
            .unwrap();
        let response = app().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN],
            "https://example.invalid"
        );
        assert_eq!(
            response.headers()[header::ACCESS_CONTROL_ALLOW_CREDENTIALS],
            "true"
        );
        assert_eq!(
            response.headers()[header::ACCESS_CONTROL_ALLOW_METHODS],
            "GET, POST, PUT, PATCH, DELETE"
        );
        assert!(!response.headers().contains_key(header::CONTENT_TYPE));
        assert!(
            axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap()
                .is_empty()
        );
    }

    /// Enforce ordinary write media types only after checking bearer credentials.
    #[tokio::test]
    async fn entity_writes_validate_body_and_media_type() {
        assert!(validate_entity_write_body(&HeaderMap::new(), b"{}", "application/json").is_none());
        let mut headers = HeaderMap::new();
        headers.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        );
        assert!(validate_entity_write_body(&headers, b"{}", "application/json").is_none());
        assert!(!is_entity_write(&Method::POST, "entity/_text_search"));
        assert!(!is_entity_write(&Method::POST, "entity/assets/42"));
        let file = tempfile::NamedTempFile::new().unwrap();
        rusqlite::Connection::open(file.path()).unwrap();
        let app = crate::app(
            std::sync::Arc::new(std::sync::RwLock::new(Schema::default())),
            Database::file(file.path().to_owned()),
            ServerOptions::default(),
        );
        let token_response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/v1/auth/access_token")
                    .header(header::HOST, "example.test")
                    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .body(Body::from(
                        "grant_type=password&username=user&password=test",
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        let bytes = axum::body::to_bytes(token_response.into_body(), usize::MAX)
            .await
            .unwrap();
        let token: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        let bearer = format!("Bearer {}", token["access_token"].as_str().unwrap());
        for path in [
            "/api/v1/entity/assets/_search",
            "/api/v1.1/entity/assets/_summarize/",
            "/api/v1/entity/_text_search",
        ] {
            for (media, body, authorized, title, source) in [
                (
                    "text/plain",
                    "{",
                    false,
                    "Unauthorized",
                    serde_json::Value::Null,
                ),
                (
                    "text/plain",
                    " ",
                    true,
                    "No data in request body.",
                    json!({}),
                ),
                (
                    "text/plain",
                    "{",
                    true,
                    "Invalid JSON body",
                    json!({"body": "unexpected character (after ) at line 1, column 1 in '{"}),
                ),
                (
                    "application/vnd+shotgun.api3_array+json",
                    "[]",
                    true,
                    "Invalid JSON body. Expected Hash but received Array.",
                    json!({}),
                ),
                (
                    "application/json",
                    "null",
                    true,
                    "Invalid JSON body. Expected Hash but received NilClass.",
                    json!({}),
                ),
            ] {
                let mut request = Request::builder()
                    .method(Method::POST)
                    .uri(path)
                    .header(header::ACCEPT, "application/json")
                    .header(header::CONTENT_TYPE, media);
                if authorized {
                    request = request.header(header::AUTHORIZATION, &bearer);
                }
                let response = app
                    .clone()
                    .oneshot(request.body(Body::from(body)).unwrap())
                    .await
                    .unwrap();
                assert_eq!(
                    response.status(),
                    if authorized {
                        StatusCode::BAD_REQUEST
                    } else {
                        StatusCode::UNAUTHORIZED
                    },
                    "{path}: {media} {body}"
                );
                let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
                    .await
                    .unwrap();
                let result: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
                assert_eq!(result["errors"][0]["title"], title, "{path}");
                assert_eq!(result["errors"][0]["source"], source, "{path}");
            }
        }
        for (method, path) in [
            ("POST", "/api/v1/entity/assets"),
            ("POST", "/api/v1.1/entity/_batch/"),
            ("PUT", "/api/v1/entity/assets/42"),
        ] {
            for (media, body, authorized, status, title) in [
                (
                    "text/plain",
                    "{}",
                    false,
                    StatusCode::UNAUTHORIZED,
                    "Unauthorized",
                ),
                (
                    "text/plain",
                    "",
                    true,
                    StatusCode::BAD_REQUEST,
                    "No data in request body.",
                ),
                (
                    "text/plain",
                    "{}",
                    true,
                    StatusCode::UNSUPPORTED_MEDIA_TYPE,
                    "Unsupported Content-Type 'text/plain'",
                ),
                (
                    "application/json; charset=utf-8",
                    "{}",
                    true,
                    StatusCode::UNSUPPORTED_MEDIA_TYPE,
                    "Unsupported Content-Type 'application/json; charset=utf-8'",
                ),
                (
                    "application/json",
                    "[]",
                    false,
                    StatusCode::UNAUTHORIZED,
                    "Unauthorized",
                ),
                (
                    "application/json",
                    "[]",
                    true,
                    StatusCode::BAD_REQUEST,
                    "Invalid JSON body. Expected Hash but received Array.",
                ),
                (
                    "application/json",
                    "null",
                    true,
                    StatusCode::BAD_REQUEST,
                    "Invalid JSON body. Expected Hash but received NilClass.",
                ),
                (
                    "application/json",
                    "false",
                    true,
                    StatusCode::BAD_REQUEST,
                    "Invalid JSON body. Expected Hash but received FalseClass.",
                ),
                (
                    "application/json",
                    "NaN",
                    true,
                    StatusCode::BAD_REQUEST,
                    "Invalid JSON body. Expected Hash but received Float.",
                ),
                (
                    "application/json",
                    "-",
                    true,
                    StatusCode::BAD_REQUEST,
                    "Invalid JSON body. Expected Hash but received Integer.",
                ),
                (
                    "application/json",
                    "1e2",
                    true,
                    StatusCode::BAD_REQUEST,
                    "Invalid JSON body. Expected Hash but received Float.",
                ),
            ] {
                let mut request = Request::builder()
                    .method(method)
                    .uri(path)
                    .header(header::ACCEPT, "application/json")
                    .header(header::CONTENT_TYPE, media);
                if authorized {
                    request = request.header(header::AUTHORIZATION, &bearer);
                }
                let response = app
                    .clone()
                    .oneshot(request.body(Body::from(body)).unwrap())
                    .await
                    .unwrap();
                assert_eq!(response.status(), status, "{method} {path}");
                let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
                    .await
                    .unwrap();
                let result: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
                assert_eq!(result["errors"][0]["title"], title);
                if status == StatusCode::UNSUPPORTED_MEDIA_TYPE {
                    assert_eq!(
                        result["errors"][0]["source"],
                        json!({"content_type": "Content-Type must be one of: 'application/json'."})
                    );
                }
            }
        }
        for (body, title, source) in [
            (" ", "No data in request body.", json!({})),
            (
                "[]",
                "Invalid JSON body. Expected Hash but received Array.",
                json!({}),
            ),
            (
                "NaN",
                "Invalid JSON body. Expected Hash but received Float.",
                json!({}),
            ),
            (
                "{",
                "Invalid JSON body",
                json!({"body": "unexpected character (after ) at line 1, column 1 in '{"}),
            ),
            (
                "not json",
                "Invalid JSON body",
                json!({"body": "not a number or other value (after ) at line 1, column 1 in 'not json"}),
            ),
            (
                "NaN junk",
                "Invalid JSON body",
                json!({"body": "unexpected character (after ) at line 1, column 5 in 'NaN junk"}),
            ),
            (
                "-x",
                "Invalid JSON body",
                json!({"body": "unexpected character (after ) at line 1, column 2 in '-x"}),
            ),
            (
                "{\"a\":NaN,\"b\":}",
                "Invalid JSON body",
                json!({"body": "expected hash value, not a hash close (after b) at line 1, column 14 in '{\"a\":NaN,\"b\":}"}),
            ),
        ] {
            let response = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method(Method::POST)
                        .uri("/api/v1/entity/assets")
                        .header(header::ACCEPT, "application/json")
                        .header(header::AUTHORIZATION, &bearer)
                        .body(Body::from(body))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::BAD_REQUEST);
            let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            let result: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(result["errors"][0]["title"], title);
            assert_eq!(result["errors"][0]["source"], source);
            assert!(result["errors"][0]["id"].is_string());
        }
        let response = app
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/v1/entity/assets")
                    .header(header::ACCEPT, "application/json")
                    .header(header::AUTHORIZATION, &bearer)
                    .body(Body::from("[1e]"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let result: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(result["errors"][0]["title"], "Shotgun Server Error");
        assert_eq!(result["errors"][0]["code"], 100);
    }

    /// Keep the called version prefix and reject other versions and lookalike prefixes.
    #[test]
    fn rest_paths_keep_the_called_prefix() {
        for (path, expected) in [
            ("/api/v1", Some(("/api/v1", ""))),
            ("/api/v1/", Some(("/api/v1", ""))),
            ("/api/v1.1", Some(("/api/v1.1", ""))),
            (
                "/api/v1.1/entity/assets/",
                Some(("/api/v1.1", "entity/assets")),
            ),
            (
                "/api/v1/entity/assets/1",
                Some(("/api/v1", "entity/assets/1")),
            ),
            ("/api/v1//entity", Some(("/api/v1", "/entity"))),
            ("/api/v2/entity/assets", None),
            ("/api/v10/entity/assets", None),
            ("/api/v1.1x", None),
            ("/entity/assets", None),
        ] {
            assert_eq!(
                RestPath::parse(path).map(|path| (path.prefix, path.route)),
                expected,
                "{path}"
            );
        }
    }

    /// Accept only the exact api3 filter media types on query endpoints.
    #[tokio::test]
    async fn queries_require_api3_media_types() {
        assert!(query_media(&HeaderMap::new(), "application/json").is_ok());
        for (media, accepted) in [
            ("application/vnd+shotgun.api3_array+json", true),
            ("application/vnd+shotgun.api3_hash+json", true),
            (
                "application/vnd+shotgun.api3_array+json; charset=utf-8",
                false,
            ),
            ("application/json", false),
            ("text/plain", false),
        ] {
            let mut headers = HeaderMap::new();
            headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(media));
            let response = query_media(&headers, "application/json; charset=utf-8");
            assert_eq!(response.is_ok(), accepted, "{media}");
            let Err(response) = response else {
                continue;
            };
            assert_eq!(response.status(), StatusCode::UNSUPPORTED_MEDIA_TYPE);
            let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(
                body["errors"][0]["title"],
                format!("Unsupported Content-Type '{media}'")
            );
            assert_eq!(body["errors"][0]["code"], 103);
        }
    }

    /// Check malformed application/json is rejected before routing, auth, and negotiation.
    #[tokio::test]
    async fn malformed_json_is_rejected_before_routing() {
        for (path, method, body, expected) in [
            (
                "/api/v1/entity/assets",
                "POST",
                "{",
                "Hash/Object not terminated (after ) at line 1, column 1 ",
            ),
            (
                "/api/v1/unknown",
                "POST",
                "{\"a\":}",
                "expected hash value, not a hash close (after a) at line 1, column 6 ",
            ),
            (
                "/api/v1/entity/assets",
                "OPTIONS",
                "[1,",
                "Array not terminated (after [1]) at line 1, column 3 ",
            ),
            (
                "/api/v1/unknown",
                "GET",
                "not json",
                "Empty input (after ) at line 1, column 2 ",
            ),
            (
                "/api/v1/unknown",
                "POST",
                "\n",
                "Empty input (after ) at line 2, column 1 ",
            ),
            (
                "/api/v1/unknown",
                "POST",
                "{\"a\":x}",
                "unexpected character 'x' [0x78] (after a) at line 1, column 6 ",
            ),
            (
                "/api/v1/unknown",
                "POST",
                "{\"a\":not}",
                "invalid token (after a) at line 1, column 7 ",
            ),
            (
                "/api/v1/unknown",
                "POST",
                "{\"x\":NaNx}",
                "unexpected character 'x' [0x78] (after ) at line 1, column 9 ",
            ),
            (
                "/api/v1/unknown",
                "POST",
                "[nan,]",
                "expected array element, not an array close (after ) at line 1, column 6 ",
            ),
            (
                "/api/v1/entity/assets",
                "POST",
                "-x",
                "unexpected character 'x' [0x78] (after ) at line 0, column 2 ",
            ),
            (
                "/api/v1/entity/assets",
                "POST",
                "NaN junk",
                "unexpected character 'j' [0x6a] (after ) at line 1, column 5 ",
            ),
            (
                "/api/v1/entity/assets",
                "POST",
                "{\"a\":NaN,\"b\":}",
                "expected hash value, not a hash close (after b) at line 1, column 14 ",
            ),
        ] {
            let response = app()
                .oneshot(
                    Request::builder()
                        .method(method)
                        .uri(path)
                        .header(header::CONTENT_TYPE, "application/json; charset=utf-8")
                        .header(header::ACCEPT, "application/vnd+shotgun.api3_hash+json")
                        .body(Body::from(body))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::BAD_REQUEST);
            assert_eq!(response.headers()[header::CONTENT_TYPE], "application/json");
            let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            let result: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(result["errors"][0]["id"], serde_json::Value::Null);
            assert_eq!(result["errors"][0]["source"]["body"], expected);
        }
    }

    /// Leave empty and valid JSON bodies to route-specific authentication and handling.
    #[tokio::test]
    async fn valid_and_empty_json_skip_middleware_fault() {
        for body in [
            "",
            "{}",
            "[1]",
            "{\"nested\":[true,null,\"x\"]}",
            "{\"value\":NaN}",
            "[nan,1]",
            "-Infinity",
            "[-,1]",
            "{\"a\":-}",
        ] {
            let response = app()
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri("/api/v1/unknown")
                        .header(header::CONTENT_TYPE, "application/json")
                        .header(header::ACCEPT, "application/json")
                        .body(Body::from(body))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::NOT_FOUND, "{body}");
        }
    }

    /// Authenticate recognized routes but leave unsupported methods and paths as 404s.
    #[tokio::test]
    async fn recognized_routes_authenticate_before_validation() {
        for (method, path) in [
            ("POST", "/api/v1/entity/assets"),
            ("PUT", "/api/v1/entity/assets/1"),
            ("POST", "/api/v1/entity/assets/_search"),
            ("POST", "/api/v1/entity/_batch"),
            ("GET", "/api/v1/entity/assets/1/relationships/project"),
            ("GET", "/api/v1/entity/assets/1/image"),
            ("POST", "/api/v1/entity/human_users/1/follow"),
            ("GET", "/api/v1/entity/assets/1/image/_upload/multipart"),
            ("GET", "/api/v1/schema"),
            ("POST", "/api/v1/schema/assets/fields"),
            ("PUT", "/api/v1/preferences/update"),
            ("GET", "/api/v1/schedule/work_day_rules"),
            ("POST", "/api/v1/hierarchy/_search"),
            ("GET", "/api/v1/exports/page/1.csv"),
        ] {
            let response = app()
                .oneshot(
                    Request::builder()
                        .method(method)
                        .uri(path)
                        .header(header::ACCEPT, "application/json")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(
                response.status(),
                StatusCode::UNAUTHORIZED,
                "{method} {path}"
            );
        }
        for (method, path) in [
            ("PATCH", "/api/v1/entity/assets/1"),
            ("POST", "/api/v1/entity/assets/nope"),
            ("POST", "/api/v1/entity/assets/1/follow"),
            ("PUT", "/api/v1/entity/assets/1/_update_last_accessed"),
            ("GET", "/api/v1/entity/assets/1/image/unknown"),
            ("GET", "/api/v1/schema/assets/unknown"),
            ("GET", "/api/v1/unknown"),
        ] {
            let response = app()
                .oneshot(
                    Request::builder()
                        .method(method)
                        .uri(path)
                        .header(header::ACCEPT, "application/json")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::NOT_FOUND, "{method} {path}");
        }
    }

    /// Build a minimal field definition for permission integration tests.
    fn test_field(data_type: &str, storage: crate::schema::FieldStorage) -> crate::schema::Field {
        crate::schema::Field {
            display_column_id: None,
            data_type: crate::schema::FieldType::new(data_type, crate::schema::Metadata::default())
                .unwrap(),
            display_name: None,
            description: None,
            storage,
        }
    }

    /// Route authenticated REST operations through the same per-caller permission checks as RPC.
    #[tokio::test]
    async fn rest_operations_enforce_caller_permissions() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let mut connection = rusqlite::Connection::open(file.path()).unwrap();
        connection
            .execute_batch(
                "CREATE TABLE \"PermissionRuleSet\" (id INTEGER PRIMARY KEY, code TEXT, entity_type TEXT);
                 CREATE TABLE \"HumanUser\" (id INTEGER PRIMARY KEY, login TEXT, sg_status_list TEXT, permission_rule_set_type TEXT, permission_rule_set_id INTEGER);
                 CREATE TABLE \"ApiUser\" (id INTEGER PRIMARY KEY, firstname TEXT, permission_rule_set_type TEXT, permission_rule_set_id INTEGER);
                 CREATE TABLE \"Project\" (id INTEGER PRIMARY KEY, name TEXT);
                 CREATE TABLE \"Asset\" (id INTEGER PRIMARY KEY, code TEXT);
                 INSERT INTO \"PermissionRuleSet\" VALUES (1, 'admin', 'HumanUser');
                 INSERT INTO \"PermissionRuleSet\" VALUES (2, 'artist', 'HumanUser');
                 INSERT INTO \"PermissionRuleSet\" VALUES (3, 'script', 'ApiUser');
                 INSERT INTO \"HumanUser\" VALUES (1, 'admin', 'act', 'PermissionRuleSet', 1);
                 INSERT INTO \"HumanUser\" VALUES (2, 'artist', 'act', 'PermissionRuleSet', 2);
                 INSERT INTO \"ApiUser\" VALUES (10, 'bot', 'PermissionRuleSet', 3);
                 INSERT INTO \"Project\" VALUES (100, 'Existing');
                 INSERT INTO \"Asset\" VALUES (200, 'Hero');",
            )
            .unwrap();
        let rule = |id: i64, allow: bool, p1: Option<&str>, p2: Option<&str>| {
            json!({
                "id": id, "allow": allow, "parameter_1": p1, "parameter_2": p2,
                "parameter_3": null, "parameter_4": null, "retrieve_value": null,
            })
        };
        let group = |rule_type: &str, params: &[&str], rules: Vec<serde_json::Value>| {
            json!({
                "rule_type": rule_type, "rule_type_name": rule_type,
                "parameter_names": params, "rules": rules,
            })
        };
        let admin_role = json!({
            "set_id": 1, "code": "admin", "display_name": "Admin", "description": null,
            "parent_set_id": null,
            "rule_groups": [
                group("see_entity", &["entity_type"], vec![rule(1, true, None, None)]),
                group("see_field", &["entity_type", "field_name"], vec![rule(2, true, None, None)]),
                group("create_entity", &["entity_type"], vec![rule(3, true, None, None)]),
                group("sudo", &[], vec![rule(4, true, None, None)]),
            ],
        });
        let artist_role = json!({
            "set_id": 2, "code": "artist", "display_name": "Artist", "description": null,
            "parent_set_id": null,
            "rule_groups": [
                group("see_entity", &["entity_type"], vec![
                    rule(10, false, Some("Asset"), None),
                    rule(11, true, None, None),
                ]),
                group("see_field", &["entity_type", "field_name"], vec![rule(12, true, None, None)]),
                group("create_entity", &["entity_type"], vec![
                    rule(13, false, Some("Project"), None),
                    rule(14, true, None, None),
                ]),
            ],
        });
        let script_role = json!({
            "set_id": 3, "code": "script", "display_name": "Script", "description": null,
            "parent_set_id": null,
            "rule_groups": [
                group("see_entity", &["entity_type"], vec![
                    rule(20, false, Some("Asset"), None),
                    rule(21, true, None, None),
                ]),
                group("see_field", &["entity_type", "field_name"], vec![rule(22, true, None, None)]),
                group("create_entity", &["entity_type"], vec![
                    rule(23, false, Some("Project"), None),
                ]),
            ],
        });
        let human_catalog = json!({
            "permission_rule_sets": {"admin": admin_role, "artist": artist_role},
            "reset_to_default": [],
        });
        let api_catalog = json!({
            "permission_rule_sets": {"script": script_role},
            "reset_to_default": [],
        });
        let transaction = connection.transaction().unwrap();
        crate::permissions::store(
            &transaction,
            &[("HumanUser", human_catalog), ("ApiUser", api_catalog)],
        )
        .unwrap();
        transaction.commit().unwrap();
        drop(connection);

        let mut schema = Schema::default();
        for (entity_name, fields) in [
            (
                "HumanUser",
                vec![
                    (
                        "id",
                        "number",
                        crate::schema::FieldStorage::Scalar("id".into()),
                    ),
                    (
                        "login",
                        "text",
                        crate::schema::FieldStorage::Scalar("login".into()),
                    ),
                    (
                        "sg_status_list",
                        "status_list",
                        crate::schema::FieldStorage::Scalar("sg_status_list".into()),
                    ),
                    (
                        "permission_rule_set",
                        "entity",
                        crate::schema::FieldStorage::EntityRef {
                            type_column: "permission_rule_set_type".into(),
                            id_column: "permission_rule_set_id".into(),
                        },
                    ),
                ],
            ),
            (
                "ApiUser",
                vec![
                    (
                        "id",
                        "number",
                        crate::schema::FieldStorage::Scalar("id".into()),
                    ),
                    (
                        "firstname",
                        "text",
                        crate::schema::FieldStorage::Scalar("firstname".into()),
                    ),
                    (
                        "permission_rule_set",
                        "entity",
                        crate::schema::FieldStorage::EntityRef {
                            type_column: "permission_rule_set_type".into(),
                            id_column: "permission_rule_set_id".into(),
                        },
                    ),
                ],
            ),
            (
                "Project",
                vec![
                    (
                        "id",
                        "number",
                        crate::schema::FieldStorage::Scalar("id".into()),
                    ),
                    (
                        "name",
                        "text",
                        crate::schema::FieldStorage::Scalar("name".into()),
                    ),
                ],
            ),
            (
                "Asset",
                vec![
                    (
                        "id",
                        "number",
                        crate::schema::FieldStorage::Scalar("id".into()),
                    ),
                    (
                        "code",
                        "text",
                        crate::schema::FieldStorage::Scalar("code".into()),
                    ),
                ],
            ),
            (
                "PermissionRuleSet",
                vec![(
                    "id",
                    "number",
                    crate::schema::FieldStorage::Scalar("id".into()),
                )],
            ),
        ] {
            let mut entity = crate::schema::Entity {
                official_schema: Some(json!({"name": {"value": entity_name}})),
                ..Default::default()
            };
            for (name, data_type, storage) in fields {
                entity
                    .fields
                    .insert(name.to_owned(), test_field(data_type, storage));
            }
            schema.entities.insert(entity_name.to_owned(), entity);
        }
        let schema = std::sync::Arc::new(std::sync::RwLock::new(schema));
        let database = Database::file(file.path().to_owned());
        let app = crate::app(schema.clone(), database.clone(), ServerOptions::default());

        let issue_claim = |form: String| {
            let app = app.clone();
            let schema = schema.clone();
            let database = database.clone();
            async move {
                let response = app
                    .oneshot(
                        Request::builder()
                            .method(Method::POST)
                            .uri("/api/v1/auth/access_token")
                            .header(header::HOST, "example.test")
                            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                            .body(Body::from(form))
                            .unwrap(),
                    )
                    .await
                    .unwrap();
                assert_eq!(response.status(), StatusCode::OK);
                let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
                    .await
                    .unwrap();
                let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
                let mut headers = HeaderMap::new();
                headers.insert(
                    header::AUTHORIZATION,
                    HeaderValue::from_str(&format!(
                        "Bearer {}",
                        body["access_token"].as_str().unwrap()
                    ))
                    .unwrap(),
                );
                bearer::authenticate(
                    schema,
                    database,
                    false,
                    &headers,
                    "application/json; charset=utf-8",
                    false,
                )
                .await
                .unwrap()
            }
        };

        let admin_claim = issue_claim("grant_type=password&username=admin&password=x".into()).await;
        let artist_claim =
            issue_claim("grant_type=password&username=artist&password=x".into()).await;
        let sudo_claim = issue_claim(
            "grant_type=password&username=admin&password=x&scope=sudo_as_login%3Aartist".into(),
        )
        .await;
        let script_claim =
            issue_claim("grant_type=client_credentials&client_id=bot&client_secret=k".into()).await;

        let make_ctx = |claim| crate::shotgun_api::OpContext {
            schema: schema.clone(),
            database: database.clone(),
            claim: Some(claim),
            origin: Some("http://example.test".into()),
            options: ServerOptions::default(),
        };

        // Admin can read Asset and create Project.
        let read_assets = json!({
            "type": "Asset",
            "return_fields": ["id", "code"],
            "filters": {"logical_operator": "and", "conditions": []},
            "paging": {"entities_per_page": 50, "current_page": 1},
        });
        let admin_assets = run_op(
            make_ctx(admin_claim.clone()),
            "application/json; charset=utf-8",
            false,
            move |ctx| crate::shotgun_api::op_read(ctx, Some(&read_assets)),
        )
        .await
        .unwrap();
        assert_eq!(admin_assets["entities"].as_array().unwrap().len(), 1);
        let create_project = json!({
            "type": "Project",
            "fields": [{"field_name": "name", "value": "Admin Created"}]
        });
        let created = run_op(
            make_ctx(admin_claim),
            "application/json; charset=utf-8",
            false,
            move |ctx| {
                crate::shotgun_api::op_write(
                    ctx,
                    "create",
                    Some(&create_project),
                    None,
                    crate::shotgun_api::write::ValueRules::Rpc,
                )
            },
        )
        .await
        .unwrap();
        assert_eq!(created["name"], "Admin Created");

        // Artist, sudo-as-artist, and restricted script are denied Asset reads and Project creates.
        for claim in [artist_claim, sudo_claim, script_claim] {
            let read_projects = json!({
                "type": "Project",
                "return_fields": ["id", "name"],
                "filters": {"logical_operator": "and", "conditions": []},
                "paging": {"entities_per_page": 50, "current_page": 1},
            });
            let projects = run_op(
                make_ctx(claim.clone()),
                "application/json; charset=utf-8",
                false,
                move |ctx| crate::shotgun_api::op_read(ctx, Some(&read_projects)),
            )
            .await
            .unwrap();
            assert!(!projects["entities"].as_array().unwrap().is_empty());

            let read_assets = json!({
                "type": "Asset",
                "return_fields": ["id", "code"],
                "filters": {"logical_operator": "and", "conditions": []},
                "paging": {"entities_per_page": 50, "current_page": 1},
            });
            let denied_read = run_op(
                make_ctx(claim.clone()),
                "application/json; charset=utf-8",
                false,
                move |ctx| crate::shotgun_api::op_read(ctx, Some(&read_assets)),
            )
            .await
            .unwrap_err();
            assert_eq!(denied_read.status(), StatusCode::BAD_REQUEST);
            let bytes = axum::body::to_bytes(denied_read.into_body(), usize::MAX)
                .await
                .unwrap();
            let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            let err = &body["errors"][0];
            assert_eq!(err["code"], 104);
            assert_eq!(err["source"], serde_json::Value::Null);
            assert!(
                err["title"]
                    .as_str()
                    .unwrap()
                    .starts_with("Entity of type Asset can not be accessed by this user.")
            );

            let create_project = json!({
                "type": "Project",
                "fields": [{"field_name": "name", "value": "Denied"}]
            });
            let denied_create = run_op(
                make_ctx(claim),
                "application/json; charset=utf-8",
                false,
                move |ctx| {
                    crate::shotgun_api::op_write(
                        ctx,
                        "create",
                        Some(&create_project),
                        None,
                        crate::shotgun_api::write::ValueRules::Rpc,
                    )
                },
            )
            .await
            .unwrap_err();
            assert_eq!(denied_create.status(), StatusCode::BAD_REQUEST);
            let bytes = axum::body::to_bytes(denied_create.into_body(), usize::MAX)
                .await
                .unwrap();
            let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            let err = &body["errors"][0];
            assert_eq!(err["code"], 104);
            assert_eq!(err["source"], serde_json::Value::Null);
            assert!(
                err["title"]
                    .as_str()
                    .unwrap()
                    .starts_with("Entity of type Project cannot be created by this user.")
            );
        }
    }
}
