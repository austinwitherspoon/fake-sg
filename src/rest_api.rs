//! REST API routing and protocol handling shared by both server entry points.

use axum::{
    Extension, Router,
    body::Bytes,
    http::{HeaderMap, HeaderValue, Method, StatusCode, Uri, header},
    response::{IntoResponse, Response},
    routing::any,
};
use serde_json::json;

mod bearer;
mod error;
mod jwt;
mod secrets;
mod token;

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
}

/// Handle the unauthenticated info route and unmatched REST paths.
async fn dispatch(
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    Extension(schema): Extension<crate::SharedSchema>,
    Extension(database): Extension<crate::database::Database>,
    Extension(server_options): Extension<crate::ServerOptions>,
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
    if accept.is_some_and(|value| value.contains("application/vnd+shotgun.api3_hash+json")) {
        return (
            StatusCode::NOT_ACCEPTABLE,
            [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
            " ",
        )
            .into_response();
    }
    if method == Method::POST
        && matches!(
            uri.path().trim_end_matches('/'),
            "/api/v1/auth/access_token" | "/api/v1.1/auth/access_token"
        )
    {
        return token::grant(schema, database, server_options, &headers, &body).await;
    }
    let info = matches!(
        uri.path(),
        "/api/v1" | "/api/v1/" | "/api/v1.1" | "/api/v1.1/"
    );
    if info && (method == Method::GET || method == Method::HEAD) {
        let body = json!({
            "data": {
                "shotgun_version": "fake-sg",
                "api_version": "1.1",
                "shotgun_version_number": "8.87.0.0",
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
    let path = uri.path().trim_end_matches('/');
    let path = path
        .strip_prefix("/api/v1.1/entity/")
        .or_else(|| path.strip_prefix("/api/v1/entity/"));
    if (method == Method::GET || method == Method::HEAD)
        && path.is_some_and(|path| {
            let parts: Vec<_> = path.split('/').collect();
            matches!(parts.as_slice(), [name] if !name.is_empty())
                || matches!(parts.as_slice(), [name, id] if !name.is_empty() && !id.is_empty() && id.bytes().all(|byte| byte.is_ascii_digit()))
        })
        && let Err(response) = bearer::authenticate(
            database,
            &headers,
            content_type(accept),
            method == Method::HEAD,
        ).await
    {
        return response;
    }
    if accept.is_none_or(|value| value.trim_start().starts_with("text/html")) {
        return (
            StatusCode::FOUND,
            [
                (header::LOCATION, "/user/login"),
                (header::CONTENT_TYPE, "text/html; charset=utf-8"),
            ],
        )
            .into_response();
    }
    error::not_found(content_type(accept), method == Method::HEAD)
}

/// Choose the reference's JSON or HTML response media type for common accepts.
fn content_type(accept: Option<&str>) -> &'static str {
    match accept {
        None => "text/html; charset=utf-8",
        Some(value) if value.contains("application/json") || value.contains("*/*") => {
            "application/json; charset=utf-8"
        }
        Some(value) if value.contains("application/xml") => "application/xml; charset=utf-8",
        _ => "text/html; charset=utf-8",
    }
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
        let response = app()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/missing")
                    .header(header::ACCEPT, "application/vnd+shotgun.api3_hash+json")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_ACCEPTABLE);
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
        for body in ["", "{}", "[1]", "{\"nested\":[true,null,\"x\"]}"] {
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
}
