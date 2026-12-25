//! Validate REST bearer access tokens and recover the caller identity.

use std::time::{SystemTime, UNIX_EPOCH};

use axum::{
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
};
use serde_json::{Value, json};

use crate::{
    SharedSchema,
    database::Database,
    shotgun_api::identity::{self, AccountStatus, Claim, SignedIn},
};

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
    schema: SharedSchema,
    database: Database,
    authentication: bool,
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
    let result =
        tokio::task::spawn_blocking(move || verify(&schema, &database, authentication, &token))
            .await;
    match result {
        Ok(Ok(claim)) => Ok(claim),
        Ok(Err(BearerError::Invalid(detail))) => {
            Err(unauthorized(content_type, detail.as_deref(), head))
        }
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
    Invalid(Option<String>),
    Internal(Box<dyn std::error::Error + Send + Sync>),
}

/// Validate signature, audience, issuer, expiration, account status, and caller claims.
fn verify(
    schema: &SharedSchema,
    database: &Database,
    authentication: bool,
    token: &str,
) -> Result<Claim, BearerError> {
    let invalid = || {
        BearerError::Invalid((token.matches('.').count() == 2).then(|| "Token invalid".to_owned()))
    };
    let key = secrets::existing(database, secrets::JWT_KEY)
        .map_err(BearerError::Internal)?
        .ok_or_else(invalid)?;
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|error| BearerError::Internal(Box::new(error)))?;
    let now =
        i64::try_from(now.as_secs()).map_err(|error| BearerError::Internal(Box::new(error)))?;
    let claims = jwt::verify(&key, token, now).map_err(|error| match error {
        jwt::TokenError::Expired => BearerError::Invalid(Some("Token Expired".to_owned())),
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
    let sudo_login = claims.get("sudo_as_login").and_then(Value::as_str);
    let claim = match (kind, sudo_login) {
        ("HumanUser" | "ApiUser", Some(_)) | ("HumanUser", None) => Claim::human(name),
        ("ApiUser", None) => Claim::script(name),
        _ => return Err(invalid()),
    }
    .checked_if(authentication);
    // A sudo token names the target as its caller and keeps the account that signed in.
    let claim = match (
        sudo_login,
        kind,
        claims.pointer("/user/id").and_then(Value::as_i64),
    ) {
        (Some(_), "HumanUser", Some(id)) => claim.acting_for(SignedIn::Record("HumanUser", id)),
        (Some(_), "ApiUser", Some(id)) => claim.acting_for(SignedIn::Record("ApiUser", id)),
        _ => claim,
    };
    if authentication {
        let schema = schema
            .read()
            .map_err(|error| BearerError::Internal(error.to_string().into()))?;
        let caller_status = match claims.pointer("/user/id").and_then(Value::as_i64) {
            Some(id) => identity::account_status_by_id(&schema, database, kind, id),
            None => identity::account_status(&schema, database, &claim),
        }
        .map_err(|error| BearerError::Internal(format!("{error:?}").into()))?;
        match caller_status {
            AccountStatus::Active => {}
            AccountStatus::Inactive => {
                return Err(BearerError::Invalid(Some("User is inactive".to_owned())));
            }
            AccountStatus::RetiredOrMissing => {
                return Err(BearerError::Invalid(Some("User is retired".to_owned())));
            }
        }
        if let Some(login) = sudo_login {
            let target_status =
                identity::account_status(&schema, database, &Claim::human(login))
                    .map_err(|error| BearerError::Internal(format!("{error:?}").into()))?;
            match target_status {
                AccountStatus::Active => {}
                AccountStatus::Inactive => {
                    return Err(BearerError::Invalid(Some(format!(
                        "Cannot 'sudo' - inactive user account: '{login}'"
                    ))));
                }
                AccountStatus::RetiredOrMissing => {
                    return Err(BearerError::Invalid(Some(format!(
                        "Cannot 'sudo' - unknown or retired user: '{login}'"
                    ))));
                }
            }
        }
    }
    Ok(claim)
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

    /// Reject tampered JWTs and recover HumanUser, ApiUser, and sudo claims.
    #[test]
    fn verify_rejects_tampering_and_recovers_caller_claims() {
        let file = tempfile::NamedTempFile::new().unwrap();
        rusqlite::Connection::open(file.path()).unwrap();
        let database = Database::file(file.path().to_owned());
        let schema = std::sync::Arc::new(std::sync::RwLock::new(crate::schema::Schema::default()));
        let key = secrets::secret(&database, secrets::JWT_KEY).unwrap();
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        let human = jwt::sign(
            &key,
            &json!({
                "iss": "http://example.test", "aud": "http://example.test", "exp": now + 60,
                "fake_sg_name": "alice", "user": {"type": "HumanUser", "id": 1}, "sudo_as_login": null,
            }),
        )
        .unwrap();
        assert!(matches!(
            verify(&schema, &database, false, &human),
            Ok(claim) if claim.parts() == ("HumanUser", "login", "alice")
        ));
        let script = jwt::sign(
            &key,
            &json!({
                "iss": "http://example.test", "aud": "http://example.test", "exp": now + 60,
                "fake_sg_name": "bot", "user": {"type": "ApiUser", "id": 2}, "sudo_as_login": null,
            }),
        )
        .unwrap();
        assert!(matches!(
            verify(&schema, &database, false, &script),
            Ok(claim) if claim.parts() == ("ApiUser", "firstname", "bot")
        ));
        let sudo = jwt::sign(
            &key,
            &json!({
                "iss": "http://example.test", "aud": "http://example.test", "exp": now + 60,
                "fake_sg_name": "bob", "user": {"type": "ApiUser", "id": 2}, "sudo_as_login": "bob",
            }),
        )
        .unwrap();
        assert!(matches!(
            verify(&schema, &database, false, &sudo),
            Ok(claim) if claim.parts() == ("HumanUser", "login", "bob")
        ));
        let parts: Vec<_> = human.split('.').collect();
        let tampered = format!("{}.{}.{}", parts[0], parts[1], "A".repeat(parts[2].len()));
        assert!(matches!(
            verify(&schema, &database, false, &tampered),
            Err(BearerError::Invalid(Some(detail))) if detail == "Token invalid"
        ));
    }

    /// Reject disabled or retired direct and sudo accounts when authentication is enabled.
    #[test]
    fn verify_checks_account_status_when_authentication_is_enabled() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let connection = rusqlite::Connection::open(file.path()).unwrap();
        connection
            .execute_batch(
                "CREATE TABLE \"HumanUser\" (id INTEGER PRIMARY KEY, login TEXT, sg_status_list TEXT);
                 CREATE TABLE _fake_sg_retired_entities (entity_type TEXT, entity_id INTEGER);
                 INSERT INTO \"HumanUser\" VALUES (1, 'admin', 'act');
                 INSERT INTO \"HumanUser\" VALUES (2, 'disabled_user', 'dis');
                 INSERT INTO \"HumanUser\" VALUES (3, 'retired_user', 'act');
                 INSERT INTO _fake_sg_retired_entities VALUES ('HumanUser', 3);",
            )
            .unwrap();
        drop(connection);
        let mut schema = crate::schema::Schema::default();
        let mut entity = crate::schema::Entity::default();
        for field in ["login", "sg_status_list"] {
            entity.fields.insert(
                field.to_owned(),
                crate::schema::Field {
                    display_column_id: None,
                    data_type: crate::schema::FieldType::new(
                        "text",
                        crate::schema::Metadata::default(),
                    )
                    .unwrap(),
                    display_name: None,
                    description: None,
                    storage: crate::schema::FieldStorage::Scalar(field.to_owned()),
                },
            );
        }
        schema.entities.insert("HumanUser".to_owned(), entity);
        let schema = std::sync::Arc::new(std::sync::RwLock::new(schema));
        let database = Database::file(file.path().to_owned());
        let key = secrets::secret(&database, secrets::JWT_KEY).unwrap();
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        let sign = |name: &str, id: i64, sudo: Option<&str>| {
            jwt::sign(
                &key,
                &json!({
                    "iss": "http://example.test", "aud": "http://example.test", "exp": now + 60,
                    "fake_sg_name": name, "user": {"type": "HumanUser", "id": id}, "sudo_as_login": sudo,
                }),
            )
            .unwrap()
        };
        assert!(matches!(
            verify(&schema, &database, true, &sign("admin", 1, None)),
            Ok(claim) if claim.parts() == ("HumanUser", "login", "admin")
        ));
        assert!(matches!(
            verify(&schema, &database, true, &sign("disabled_user", 2, None)),
            Err(BearerError::Invalid(Some(detail))) if detail == "User is inactive"
        ));
        assert!(matches!(
            verify(&schema, &database, true, &sign("retired_user", 3, None)),
            Err(BearerError::Invalid(Some(detail))) if detail == "User is retired"
        ));
        assert!(matches!(
            verify(
                &schema,
                &database,
                true,
                &sign("disabled_user", 1, Some("disabled_user"))
            ),
            Err(BearerError::Invalid(Some(detail)))
                if detail == "Cannot 'sudo' - inactive user account: 'disabled_user'"
        ));
        assert!(matches!(
            verify(
                &schema,
                &database,
                true,
                &sign("retired_user", 1, Some("retired_user"))
            ),
            Err(BearerError::Invalid(Some(detail)))
                if detail == "Cannot 'sudo' - unknown or retired user: 'retired_user'"
        ));
    }
}
