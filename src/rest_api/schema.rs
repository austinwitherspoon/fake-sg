//! REST schema endpoints (`/schema`, `/schema/{entity}`, and `/schema/{entity}/fields[/{field}]`).

use axum::{
    http::{StatusCode, header},
    response::{IntoResponse, Response},
};
use serde_json::{Map, Value, json};

use crate::{
    preferences::SitePreferences,
    shotgun_api::{OpContext, op_schema_entity_read, op_schema_field_read},
};

use super::{error::RestError, inflect, run_op};

/// Render a dry-validation parameter error (`400`, code `103`).
fn parameter_invalid(source: Value, content_type: &'static str, head: bool) -> Response {
    RestError {
        status: StatusCode::BAD_REQUEST,
        code: 103,
        title: "Request Parameters invalid.".into(),
        source,
        detail: Value::Null,
        id: None,
        crud_error_uuid: false,
    }
    .render(content_type, head)
}

/// Render a JSON response with an empty body for `HEAD` requests.
fn json_response(
    status: StatusCode,
    content_type: &'static str,
    head: bool,
    body: Value,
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

/// Parse an optional integer `project_id` query parameter.
fn parse_project_id(query: Option<&str>) -> Result<Option<i64>, Value> {
    let Some(query) = query else {
        return Ok(None);
    };
    let mut raw = None;
    for (key, value) in form_urlencoded::parse(query.as_bytes()) {
        if key == "project_id" {
            raw = Some(value.into_owned());
        }
    }
    let Some(raw) = raw else {
        return Ok(None);
    };
    if raw.is_empty() {
        return Ok(None);
    }
    raw.parse::<i64>()
        .map(Some)
        .map_err(|_| json!({"project_id": ["project_id must be an integer"]}))
}

/// Append `?project_id=N` to a schema self link when `project_id` was supplied.
fn schema_self_link(base: String, project_id: Option<i64>) -> String {
    match project_id {
        Some(id) => format!("{base}?project_id={id}"),
        None => base,
    }
}

/// Build the `project_entity` argument expected by `schema_ops` when `project_id` is present.
fn project_params(project_id: Option<i64>) -> Map<String, Value> {
    let mut params = Map::new();
    if let Some(id) = project_id {
        params.insert(
            "project_entity".into(),
            json!({"type": "Project", "id": id}),
        );
    }
    params
}

/// Resolve a REST entity path segment against the site schema and preferences.
fn resolve_segment(context: &OpContext, segment: &str) -> Option<String> {
    let schema = context.schema.read().unwrap_or_else(|e| e.into_inner());
    let prefs = context
        .database
        .open_read_only()
        .ok()
        .and_then(|conn| SitePreferences::load(&conn).ok())
        .unwrap_or_default();
    inflect::resolve_entity_type(&schema, &prefs, segment).map(str::to_owned)
}

/// Handle `GET /schema` with optional `project_id`.
pub(super) async fn list_entities(
    prefix: &'static str,
    query: Option<&str>,
    context: OpContext,
    content_type: &'static str,
    head: bool,
) -> Response {
    let project_id = match parse_project_id(query) {
        Ok(id) => id,
        Err(source) => return parameter_invalid(source, content_type, head),
    };
    let params = Value::Object(project_params(project_id));
    let data = match run_op(context, content_type, head, move |ctx| {
        op_schema_entity_read(ctx, Some(&params))
    })
    .await
    {
        Ok(value) => value,
        Err(response) => return response,
    };
    let self_link = schema_self_link(format!("{prefix}/schema"), project_id);
    json_response(
        StatusCode::OK,
        content_type,
        head,
        json!({"data": data, "links": {"self": self_link}}),
    )
}

/// Handle `GET /schema/{entity}` keeping the caller's entity path segment in `links.self`.
pub(super) async fn get_entity(
    prefix: &'static str,
    segment: &str,
    query: Option<&str>,
    context: OpContext,
    content_type: &'static str,
    head: bool,
) -> Response {
    let project_id = match parse_project_id(query) {
        Ok(id) => id,
        Err(source) => return parameter_invalid(source, content_type, head),
    };
    let Some(entity_type) = resolve_segment(&context, segment) else {
        return super::error::unknown_entity_type(segment).render(content_type, head);
    };
    let params = Value::Object(project_params(project_id));
    let entities = match run_op(context, content_type, head, move |ctx| {
        op_schema_entity_read(ctx, Some(&params))
    })
    .await
    {
        Ok(value) => value,
        Err(response) => return response,
    };
    let Some(data) = entities.get(&entity_type).cloned() else {
        return super::error::unknown_entity_type(segment).render(content_type, head);
    };
    let self_link = schema_self_link(format!("{prefix}/schema/{segment}"), project_id);
    json_response(
        StatusCode::OK,
        content_type,
        head,
        json!({"data": data, "links": {"self": self_link}}),
    )
}

/// Return the reference's 404 fault for an unknown schema field.
fn unknown_field_error(
    entity_type: &str,
    field: &str,
    content_type: &'static str,
    head: bool,
) -> Response {
    RestError {
        status: StatusCode::NOT_FOUND,
        code: 103,
        title: "Not Found".into(),
        source: Value::Null,
        detail: json!(format!("Field '{entity_type}.{field}' does not exist.")),
        id: None,
        crud_error_uuid: false,
    }
    .render(content_type, head)
}

/// Handle `GET /schema/{entity}/fields` with optional `project_id`.
pub(super) async fn list_fields(
    prefix: &'static str,
    segment: &str,
    query: Option<&str>,
    context: OpContext,
    content_type: &'static str,
    head: bool,
) -> Response {
    let project_id = match parse_project_id(query) {
        Ok(id) => id,
        Err(source) => return parameter_invalid(source, content_type, head),
    };
    let Some(entity_type) = resolve_segment(&context, segment) else {
        return super::error::unknown_entity_type(segment).render(content_type, head);
    };
    let mut params = project_params(project_id);
    params.insert("type".into(), json!(entity_type));
    let params = Value::Object(params);
    let data = match run_op(context, content_type, head, move |ctx| {
        op_schema_field_read(ctx, Some(&params))
    })
    .await
    {
        Ok(value) => value,
        Err(response) => return response,
    };
    let self_link = schema_self_link(format!("{prefix}/schema/{segment}/fields"), project_id);
    json_response(
        StatusCode::OK,
        content_type,
        head,
        json!({"data": data, "links": {"self": self_link}}),
    )
}

/// Handle `GET /schema/{entity}/fields/{field}` with optional `project_id`.
pub(super) async fn get_field(
    prefix: &'static str,
    segment: &str,
    field_name: &str,
    query: Option<&str>,
    context: OpContext,
    content_type: &'static str,
    head: bool,
) -> Response {
    let project_id = match parse_project_id(query) {
        Ok(id) => id,
        Err(source) => return parameter_invalid(source, content_type, head),
    };
    let Some(entity_type) = resolve_segment(&context, segment) else {
        return super::error::unknown_entity_type(segment).render(content_type, head);
    };
    let field_exists = {
        let schema = context.schema.read().unwrap_or_else(|e| e.into_inner());
        schema
            .entities
            .get(&entity_type)
            .is_some_and(|entity| entity.fields.contains_key(field_name))
    };
    if !field_exists {
        return unknown_field_error(&entity_type, field_name, content_type, head);
    }
    let mut params = project_params(project_id);
    params.insert("type".into(), json!(entity_type));
    params.insert("field_name".into(), json!(field_name));
    let params = Value::Object(params);
    let fields = match run_op(context, content_type, head, move |ctx| {
        op_schema_field_read(ctx, Some(&params))
    })
    .await
    {
        Ok(value) => value,
        Err(response) => return response,
    };
    let Some(data) = fields.get(field_name).cloned() else {
        return unknown_field_error(&entity_type, field_name, content_type, head);
    };
    let self_link = schema_self_link(
        format!("{prefix}/schema/{segment}/fields/{field_name}"),
        project_id,
    );
    json_response(
        StatusCode::OK,
        content_type,
        head,
        json!({"data": data, "links": {"self": self_link}}),
    )
}

#[cfg(test)]
mod tests {
    //! Verify REST schema entity and field endpoints through the full router.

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

    /// Build a temporary site with Project and Asset schema metadata and a bearer token.
    async fn test_app() -> (axum::Router, String, tempfile::NamedTempFile) {
        let file = tempfile::NamedTempFile::new().unwrap();
        let connection = rusqlite::Connection::open(file.path()).unwrap();
        connection
            .execute_batch(
                "CREATE TABLE \"Project\" (id INTEGER PRIMARY KEY, name TEXT);
                 CREATE TABLE \"Asset\" (id INTEGER PRIMARY KEY, code TEXT);
                 INSERT INTO \"Project\" VALUES (1, 'Demo');",
            )
            .unwrap();
        drop(connection);

        let mut schema = Schema::default();
        let mut project = Entity {
            official_schema: Some(json!({
                "name": {"value": "Project", "editable": false},
                "visible": {"value": true, "editable": false}
            })),
            javascript_schema: Some(json!({
                "name_underscored": "project",
                "name_pluralized_underscored": "projects"
            })),
            ..Default::default()
        };
        project.fields.insert(
            "id".into(),
            Field {
                display_column_id: None,
                data_type: FieldType::new("number", Metadata::default()).unwrap(),
                display_name: Some("Id".into()),
                description: None,
                storage: FieldStorage::Scalar("id".into()),
            },
        );
        schema.entities.insert("Project".into(), project);

        let mut asset = Entity {
            official_schema: Some(json!({
                "name": {"value": "Asset", "editable": false},
                "visible": {"value": true, "editable": false}
            })),
            javascript_schema: Some(json!({
                "name_underscored": "asset",
                "name_pluralized_underscored": "assets"
            })),
            ..Default::default()
        };
        asset.fields.insert(
            "code".into(),
            Field {
                display_column_id: None,
                data_type: FieldType::new(
                    "text",
                    Metadata {
                        official: Some(json!({
                            "name": {"value": "Asset Name", "editable": true},
                            "description": {"value": "", "editable": true},
                            "custom_metadata": {"value": "", "editable": true},
                            "entity_type": {"value": "Asset", "editable": false},
                            "data_type": {"value": "text", "editable": false},
                            "editable": {"value": true, "editable": false},
                            "mandatory": {"value": false, "editable": false},
                            "unique": {"value": false, "editable": true},
                            "properties": {"default_value": {"value": null, "editable": true}},
                            "visible": {"value": true, "editable": true},
                            "ui_value_displayable": {"value": true, "editable": false}
                        })),
                        ..Default::default()
                    },
                )
                .unwrap(),
                display_name: Some("Asset Name".into()),
                description: Some(String::new()),
                storage: FieldStorage::Scalar("code".into()),
            },
        );
        schema.entities.insert("Asset".into(), asset);

        let app = crate::app(
            std::sync::Arc::new(std::sync::RwLock::new(schema)),
            Database::file(file.path().to_owned()),
            ServerOptions::default(),
        );
        let token_response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/v1.1/auth/access_token")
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
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        let bearer = format!("Bearer {}", body["access_token"].as_str().unwrap());
        (app, bearer, file)
    }

    /// `GET /schema` and `GET /schema/{entity}` keep the given path and validate `project_id`.
    #[tokio::test]
    async fn schema_entity_endpoints_keep_path_and_validate_project_id() {
        let (app, bearer, _file) = test_app().await;

        let list = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/api/v1.1/schema")
                    .header(header::ACCEPT, "application/json")
                    .header(header::AUTHORIZATION, &bearer)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(list.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(list.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["links"]["self"], "/api/v1.1/schema");
        assert_eq!(body["data"]["Asset"]["name"]["value"], "Asset");

        let single = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/api/v1.1/schema/Assets?project_id=1")
                    .header(header::ACCEPT, "application/json")
                    .header(header::AUTHORIZATION, &bearer)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(single.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(single.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(
            body["links"]["self"],
            "/api/v1.1/schema/Assets?project_id=1"
        );
        assert_eq!(body["data"]["name"]["value"], "Asset");

        let bad_project = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/api/v1.1/schema?project_id=abc")
                    .header(header::ACCEPT, "application/json")
                    .header(header::AUTHORIZATION, &bearer)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(bad_project.status(), StatusCode::BAD_REQUEST);
        let bytes = axum::body::to_bytes(bad_project.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(
            body["errors"][0]["source"],
            json!({"project_id": ["project_id must be an integer"]})
        );

        let unknown = app
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/api/v1.1/schema/nonsense")
                    .header(header::ACCEPT, "application/json")
                    .header(header::AUTHORIZATION, &bearer)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unknown.status(), StatusCode::NOT_FOUND);
        let bytes = axum::body::to_bytes(unknown.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(
            body["errors"][0]["detail"],
            "Entity type 'nonsense' does not exist."
        );
    }

    /// `GET /schema/{entity}/fields[/{field}]` returns field records, honors `project_id`, and 404s unknown fields.
    #[tokio::test]
    async fn schema_field_read_endpoints_return_records_and_404_missing_fields() {
        let (app, bearer, _file) = test_app().await;

        let list = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/api/v1.1/schema/assets/fields?project_id=1")
                    .header(header::ACCEPT, "application/json")
                    .header(header::AUTHORIZATION, &bearer)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(list.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(list.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(
            body["links"]["self"],
            "/api/v1.1/schema/assets/fields?project_id=1"
        );
        assert_eq!(body["data"]["code"]["data_type"]["value"], "text");

        let single = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/api/v1.1/schema/assets/fields/code")
                    .header(header::ACCEPT, "application/json")
                    .header(header::AUTHORIZATION, &bearer)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(single.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(single.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["links"]["self"], "/api/v1.1/schema/assets/fields/code");
        assert_eq!(body["data"]["entity_type"]["value"], "Asset");

        let missing = app
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/api/v1.1/schema/assets/fields/nope")
                    .header(header::ACCEPT, "application/json")
                    .header(header::AUTHORIZATION, &bearer)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(missing.status(), StatusCode::NOT_FOUND);
        let bytes = axum::body::to_bytes(missing.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["errors"][0]["code"], 103);
        assert_eq!(
            body["errors"][0]["detail"],
            "Field 'Asset.nope' does not exist."
        );
    }
}
