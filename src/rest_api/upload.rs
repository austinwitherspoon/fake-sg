//! REST file and thumbnail upload endpoints (`/_upload`, multipart rejections, and transcode).

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::{
    http::{StatusCode, header},
    response::{IntoResponse, Response},
};
use serde_json::{Map, Value, json};

use crate::{
    preferences::SitePreferences,
    schema::{self, FieldType, Schema},
    shotgun_api::{OpContext, identity},
};

use super::{
    error::{self, RestError},
    inflect,
    secrets::{self, UploadSignatureParams},
};

/// Lifetime in seconds for signed REST upload URLs, matching the reference server.
const UPLOAD_URL_EXPIRATION_SECONDS: i64 = 15;

/// Return the current Unix timestamp in seconds.
fn now_unix_secs() -> Result<i64, String> {
    let duration = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|error| error.to_string())?;
    i64::try_from(duration.as_secs()).map_err(|error| error.to_string())
}

/// Format a Unix timestamp in seconds as ISO-8601 UTC (`YYYY-MM-DDTHH:MM:SSZ`).
fn format_iso_utc(timestamp: i64) -> String {
    chrono::DateTime::from_timestamp(timestamp, 0)
        .map(|dt| dt.format("%Y-%m-%dT%H:%M:%SZ").to_string())
        .unwrap_or_else(|| "1970-01-01T00:00:00Z".to_owned())
}

/// Build a `400 Request Parameters invalid.` REST error with the given source map.
fn invalid_params(source: Map<String, Value>) -> RestError {
    RestError {
        status: StatusCode::BAD_REQUEST,
        code: 103,
        title: "Request Parameters invalid.".into(),
        source: Value::Object(source),
        detail: Value::Null,
        id: None,
        crud_error_uuid: false,
    }
}

/// Build an upload-specific `400` error with the reference's integer `id: 1`.
fn upload_error(title: impl Into<String>) -> RestError {
    RestError {
        status: StatusCode::BAD_REQUEST,
        code: 103,
        title: title.into(),
        source: json!({}),
        detail: Value::Null,
        id: Some(json!(1)),
        crud_error_uuid: false,
    }
}

/// Render a JSON response, clearing its body for `HEAD` requests.
fn json_response(
    status: StatusCode,
    content_type: &'static str,
    body: Value,
    head: bool,
) -> Response {
    let mut response = (
        status,
        [(header::CONTENT_TYPE, content_type)],
        body.to_string(),
    )
        .into_response();
    if head {
        *response.body_mut() = axum::body::Body::empty();
    }
    response
}

/// Validate the entity segment, optional upload field, and return `(entity_type, canonical_plural, upload_type)`.
fn resolve_upload_target(
    schema: &Schema,
    preferences: &SitePreferences,
    segment: &str,
    field_name: Option<&str>,
) -> Result<(String, String, &'static str), Box<RestError>> {
    let Some(entity_type) = inflect::resolve_entity_type(schema, preferences, segment) else {
        return Err(Box::new(error::unknown_entity_type(segment)));
    };
    let entity = schema
        .entities
        .get(entity_type)
        .ok_or_else(|| Box::new(error::unknown_entity_type(segment)))?;
    let canonical_plural = entity
        .name_pluralized_underscored()
        .unwrap_or(segment)
        .to_owned();
    let upload_type = match field_name {
        None => "Attachment",
        Some(name) => {
            let Some(field) = entity
                .fields
                .get(name)
                .filter(|field| field.official_schema().is_some())
            else {
                return Err(Box::new(RestError {
                    status: StatusCode::NOT_FOUND,
                    code: 103,
                    title: "Not Found".into(),
                    source: Value::Null,
                    detail: json!(format!("Field '{entity_type}.{name}' does not exist.")),
                    id: None,
                    crud_error_uuid: false,
                }));
            };
            match field.data_type {
                FieldType::Image(_) => "Thumbnail",
                FieldType::Url(_) => "Attachment",
                _ => {
                    return Err(Box::new(RestError {
                        status: StatusCode::BAD_REQUEST,
                        code: 103,
                        title: format!("Field {name} isn't a data type that accepts uploads."),
                        source: json!({"field_name": "isn't a data type that accepts uploads."}),
                        detail: Value::Null,
                        id: None,
                        crud_error_uuid: false,
                    }));
                }
            }
        }
    };
    Ok((entity_type.to_owned(), canonical_plural, upload_type))
}

/// Check that an active (non-retired) record with `record_id` exists in `entity_type`.
fn active_record_exists(
    database: &crate::database::Database,
    entity_type: &str,
    record_id: i64,
) -> Result<bool, rusqlite::Error> {
    let conn = database.open_read_only()?;
    conn.busy_timeout(Duration::from_secs(5))?;
    let has_retired_table: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = '_fake_sg_retired_entities')",
        [],
        |row| row.get(0),
    )?;
    if has_retired_table {
        conn.query_row(
            &format!(
                "SELECT EXISTS(SELECT 1 FROM {} e WHERE e.id = ?1 \
                 AND NOT EXISTS (SELECT 1 FROM _fake_sg_retired_entities r \
                 WHERE r.entity_type = ?2 AND r.entity_id = e.id))",
                schema::quote(entity_type)
            ),
            (record_id, entity_type),
            |row| row.get(0),
        )
    } else {
        conn.query_row(
            &format!(
                "SELECT EXISTS(SELECT 1 FROM {} WHERE id = ?1)",
                schema::quote(entity_type)
            ),
            [record_id],
            |row| row.get(0),
        )
    }
}

/// Handle `GET /entity/{entity}/{id}[/{field}]/_upload?filename=x`.
///
/// Validates the target entity, optional field, filename, multipart flag, and
/// active record, then issues a signed upload URL bound to the caller and path.
#[allow(clippy::too_many_arguments)]
pub(super) async fn start(
    prefix: &'static str,
    segment: &str,
    record_id: i64,
    field_name: Option<&str>,
    query: Option<&str>,
    context: OpContext,
    content_type: &'static str,
    head: bool,
) -> Response {
    let mut filename: Option<String> = None;
    let mut multipart_upload = false;
    if let Some(query) = query {
        for (key, value) in form_urlencoded::parse(query.as_bytes()) {
            match key.as_ref() {
                "filename" => filename = Some(value.into_owned()),
                "multipart_upload" => {
                    multipart_upload = matches!(
                        value.trim().to_ascii_lowercase().as_str(),
                        "true" | "1" | "yes"
                    );
                }
                _ => {}
            }
        }
    }

    let segment = segment.to_owned();
    let field_name = field_name.map(str::to_owned);
    let result = tokio::task::spawn_blocking(
        move || -> Result<Value, Result<Box<RestError>, String>> {
            let schema = context
                .schema
                .read()
                .map_err(|error| Err(error.to_string()))?;
            let conn = context
                .database
                .open_read_only()
                .map_err(|error| Err(error.to_string()))?;
            let preferences =
                SitePreferences::load(&conn).map_err(|error| Err(error.to_string()))?;
            drop(conn);
            let (entity_type, canonical_plural, upload_type) =
                resolve_upload_target(&schema, &preferences, &segment, field_name.as_deref())
                    .map_err(Ok)?;

            let filename = match filename.filter(|value| !value.is_empty()) {
                Some(name) => name,
                None => {
                    let mut source = Map::new();
                    source.insert("filename".into(), json!(["filename is missing"]));
                    return Err(Ok(Box::new(invalid_params(source))));
                }
            };

            if multipart_upload {
                return Err(Ok(Box::new(RestError {
                    status: StatusCode::BAD_REQUEST,
                    code: 103,
                    title: "Multi-part is not supported for this upload.".into(),
                    source: json!({"multipart_upload": "not supported for this storage service (sg)."}),
                    detail: Value::Null,
                    id: None,
                    crud_error_uuid: false,
                })));
            }

            let exists = active_record_exists(&context.database, &entity_type, record_id)
                .map_err(|error| Err(error.to_string()))?;
            if !exists {
                return Err(Ok(Box::new(RestError {
                    status: StatusCode::NOT_FOUND,
                    code: 103,
                    title: "Not Found".into(),
                    source: json!({"record_id": format!("No record found for {entity_type} with id: {record_id}")}),
                    detail: Value::Null,
                    id: None,
                    crud_error_uuid: false,
                })));
            }

        let (user_type, user_id) = match context.claim.as_ref() {
            Some(claim) => {
                let caller = identity::Caller {
                    claim: claim.clone(),
                    user_id: None,
                };
                let id = identity::caller_id(&schema, &context.database, &caller)
                    .map_err(|error| Err(format!("{error:?}")))?
                    .unwrap_or(0);
                (claim.kind(), id)
            }
            None => ("HumanUser", 0),
        };

        let now = now_unix_secs().map_err(Err)?;
        let timestamp = format_iso_utc(now);
        let expiration = now.saturating_add(UPLOAD_URL_EXPIRATION_SECONDS);
        let complete_upload = match field_name.as_deref() {
            Some(field) => format!("{prefix}/entity/{canonical_plural}/{record_id}/{field}/_upload"),
            None => format!("{prefix}/entity/{canonical_plural}/{record_id}/_upload"),
        };
        let signature = secrets::sign_upload(
            &context.database,
            &UploadSignatureParams {
                path: &complete_upload,
                expiration,
                filename: &filename,
                user_id,
                user_type,
            },
        )
        .map_err(|error| Err(error.to_string()))?;

        let mut serializer = form_urlencoded::Serializer::new(String::new());
        serializer.append_pair("expiration", &expiration.to_string());
        serializer.append_pair("filename", &filename);
        serializer.append_pair("signature", &signature);
        serializer.append_pair("user_id", &user_id.to_string());
        serializer.append_pair("user_type", user_type);
        let signed_query = serializer.finish();

        let origin = context
            .origin
            .as_deref()
            .unwrap_or("http://localhost");
        let upload_url = format!("{origin}{complete_upload}?{signed_query}");

        Ok(json!({
            "data": {
                "timestamp": timestamp,
                "upload_type": upload_type,
                "upload_id": null,
                "storage_service": "sg",
                "original_filename": filename,
                "multipart_upload": false,
            },
            "links": {
                "upload": upload_url,
                "complete_upload": complete_upload,
            }
        }))
    })
    .await;

    match result {
        Ok(Ok(body)) => json_response(StatusCode::OK, content_type, body, head),
        Ok(Err(Ok(rest_error))) => rest_error.render(content_type, head),
        Ok(Err(Err(error))) => {
            eprintln!("REST upload start failed: {error}");
            error::server_error(content_type)
        }
        Err(error) => {
            eprintln!("REST upload start task failed: {error}");
            error::server_error(content_type)
        }
    }
}

/// Handle `GET /entity/{entity}/{id}[/{field}]/_upload/multipart`.
///
/// Always rejects on `sg` storage with the reference's `S3 uploads are not enabled.` fault.
pub(super) async fn multipart(content_type: &'static str, head: bool) -> Response {
    upload_error("S3 uploads are not enabled.").render(content_type, head)
}

/// Handle `POST /entity/{entity}/{id}[/{field}]/_upload/multipart_abort`.
///
/// Validates required multipart-abort body keys before returning the reference's
/// `Failed to abort S3 multipart upload` fault on `sg` storage.
pub(super) async fn multipart_abort(body: &[u8], content_type: &'static str) -> Response {
    let payload: Value = if body.is_empty() {
        json!({})
    } else {
        match serde_json::from_slice(body) {
            Ok(Value::Object(map)) => Value::Object(map),
            Ok(Value::Array(_)) => {
                return RestError {
                    status: StatusCode::BAD_REQUEST,
                    code: 103,
                    title: "Invalid JSON body. Expected Hash but received Array.".into(),
                    source: json!({}),
                    detail: Value::Null,
                    id: None,
                    crud_error_uuid: false,
                }
                .render(content_type, false);
            }
            _ => {
                return RestError {
                    status: StatusCode::BAD_REQUEST,
                    code: 103,
                    title: "Invalid JSON body".into(),
                    source: json!({}),
                    detail: Value::Null,
                    id: None,
                    crud_error_uuid: false,
                }
                .render(content_type, false);
            }
        }
    };

    let map = payload.as_object().expect("validated JSON object");
    let mut missing = Map::new();
    for key in [
        "timestamp",
        "upload_type",
        "upload_id",
        "storage_service",
        "original_filename",
    ] {
        if !map.contains_key(key) || map.get(key).is_some_and(Value::is_null) {
            missing.insert(key.into(), json!([format!("{key} is missing")]));
        }
    }
    if !missing.is_empty() {
        return invalid_params(missing).render(content_type, false);
    }

    upload_error("Failed to abort S3 multipart upload").render(content_type, false)
}

#[cfg(test)]
mod tests {
    //! Verify REST upload start, validation faults, and multipart rejections.

    use std::sync::{Arc, RwLock};

    use axum::{
        body::Body,
        http::{Method, Request, StatusCode, header},
    };
    use serde_json::{Value, json};
    use tower::ServiceExt;

    use crate::{
        ServerOptions,
        database::Database,
        schema::{Entity, Field, FieldStorage, FieldType, Metadata, Schema},
    };

    /// Construct a scalar test field with minimal official schema metadata.
    fn scalar_field(column: &str, data_type: &str, official: Value) -> Field {
        Field {
            display_column_id: None,
            data_type: FieldType::new(
                data_type,
                Metadata {
                    official: Some(official),
                    ..Default::default()
                },
            )
            .unwrap(),
            display_name: None,
            description: None,
            storage: FieldStorage::Scalar(column.into()),
        }
    }

    /// Build a minimal test app with Asset, HumanUser, and an active Asset record.
    fn test_app() -> (axum::Router, tempfile::TempDir, String) {
        let mut schema = Schema::default();

        let mut asset = Entity {
            official_schema: Some(json!({"name": {"value": "Asset", "editable": false}})),
            javascript_schema: Some(json!({
                "name_underscored": "asset",
                "name_pluralized_underscored": "assets",
            })),
            ..Default::default()
        };
        asset.fields.insert(
            "id".into(),
            scalar_field("id", "number", json!({"data_type": {"value": "number"}})),
        );
        asset.fields.insert(
            "code".into(),
            scalar_field("code", "text", json!({"data_type": {"value": "text"}})),
        );
        asset.fields.insert(
            "sg_creative_brief".into(),
            scalar_field(
                "sg_creative_brief",
                "url",
                json!({"data_type": {"value": "url"}, "editable": {"value": true}}),
            ),
        );
        asset.fields.insert(
            "image".into(),
            scalar_field("image", "image", json!({"data_type": {"value": "image"}})),
        );
        asset.fields.insert(
            "filmstrip_image".into(),
            scalar_field(
                "filmstrip_image",
                "image",
                json!({"data_type": {"value": "image"}}),
            ),
        );
        schema.entities.insert("Asset".into(), asset);

        let mut user = Entity {
            official_schema: Some(json!({"name": {"value": "HumanUser", "editable": false}})),
            javascript_schema: Some(json!({
                "name_underscored": "human_user",
                "name_pluralized_underscored": "human_users",
            })),
            ..Default::default()
        };
        user.fields.insert(
            "id".into(),
            scalar_field("id", "number", json!({"data_type": {"value": "number"}})),
        );
        user.fields.insert(
            "login".into(),
            scalar_field("login", "text", json!({"data_type": {"value": "text"}})),
        );
        user.fields.insert(
            "sg_status_list".into(),
            scalar_field(
                "sg_status_list",
                "status_list",
                json!({"data_type": {"value": "status_list"}}),
            ),
        );
        schema.entities.insert("HumanUser".into(), user);

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.sqlite");
        schema.write(&path).unwrap();
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute_batch(
            "INSERT INTO \"Asset\" (id, code) VALUES (1, 'hero');
             INSERT INTO \"HumanUser\" (id, login, sg_status_list) VALUES (7, 'alice', 'act');",
        )
        .unwrap();

        let database = Database::file(path);
        let key =
            crate::rest_api::secrets::secret(&database, crate::rest_api::secrets::JWT_KEY).unwrap();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        let token = crate::rest_api::jwt::sign(
            &key,
            &json!({
                "jti": "test-jti",
                "iss": "localhost",
                "aud": "localhost",
                "iat": now,
                "exp": now + 600,
                "user": {"type": "HumanUser", "id": 7},
                "sudo_as_login": null,
                "auth_type": "login",
                "session_uuid": null,
                "fake_sg_name": "alice",
            }),
        )
        .unwrap();
        let app = crate::app(
            Arc::new(RwLock::new(schema)),
            database,
            ServerOptions::default(),
        );
        (app, dir, token)
    }

    /// Issue a signed upload URL for record, URL field, image, and filmstrip_image paths.
    #[tokio::test]
    async fn start_upload_returns_signed_url_and_expected_upload_types() {
        let (app, _file, token) = test_app();
        for (path, filename, expected_type) in [
            (
                "/api/v1.1/entity/assets/1/_upload?filename=a.txt",
                "a.txt",
                "Attachment",
            ),
            (
                "/api/v1.1/entity/assets/1/sg_creative_brief/_upload?filename=b.txt",
                "b.txt",
                "Attachment",
            ),
            (
                "/api/v1.1/entity/assets/1/image/_upload?filename=thumb.png",
                "thumb.png",
                "Thumbnail",
            ),
            (
                "/api/v1.1/entity/assets/1/filmstrip_image/_upload?filename=strip.png",
                "strip.png",
                "Thumbnail",
            ),
        ] {
            let response = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method(Method::GET)
                        .uri(path)
                        .header(header::HOST, "127.0.0.1:8080")
                        .header(header::AUTHORIZATION, format!("Bearer {token}"))
                        .header(header::ACCEPT, "application/json")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK, "{path}");
            let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            let body: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(body["data"]["upload_type"], expected_type);
            assert_eq!(body["data"]["storage_service"], "sg");
            assert_eq!(body["data"]["original_filename"], filename);
            assert_eq!(body["data"]["multipart_upload"], false);
            assert!(body["data"]["upload_id"].is_null());
            let upload_link = body["links"]["upload"].as_str().unwrap();
            assert!(upload_link.starts_with("http://127.0.0.1:8080/api/v1.1/entity/assets/1/"));
            assert!(upload_link.contains("signature="));
            assert!(upload_link.contains("user_id=7"));
            assert!(upload_link.contains("user_type=HumanUser"));
        }
    }

    /// Return the reference faults for missing filename, non-file fields, unknown fields, and multipart.
    #[tokio::test]
    async fn start_upload_faults_and_multipart_rejections() {
        let (app, _file, token) = test_app();

        // Missing filename
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/api/v1.1/entity/assets/1/_upload")
                    .header(header::AUTHORIZATION, format!("Bearer {token}"))
                    .header(header::ACCEPT, "application/json")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let body: Value = serde_json::from_slice(
            &axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(
            body["errors"][0]["source"]["filename"],
            json!(["filename is missing"])
        );

        // Non-file field
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/api/v1.1/entity/assets/1/code/_upload?filename=a.txt")
                    .header(header::AUTHORIZATION, format!("Bearer {token}"))
                    .header(header::ACCEPT, "application/json")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let body: Value = serde_json::from_slice(
            &axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(
            body["errors"][0]["title"],
            "Field code isn't a data type that accepts uploads."
        );

        // Multipart start rejection
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/api/v1.1/entity/assets/1/_upload?filename=a.txt&multipart_upload=true")
                    .header(header::AUTHORIZATION, format!("Bearer {token}"))
                    .header(header::ACCEPT, "application/json")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let body: Value = serde_json::from_slice(
            &axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(
            body["errors"][0]["source"]["multipart_upload"],
            "not supported for this storage service (sg)."
        );

        // GET .../multipart
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/api/v1.1/entity/assets/1/_upload/multipart")
                    .header(header::AUTHORIZATION, format!("Bearer {token}"))
                    .header(header::ACCEPT, "application/json")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let body: Value = serde_json::from_slice(
            &axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(body["errors"][0]["id"], 1);
        assert_eq!(body["errors"][0]["title"], "S3 uploads are not enabled.");

        // POST .../multipart_abort with empty body lists all missing keys
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/v1.1/entity/assets/1/_upload/multipart_abort")
                    .header(header::AUTHORIZATION, format!("Bearer {token}"))
                    .header(header::CONTENT_TYPE, "application/json")
                    .header(header::ACCEPT, "application/json")
                    .body(Body::from("{}"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let body: Value = serde_json::from_slice(
            &axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(body["errors"][0]["title"], "Request Parameters invalid.");
        assert_eq!(
            body["errors"][0]["source"]["upload_id"],
            json!(["upload_id is missing"])
        );

        // POST .../multipart_abort with all required keys returns S3 abort failure
        let response = app
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/v1.1/entity/assets/1/_upload/multipart_abort")
                    .header(header::AUTHORIZATION, format!("Bearer {token}"))
                    .header(header::CONTENT_TYPE, "application/json")
                    .header(header::ACCEPT, "application/json")
                    .body(Body::from(
                        json!({
                            "timestamp": "2026-12-07T00:00:00Z",
                            "upload_type": "Attachment",
                            "upload_id": "abc",
                            "storage_service": "sg",
                            "original_filename": "a.txt",
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let body: Value = serde_json::from_slice(
            &axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(body["errors"][0]["id"], 1);
        assert_eq!(
            body["errors"][0]["title"],
            "Failed to abort S3 multipart upload"
        );
    }
}
