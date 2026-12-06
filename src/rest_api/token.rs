//! Issue and refresh REST tokens using the shared Shotgun identity checks.

use std::{
    collections::BTreeMap,
    time::{SystemTime, UNIX_EPOCH},
};

use axum::{
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
};
use serde_json::{Value, json};

use crate::{
    ServerOptions, SharedSchema, credentials,
    database::Database,
    shotgun_api::identity::{self, AuthError},
};

use super::{error::RestError, jwt, secrets};

/// Render a token endpoint error with the reference's REST error envelope.
fn fault(status: StatusCode, code: i32, title: &str) -> Response {
    let source = if status == StatusCode::UNAUTHORIZED {
        Value::Null
    } else {
        json!({})
    };
    RestError {
        status,
        code: i64::from(code),
        title: title.into(),
        source,
        detail: Value::Null,
        id: None,
    }
    .render("application/json; charset=utf-8", false)
}

/// Log an internal failure without exposing database or system details to clients.
fn internal(error: impl std::fmt::Display) -> Response {
    eprintln!("REST token request failed: {error}");
    StatusCode::INTERNAL_SERVER_ERROR.into_response()
}

/// Generate a version-one UUID without exposing a machine network address.
fn token_id() -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
    let time = SystemTime::now().duration_since(UNIX_EPOCH)?;
    let ticks = 0x01b2_1dd2_1381_4000_u64
        .checked_add(u64::try_from(time.as_nanos() / 100)?)
        .ok_or("JWT timestamp overflow")?;
    let random = credentials::random_bytes::<8>()?;
    let clock = u16::from_be_bytes([random[0], random[1]]) & 0x3fff | 0x8000;
    Ok(format!(
        "{:08x}-{:04x}-{:04x}-{:04x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        ticks as u32,
        (ticks >> 32) as u16,
        ((ticks >> 48) as u16 & 0x0fff) | 0x1000,
        clock,
        random[2] | 1,
        random[3],
        random[4],
        random[5],
        random[6],
        random[7],
    ))
}

/// Handle token grants without blocking an asynchronous server worker.
pub(super) async fn grant(
    schema: SharedSchema,
    database: Database,
    options: ServerOptions,
    headers: &HeaderMap,
    body: &[u8],
) -> Response {
    let response_type = super::content_type(
        headers
            .get(header::ACCEPT)
            .and_then(|value| value.to_str().ok()),
    );
    let content_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let media_type = content_type.split(';').next().unwrap_or("").trim();
    if media_type != "application/x-www-form-urlencoded" {
        return RestError {
            status: StatusCode::UNSUPPORTED_MEDIA_TYPE,
            code: 103,
            title: format!("Unsupported Content-Type '{media_type}'"),
            source: json!({"content_type": "Content-Type must be one of: 'application/x-www-form-urlencoded'."}),
            detail: Value::Null,
            id: None,
        }.render(response_type, false);
    }
    let host = match headers
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<axum::http::uri::Authority>().ok())
    {
        Some(host) => host.to_string(),
        None => return fault(StatusCode::BAD_REQUEST, 103, "Missing Host"),
    };
    let fields: BTreeMap<String, String> = form_urlencoded::parse(body).into_owned().collect();
    let mut response =
        match tokio::task::spawn_blocking(move || issue(schema, database, options, host, fields))
            .await
        {
            Ok(response) => response,
            Err(error) => internal(error),
        };
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        axum::http::HeaderValue::from_static(response_type),
    );
    response
}

/// Authenticate a grant, then issue a signed access and refresh token pair.
fn issue(
    schema: SharedSchema,
    database: Database,
    options: ServerOptions,
    host: String,
    fields: BTreeMap<String, String>,
) -> Response {
    let grant = match fields.get("grant_type") {
        Some(grant) if !grant.is_empty() => grant.as_str(),
        _ => return fault(StatusCode::BAD_REQUEST, 103, "Missing grant_type"),
    };
    let now = match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(time) => match i64::try_from(time.as_secs()) {
            Ok(seconds) => seconds,
            Err(error) => return internal(error),
        },
        Err(error) => return internal(error),
    };
    let key = match secrets::secret(&database, "jwt") {
        Ok(key) => key,
        Err(error) => return internal(error),
    };
    let origin = format!("http://{host}");
    let (caller, user_type, user_id, auth_type, sudo_login) = if grant == "refresh_token" {
        let token = fields
            .get("refresh_token")
            .map(String::as_str)
            .unwrap_or("");
        let claims = match jwt::verify(&key, token, now) {
            Ok(claims) => claims,
            Err(_) => return fault(StatusCode::UNAUTHORIZED, 102, "Unauthorized"),
        };
        let Some(issuer) = claims.get("iss").and_then(Value::as_str) else {
            return fault(StatusCode::UNAUTHORIZED, 102, "Unauthorized");
        };
        let expected_aud = format!("{issuer}/api/v1/auth/access_token");
        if claims.get("aud").and_then(Value::as_str) != Some(expected_aud.as_str()) {
            return fault(StatusCode::UNAUTHORIZED, 102, "Unauthorized");
        }
        let Some(name) = claims.get("fake_sg_name").and_then(Value::as_str) else {
            return fault(StatusCode::UNAUTHORIZED, 102, "Unauthorized");
        };
        let Some(kind) = claims.pointer("/user/type").and_then(Value::as_str) else {
            return fault(StatusCode::UNAUTHORIZED, 102, "Unauthorized");
        };
        let sudo_login = claims
            .get("sudo_as_login")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let claim = match (kind, sudo_login.is_some()) {
            ("HumanUser" | "ApiUser", true) => identity::Claim::Human(name.to_owned()),
            ("HumanUser", false) => identity::Claim::Human(name.to_owned()),
            ("ApiUser", false) => identity::Claim::Script(name.to_owned()),
            _ => return fault(StatusCode::UNAUTHORIZED, 102, "Unauthorized"),
        };
        (
            claim,
            kind.to_owned(),
            claims.pointer("/user/id").and_then(Value::as_i64),
            claims
                .get("auth_type")
                .and_then(Value::as_str)
                .unwrap_or("login")
                .to_owned(),
            sudo_login,
        )
    } else {
        let mut credentials = BTreeMap::new();
        let (required, auth_type) = match grant {
            "password" => (
                [("username", "user_login"), ("password", "user_password")],
                "login",
            ),
            "client_credentials" => (
                [
                    ("client_id", "script_name"),
                    ("client_secret", "script_key"),
                ],
                "api_key",
            ),
            "session_token" => (
                [
                    ("session_token", "session_token"),
                    ("session_token", "session_token"),
                ],
                "session_token",
            ),
            _ => return fault(StatusCode::BAD_REQUEST, 103, "Unsupported grant_type"),
        };
        for (input, output) in required {
            let Some(value) = fields.get(input).filter(|value| !value.is_empty()) else {
                return fault(
                    StatusCode::BAD_REQUEST,
                    103,
                    "Missing or invalid authentication arguments",
                );
            };
            credentials.insert(output.to_owned(), value.clone());
        }
        let sudo_login = fields
            .get("scope")
            .and_then(|scope| scope.strip_prefix("sudo_as_login:"))
            .map(str::to_owned);
        let schema = match schema.read() {
            Ok(schema) => schema,
            Err(error) => return internal(error),
        };
        let caller = match identity::authenticate_form(
            &schema,
            &database,
            options.authentication,
            &credentials,
        ) {
            Ok(caller) => caller,
            Err(
                AuthError::Denied(message)
                | AuthError::Missing(message)
                | AuthError::Uncaught(message),
            ) => return fault(StatusCode::BAD_REQUEST, 102, &message),
            Err(AuthError::Internal(message)) => return internal(message),
        };
        let user_id = match identity::caller_id(&schema, &database, &caller) {
            Ok(id) => id,
            Err(error) => return internal(format!("{error:?}")),
        };
        let user_type = caller.claim.kind().to_owned();
        let caller = if let Some(login) = &sudo_login {
            match identity::sudo(
                &schema,
                &database,
                options.authentication,
                grant == "session_token",
                caller,
                &json!(login),
            ) {
                Ok(caller) => caller,
                Err(
                    AuthError::Denied(message)
                    | AuthError::Missing(message)
                    | AuthError::Uncaught(message),
                ) => return fault(StatusCode::BAD_REQUEST, 102, &message),
                Err(AuthError::Internal(message)) => return internal(message),
            }
        } else {
            caller
        };
        (
            caller.claim,
            user_type,
            user_id,
            auth_type.to_owned(),
            sudo_login,
        )
    };
    let (_, _, name) = caller.parts();
    let jti = match token_id() {
        Ok(id) => id,
        Err(error) => return internal(error),
    };
    let mut claims = json!({
        "iss": origin, "aud": origin, "iat": now, "exp": now + 600,
        "jti": jti, "user": {"type": user_type, "id": user_id},
        "fake_sg_name": name, "sudo_as_login": sudo_login,
        "auth_type": auth_type, "session_uuid": null,
    });
    if grant == "refresh_token" {
        claims
            .as_object_mut()
            .expect("claims are an object")
            .remove("session_uuid");
    }
    let access = match jwt::sign(&key, &claims) {
        Ok(token) => token,
        Err(error) => return internal(error),
    };
    let refresh_jti = match token_id() {
        Ok(id) => id,
        Err(error) => return internal(error),
    };
    claims["jti"] = json!(refresh_jti);
    claims["exp"] = json!(now + 86_400);
    claims["aud"] = json!(format!("{origin}/api/v1/auth/access_token"));
    let refresh = match jwt::sign(&key, &claims) {
        Ok(token) => token,
        Err(error) => return internal(error),
    };
    (StatusCode::OK, [(header::CONTENT_TYPE, "application/json; charset=utf-8")],
     json!({"token_type": "Bearer", "access_token": access, "expires_in": 600, "refresh_token": refresh}).to_string()).into_response()
}

#[cfg(test)]
mod tests {
    //! Exercise token grants through the full REST router.

    use axum::{body::Body, http::Request};
    use serde_json::Value;
    use tower::ServiceExt;

    use super::*;

    /// Make a form request and return its status, content type, and JSON body.
    async fn request(app: axum::Router, form: &str) -> (StatusCode, String, Value) {
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/auth/access_token")
                    .header(header::HOST, "example.test")
                    .header(header::ACCEPT, "application/json")
                    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .body(Body::from(form.to_owned()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let content_type = response.headers()[header::CONTENT_TYPE]
            .to_str()
            .unwrap()
            .to_owned();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (
            status,
            content_type,
            serde_json::from_slice(&bytes).unwrap(),
        )
    }

    /// Exercise grant validation, shared-key rotation, and authentication modes.
    #[tokio::test]
    async fn grants_rotate_and_validate_tokens() {
        let file = tempfile::NamedTempFile::new().unwrap();
        rusqlite::Connection::open(file.path()).unwrap();
        let database = Database::file(file.path().to_owned());
        let schema = std::sync::Arc::new(std::sync::RwLock::new(crate::schema::Schema::default()));
        let app = crate::app(schema.clone(), database.clone(), ServerOptions::default());
        let (status, _, missing) = request(app.clone(), "grant_type=password&username=test").await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(
            missing["errors"][0]["title"],
            "Missing or invalid authentication arguments"
        );
        let (status, content_type, first) = request(
            app.clone(),
            "grant_type=password&username=test&password=anything",
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(content_type, "application/json; charset=utf-8");
        assert_eq!(first["expires_in"], 600);
        let key = secrets::secret(&database, "jwt").unwrap();
        let access = first["access_token"].as_str().unwrap();
        let refresh = first["refresh_token"].as_str().unwrap();
        let claims = jwt::verify(&key, access, 0).unwrap();
        assert_eq!(claims["fake_sg_name"], "test");
        assert_eq!(claims["user"]["type"], "HumanUser");
        assert_eq!(claims["iss"], "http://example.test");
        assert_eq!(claims["aud"], "http://example.test");
        assert_eq!(
            claims["exp"].as_i64().unwrap() - claims["iat"].as_i64().unwrap(),
            600
        );
        assert_eq!(claims["jti"].as_str().unwrap().chars().nth(14), Some('1'));
        let refresh_claims = jwt::verify(&key, refresh, 0).unwrap();
        assert_eq!(
            refresh_claims["aud"],
            "http://example.test/api/v1/auth/access_token"
        );
        assert_eq!(
            refresh_claims["exp"].as_i64().unwrap() - refresh_claims["iat"].as_i64().unwrap(),
            86_400,
        );
        let (_, _, script) = request(
            app.clone(),
            "grant_type=client_credentials&client_id=script&client_secret=key",
        )
        .await;
        let script_claims = jwt::verify(&key, script["access_token"].as_str().unwrap(), 0).unwrap();
        assert_eq!(script_claims["auth_type"], "api_key");
        assert_eq!(script_claims["user"]["type"], "ApiUser");
        let (_, _, sudo) = request(
            app.clone(),
            "grant_type=client_credentials&client_id=script&client_secret=key&scope=sudo_as_login%3Atarget",
        )
        .await;
        let sudo_claims = jwt::verify(&key, sudo["access_token"].as_str().unwrap(), 0).unwrap();
        assert_eq!(sudo_claims["user"]["type"], "ApiUser");
        assert_eq!(sudo_claims["fake_sg_name"], "target");
        let (_, _, sudo_refresh) = request(
            app.clone(),
            &format!(
                "grant_type=refresh_token&refresh_token={}",
                sudo["refresh_token"].as_str().unwrap()
            ),
        )
        .await;
        let sudo_claims =
            jwt::verify(&key, sudo_refresh["access_token"].as_str().unwrap(), 0).unwrap();
        assert_eq!(sudo_claims["user"]["type"], "ApiUser");
        assert_eq!(sudo_claims["fake_sg_name"], "target");
        let (_, _, invalid_session) = request(
            app.clone(),
            "grant_type=session_token&session_token=invalid",
        )
        .await;
        assert_eq!(
            invalid_session["errors"][0]["title"],
            "Can't authenticate session token ending with 'alid'"
        );
        {
            let connection = database.open_read_write().unwrap();
            connection
                .execute_batch(
                    "CREATE TABLE _fake_sg_sessions (
                    token_digest TEXT PRIMARY KEY, user_type TEXT, user_name TEXT,
                    user_id INTEGER, last_used_at INTEGER
                )",
                )
                .unwrap();
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_secs() as i64;
            connection
                .execute(
                    "INSERT INTO _fake_sg_sessions VALUES (?1, 'HumanUser', 'test', NULL, ?2)",
                    (credentials::token_digest("session"), now),
                )
                .unwrap();
        }
        let (_, _, session) = request(
            app.clone(),
            "grant_type=session_token&session_token=session",
        )
        .await;
        let session_claims =
            jwt::verify(&key, session["access_token"].as_str().unwrap(), 0).unwrap();
        assert_eq!(session_claims["auth_type"], "session_token");
        let second_app = crate::app(schema.clone(), database.clone(), ServerOptions::default());
        let (status, _, rotated) = request(
            second_app.clone(),
            &format!("grant_type=refresh_token&refresh_token={refresh}"),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_ne!(rotated["access_token"], first["access_token"]);
        assert_ne!(rotated["refresh_token"], first["refresh_token"]);
        let rotated_claims =
            jwt::verify(&key, rotated["access_token"].as_str().unwrap(), 0).unwrap();
        assert!(rotated_claims.get("session_uuid").is_none());
        let response = second_app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/auth/access_token")
                    .header(header::HOST, "other.example.test")
                    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .body(Body::from(format!(
                        "grant_type=refresh_token&refresh_token={refresh}"
                    )))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        for token in [
            access.to_owned(),
            format!("{refresh}x"),
            "invalid".to_owned(),
        ] {
            let (status, _, body) = request(
                second_app.clone(),
                &format!("grant_type=refresh_token&refresh_token={token}"),
            )
            .await;
            assert_eq!(status, StatusCode::UNAUTHORIZED);
            assert_eq!(body["errors"][0]["title"], "Unauthorized");
        }
        let authenticated_app = crate::app(
            schema,
            database,
            ServerOptions {
                authentication: true,
                ..ServerOptions::default()
            },
        );
        let (status, _, error) = request(
            authenticated_app,
            "grant_type=password&username=test&password=anything",
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(
            error["errors"][0]["title"],
            "Can't authenticate user 'test'."
        );
    }

    /// Reject JSON at the form-only endpoint with the captured fault shape.
    #[tokio::test]
    async fn rejects_json_content_type() {
        let file = tempfile::NamedTempFile::new().unwrap();
        rusqlite::Connection::open(file.path()).unwrap();
        let app = crate::app(
            std::sync::Arc::new(std::sync::RwLock::new(crate::schema::Schema::default())),
            Database::file(file.path().to_owned()),
            ServerOptions::default(),
        );
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/auth/access_token")
                    .header(header::CONTENT_TYPE, "application/json; charset=utf-8")
                    .body(Body::from("{}"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNSUPPORTED_MEDIA_TYPE);
        assert_eq!(
            response.headers()[header::CONTENT_TYPE],
            "text/html; charset=utf-8"
        );
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(
            body["errors"][0]["title"],
            "Unsupported Content-Type 'application/json'"
        );
        assert_eq!(
            body["errors"][0]["source"],
            json!({"content_type": "Content-Type must be one of: 'application/x-www-form-urlencoded'."})
        );
    }
}
