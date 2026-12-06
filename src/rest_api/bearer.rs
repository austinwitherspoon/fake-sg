//! Validate REST bearer access tokens and recover the caller identity.

use std::time::{SystemTime, UNIX_EPOCH};

use axum::{
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
};
use serde_json::{Value, json};

use crate::{database::Database, shotgun_api::identity::Claim};

use super::{error::RestError, jwt, secrets};

/// Render the reference's unauthorized fault, optionally with a token detail.
fn unauthorized(content_type: &'static str, detail: Option<&str>, head: bool) -> Response {
    RestError {
        status: StatusCode::UNAUTHORIZED,
        code: 102,
        title: "Unauthorized".into(),
        source: Value::Null,
        detail: json!(detail),
        id: None,
        crud_error_uuid: false,
    }
    .render(content_type, head)
}

/// Verify a bearer token without creating secrets or blocking an async worker.
pub(super) async fn authenticate(
    database: Database,
    headers: &HeaderMap,
    content_type: &'static str,
    head: bool,
) -> Result<Claim, Response> {
    let authorization = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok());
    let mut parts = authorization.unwrap_or("").split_whitespace();
    let scheme = parts.next();
    let token = parts.next();
    if !scheme.is_some_and(|scheme| scheme.eq_ignore_ascii_case("bearer")) || token.is_none() {
        return Err(unauthorized(content_type, None, head));
    }
    let token = token.expect("token was checked");
    if parts.next().is_some() {
        return Err(unauthorized(content_type, Some("Token invalid"), head));
    }
    let token = token.to_owned();
    let result = tokio::task::spawn_blocking(move || verify(&database, &token)).await;
    match result {
        Ok(Ok(claim)) => Ok(claim),
        Ok(Err(BearerError::Invalid(detail))) => Err(unauthorized(content_type, detail, head)),
        Ok(Err(BearerError::Internal(error))) => {
            eprintln!("REST bearer validation failed: {error}");
            Err(StatusCode::INTERNAL_SERVER_ERROR.into_response())
        }
        Err(error) => {
            eprintln!("REST bearer validation failed: {error}");
            Err(StatusCode::INTERNAL_SERVER_ERROR.into_response())
        }
    }
}

/// Separate invalid tokens from failures to read the signing key or system clock.
enum BearerError {
    Invalid(Option<&'static str>),
    Internal(Box<dyn std::error::Error + Send + Sync>),
}

/// Validate signature, audience, issuer, expiration, and private caller claims.
fn verify(database: &Database, token: &str) -> Result<Claim, BearerError> {
    let invalid =
        || BearerError::Invalid((token.matches('.').count() == 2).then_some("Token invalid"));
    let key = secrets::existing(database, secrets::JWT_KEY)
        .map_err(BearerError::Internal)?
        .ok_or_else(invalid)?;
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|error| BearerError::Internal(Box::new(error)))?;
    let now =
        i64::try_from(now.as_secs()).map_err(|error| BearerError::Internal(Box::new(error)))?;
    let claims = jwt::verify(&key, token, now).map_err(|error| match error {
        jwt::TokenError::Expired => BearerError::Invalid(Some("Token Expired")),
        jwt::TokenError::Invalid => invalid(),
    })?;
    let issuer = claims
        .get("iss")
        .and_then(Value::as_str)
        .ok_or_else(invalid)?;
    if claims.get("aud").and_then(Value::as_str) != Some(issuer) {
        return Err(invalid());
    }
    let name = claims
        .get("fake_sg_name")
        .and_then(Value::as_str)
        .ok_or_else(invalid)?;
    let kind = claims
        .pointer("/user/type")
        .and_then(Value::as_str)
        .ok_or_else(invalid)?;
    match (kind, claims.get("sudo_as_login").and_then(Value::as_str)) {
        ("HumanUser" | "ApiUser", Some(_)) | ("HumanUser", None) => {
            Ok(Claim::Human(name.to_owned()))
        }
        ("ApiUser", None) => Ok(Claim::Script(name.to_owned())),
        _ => Err(invalid()),
    }
}

#[cfg(test)]
mod tests {
    //! Verify authorization precedence and bearer token validation through the router.

    use axum::{body::Body, http::Request};
    use tower::ServiceExt;

    use super::*;

    /// Return the response to an entity request with an optional authorization header.
    async fn request(app: axum::Router, authorization: Option<&str>, method: &str) -> Response {
        let mut builder = Request::builder()
            .method(method)
            .uri("/api/v1/entity/assets/1")
            .header(header::HOST, "other.example.test")
            .header(header::ACCEPT, "application/json");
        if let Some(authorization) = authorization {
            builder = builder.header(header::AUTHORIZATION, authorization);
        }
        app.oneshot(builder.body(Body::empty()).unwrap())
            .await
            .unwrap()
    }

    /// Check rejected tokens, expiry details, valid lowercase schemes, and HEAD.
    #[tokio::test]
    async fn entity_requests_require_valid_access_tokens() {
        let file = tempfile::NamedTempFile::new().unwrap();
        rusqlite::Connection::open(file.path()).unwrap();
        let database = Database::file(file.path().to_owned());
        let app = crate::app(
            std::sync::Arc::new(std::sync::RwLock::new(crate::schema::Schema::default())),
            database.clone(),
            crate::ServerOptions::default(),
        );
        for authorization in [None, Some("Basic value"), Some("Bearer invalid")] {
            let response = request(app.clone(), authorization, "GET").await;
            assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
            let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            let body: Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(body["errors"][0]["detail"], Value::Null);
        }
        assert!(
            secrets::existing(&database, secrets::JWT_KEY)
                .unwrap()
                .is_none()
        );
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/auth/access_token")
                    .header(header::HOST, "example.test")
                    .header(header::ACCEPT, "application/json")
                    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .body(Body::from(
                        "grant_type=password&username=user&password=test",
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let tokens: Value = serde_json::from_slice(&body).unwrap();
        let issued = tokens["access_token"].as_str().unwrap();
        let response = request(app.clone(), Some(&format!("Bearer {issued}")), "GET").await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        let refresh = tokens["refresh_token"].as_str().unwrap();
        let response = request(app.clone(), Some(&format!("Bearer {refresh}")), "GET").await;
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        let key = secrets::secret(&database, secrets::JWT_KEY).unwrap();
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        let claims = json!({
            "iss": "http://example.test", "aud": "http://example.test", "exp": now + 60,
            "fake_sg_name": "user", "user": {"type": "HumanUser"}, "sudo_as_login": null,
        });
        let access = jwt::sign(&key, &claims).unwrap();
        let response = request(app.clone(), Some(&format!("bearer  {access}")), "GET").await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        let response = request(app.clone(), Some(&format!("Bearer {access} extra")), "GET").await;
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["errors"][0]["detail"], "Token invalid");
        let mut expired = claims.clone();
        expired["exp"] = json!(now - 1);
        let expired = jwt::sign(&key, &expired).unwrap();
        let response = request(app.clone(), Some(&format!("Bearer {expired}")), "GET").await;
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["errors"][0]["detail"], "Token Expired");
        let response = request(app, None, "HEAD").await;
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        assert!(
            axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap()
                .is_empty()
        );
    }
}
