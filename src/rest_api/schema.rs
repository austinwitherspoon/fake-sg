//! REST schema endpoints (`/schema`, `/schema/{entity}`, and `/schema/{entity}/fields[/{field}]`).

use axum::{
    http::{StatusCode, header},
    response::{IntoResponse, Response},
};
use serde_json::{Map, Value, json};

use crate::{
    preferences::SitePreferences,
    shotgun_api::{
        OpContext, op_schema_entity_read, op_schema_field_create, op_schema_field_delete,
        op_schema_field_read, op_schema_field_revive, op_schema_field_update,
    },
};

/// Creatable field data types accepted by `POST /schema/{entity}/fields`.
const CREATABLE_DATA_TYPES: &[&str] = &[
    "checkbox",
    "color",
    "currency",
    "date",
    "date_time",
    "duration",
    "entity",
    "float",
    "footage",
    "list",
    "multi_entity",
    "number",
    "percent",
    "status_list",
    "text",
    "timecode",
    "url",
];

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

/// Handle `POST /schema/{entity}/fields` returning 201 and a `name_underscored` self link.
pub(super) async fn create_field(
    prefix: &'static str,
    segment: &str,
    context: OpContext,
    body: &[u8],
    content_type: &'static str,
) -> Response {
    let Some(entity_type) = resolve_segment(&context, segment) else {
        return super::error::unknown_entity_type(segment).render(content_type, false);
    };
    let Ok(Value::Object(object)) = serde_json::from_slice::<Value>(body) else {
        return parameter_invalid(json!({"body": ["Invalid JSON body"]}), content_type, false);
    };
    let mut errors = Map::new();
    let data_type = match object.get("data_type").and_then(Value::as_str) {
        None => {
            errors.insert("data_type".into(), json!(["data_type is missing"]));
            None
        }
        Some(kind) if CREATABLE_DATA_TYPES.contains(&kind) => Some(kind.to_owned()),
        Some(_) => {
            errors.insert("data_type".into(), json!(["data_type is not valid"]));
            None
        }
    };
    let properties = match object.get("properties") {
        None => {
            errors.insert("properties".into(), json!(["properties is missing"]));
            None
        }
        Some(Value::Array(items)) => Some(items.clone()),
        Some(_) => {
            errors.insert("properties".into(), json!(["properties must be an array"]));
            None
        }
    };
    if !errors.is_empty() {
        return parameter_invalid(Value::Object(errors), content_type, false);
    }
    let underscored = {
        let schema = context.schema.read().unwrap_or_else(|e| e.into_inner());
        schema
            .entities
            .get(&entity_type)
            .and_then(|e| e.name_underscored())
            .map(str::to_owned)
            .unwrap_or_else(|| entity_type.to_ascii_lowercase())
    };
    let properties = properties.expect("validated properties");
    let has_name = properties.iter().any(|item| {
        item.as_object()
            .and_then(|obj| obj.get("property_name"))
            .and_then(Value::as_str)
            == Some("name")
    });
    if !has_name {
        return RestError {
            status: StatusCode::BAD_REQUEST,
            code: 103,
            title: "API schema_field_create() missing required 'properties' [\"name\"]".into(),
            source: json!({}),
            detail: Value::Null,
            id: None,
            crud_error_uuid: false,
        }
        .render(content_type, false);
    }
    let create_params = json!({
        "type": entity_type,
        "data_type": data_type.expect("validated data_type"),
        "properties": Value::Array(properties),
    });
    let entity_for_read = entity_type.clone();
    let result = match run_op(context, content_type, false, move |ctx| {
        let field_name = op_schema_field_create(ctx, Some(&create_params), None)?;
        let Some(field_name) = field_name.as_str().map(str::to_owned) else {
            return Ok(json!({"field_name": "", "data": Value::Null}));
        };
        let read_params = json!({"type": entity_for_read, "field_name": field_name});
        let fields = op_schema_field_read(ctx, Some(&read_params))?;
        let data = fields.get(&field_name).cloned().unwrap_or(Value::Null);
        Ok(json!({"field_name": field_name, "data": data}))
    })
    .await
    {
        Ok(value) => value,
        Err(response) => return response,
    };
    let field_name = result["field_name"].as_str().unwrap_or_default();
    let self_link = format!("{prefix}/schema/{underscored}/fields/{field_name}");
    json_response(
        StatusCode::CREATED,
        content_type,
        false,
        json!({"data": result["data"], "links": {"self": self_link}}),
    )
}

/// Handle `PUT /schema/{entity}/fields/{field}` returning 200 with the updated field record.
pub(super) async fn update_field(
    prefix: &'static str,
    segment: &str,
    field_name: &str,
    context: OpContext,
    body: &[u8],
    content_type: &'static str,
) -> Response {
    let Some(entity_type) = resolve_segment(&context, segment) else {
        return super::error::unknown_entity_type(segment).render(content_type, false);
    };
    let field_exists = {
        let schema = context.schema.read().unwrap_or_else(|e| e.into_inner());
        schema
            .entities
            .get(&entity_type)
            .is_some_and(|entity| entity.fields.contains_key(field_name))
    };
    if !field_exists {
        return unknown_field_error(&entity_type, field_name, content_type, false);
    }
    let Ok(Value::Object(object)) = serde_json::from_slice::<Value>(body) else {
        return parameter_invalid(json!({"body": ["Invalid JSON body"]}), content_type, false);
    };
    let properties = match object.get("properties") {
        None => {
            return parameter_invalid(
                json!({"properties": ["properties is missing"]}),
                content_type,
                false,
            );
        }
        Some(Value::Array(items)) => items.clone(),
        Some(_) => {
            return parameter_invalid(
                json!({"properties": ["properties must be an array"]}),
                content_type,
                false,
            );
        }
    };
    let mut update_params = Map::new();
    update_params.insert("type".into(), json!(entity_type));
    update_params.insert("field_name".into(), json!(field_name));
    update_params.insert("properties".into(), Value::Array(properties));
    if let Some(project_id) = object.get("project_id").and_then(Value::as_i64) {
        update_params.insert(
            "project_entity".into(),
            json!({"type": "Project", "id": project_id}),
        );
    }
    let update_params = Value::Object(update_params);
    let read_params = json!({"type": entity_type, "field_name": field_name});
    let field_for_read = field_name.to_owned();
    let data = match run_op(context, content_type, false, move |ctx| {
        op_schema_field_update(ctx, Some(&update_params), None)?;
        let fields = op_schema_field_read(ctx, Some(&read_params))?;
        Ok(fields.get(&field_for_read).cloned().unwrap_or(Value::Null))
    })
    .await
    {
        Ok(value) => value,
        Err(response) => return response,
    };
    let self_link = format!("{prefix}/schema/{segment}/fields/{field_name}");
    json_response(
        StatusCode::OK,
        content_type,
        false,
        json!({"data": data, "links": {"self": self_link}}),
    )
}

/// Handle `DELETE /schema/{entity}/fields/{field}` returning 204, then 404 on repeat.
pub(super) async fn delete_field(
    segment: &str,
    field_name: &str,
    context: OpContext,
    content_type: &'static str,
) -> Response {
    let Some(entity_type) = resolve_segment(&context, segment) else {
        return super::error::unknown_entity_type(segment).render(content_type, false);
    };
    let field_exists = {
        let schema = context.schema.read().unwrap_or_else(|e| e.into_inner());
        schema
            .entities
            .get(&entity_type)
            .is_some_and(|entity| entity.fields.contains_key(field_name))
    };
    if !field_exists {
        return unknown_field_error(&entity_type, field_name, content_type, false);
    }
    let params = json!({"type": entity_type, "field_name": field_name});
    if let Err(response) = run_op(context, content_type, false, move |ctx| {
        op_schema_field_delete(ctx, Some(&params), None)
    })
    .await
    {
        return response;
    }
    StatusCode::NO_CONTENT.into_response()
}

/// Handle `POST /schema/{entity}/fields/{field}?revive=true` returning 204.
pub(super) async fn revive_field(
    segment: &str,
    field_name: &str,
    query: Option<&str>,
    context: OpContext,
    content_type: &'static str,
) -> Response {
    let revive_value = query.and_then(|query| {
        form_urlencoded::parse(query.as_bytes())
            .filter(|(key, _)| key == "revive")
            .map(|(_, value)| value.into_owned())
            .last()
    });
    match revive_value.as_deref() {
        None => {
            return parameter_invalid(
                json!({"revive": ["revive is missing"]}),
                content_type,
                false,
            );
        }
        Some("true") => {}
        Some(_) => {
            return parameter_invalid(
                json!({"revive": ["revive must be true"]}),
                content_type,
                false,
            );
        }
    }
    let Some(entity_type) = resolve_segment(&context, segment) else {
        return super::error::unknown_entity_type(segment).render(content_type, false);
    };
    let field = field_name.to_owned();
    if let Err(response) = run_op(context, content_type, false, move |ctx| {
        op_schema_field_revive(ctx, &entity_type, &field)
    })
    .await
    {
        return response;
    }
    StatusCode::NO_CONTENT.into_response()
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
    async fn test_app() -> (axum::Router, String, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("schema.sqlite");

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
        project.fields.insert(
            "name".into(),
            Field {
                display_column_id: None,
                data_type: FieldType::new("text", Metadata::default()).unwrap(),
                display_name: Some("Name".into()),
                description: None,
                storage: FieldStorage::Scalar("name".into()),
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
            "id".into(),
            Field {
                display_column_id: None,
                data_type: FieldType::new("number", Metadata::default()).unwrap(),
                display_name: Some("Id".into()),
                description: None,
                storage: FieldStorage::Scalar("id".into()),
            },
        );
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
        schema.write(&path).unwrap();
        let connection = rusqlite::Connection::open(&path).unwrap();
        connection
            .execute("INSERT INTO \"Project\" (id, name) VALUES (1, 'Demo')", [])
            .unwrap();
        drop(connection);

        let app = crate::app(
            std::sync::Arc::new(std::sync::RwLock::new(schema)),
            Database::file(path),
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
        (app, bearer, dir)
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

    /// `POST /schema/{entity}/fields` returns 201 with `name_underscored` self link and validates inputs.
    #[tokio::test]
    async fn schema_field_create_returns_201_and_validates_type_and_name() {
        let (app, bearer, _file) = test_app().await;
        let post = |payload: Value| {
            let app = app.clone();
            let bearer = bearer.clone();
            async move {
                let response = app
                    .oneshot(
                        Request::builder()
                            .method(Method::POST)
                            .uri("/api/v1.1/schema/assets/fields")
                            .header(header::ACCEPT, "application/json")
                            .header(header::CONTENT_TYPE, "application/json")
                            .header(header::AUTHORIZATION, &bearer)
                            .body(Body::from(payload.to_string()))
                            .unwrap(),
                    )
                    .await
                    .unwrap();
                let status = response.status();
                let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
                    .await
                    .unwrap();
                (status, serde_json::from_slice::<Value>(&bytes).unwrap())
            }
        };

        let (status, created) = post(json!({
            "data_type": "text",
            "properties": [{"property_name": "name", "value": "My Custom Field"}]
        }))
        .await;
        assert_eq!(status, StatusCode::CREATED);
        assert_eq!(
            created["links"]["self"],
            "/api/v1.1/schema/asset/fields/sg_my_custom_field"
        );
        assert_eq!(created["data"]["name"]["value"], "My Custom Field");
        assert_eq!(created["data"]["data_type"]["value"], "text");

        let (status, bad_type) = post(json!({
            "data_type": "bogus",
            "properties": [{"property_name": "name", "value": "Bad"}]
        }))
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(
            bad_type["errors"][0]["source"],
            json!({"data_type": ["data_type is not valid"]})
        );

        let (status, missing_name) = post(json!({
            "data_type": "text",
            "properties": []
        }))
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(
            missing_name["errors"][0]["title"],
            "API schema_field_create() missing required 'properties' [\"name\"]"
        );
    }

    /// `PUT /schema/{entity}/fields/{field}` updates field properties and reports invalid property faults.
    #[tokio::test]
    async fn schema_field_update_returns_200_and_reports_invalid_property() {
        let (app, bearer, _file) = test_app().await;
        let created = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/v1.1/schema/assets/fields")
                    .header(header::ACCEPT, "application/json")
                    .header(header::CONTENT_TYPE, "application/json")
                    .header(header::AUTHORIZATION, &bearer)
                    .body(Body::from(
                        json!({
                            "data_type": "text",
                            "properties": [{"property_name": "name", "value": "Editable Field"}]
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(created.status(), StatusCode::CREATED);

        let updated = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::PUT)
                    .uri("/api/v1.1/schema/assets/fields/sg_editable_field")
                    .header(header::ACCEPT, "application/json")
                    .header(header::CONTENT_TYPE, "application/json")
                    .header(header::AUTHORIZATION, &bearer)
                    .body(Body::from(
                        json!({
                            "properties": [{"property_name": "description", "value": "Updated desc"}]
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(updated.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(updated.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["data"]["description"]["value"], "Updated desc");
        assert_eq!(
            body["links"]["self"],
            "/api/v1.1/schema/assets/fields/sg_editable_field"
        );

        let invalid = app
            .oneshot(
                Request::builder()
                    .method(Method::PUT)
                    .uri("/api/v1.1/schema/assets/fields/sg_editable_field")
                    .header(header::ACCEPT, "application/json")
                    .header(header::CONTENT_TYPE, "application/json")
                    .header(header::AUTHORIZATION, &bearer)
                    .body(Body::from(
                        json!({
                            "properties": [{"property_name": "bogus", "value": "x"}]
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(invalid.status(), StatusCode::BAD_REQUEST);
        let bytes = axum::body::to_bytes(invalid.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert!(
            body["errors"][0]["title"]
                .as_str()
                .unwrap()
                .starts_with("API schema_field_update() invalid property 'bogus':")
        );
    }

    /// `DELETE /schema/{entity}/fields/{field}` returns 204 first, then 404 on a second delete.
    #[tokio::test]
    async fn schema_field_delete_returns_204_then_404() {
        let (app, bearer, _file) = test_app().await;
        let created = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/v1.1/schema/assets/fields")
                    .header(header::ACCEPT, "application/json")
                    .header(header::CONTENT_TYPE, "application/json")
                    .header(header::AUTHORIZATION, &bearer)
                    .body(Body::from(
                        json!({
                            "data_type": "text",
                            "properties": [{"property_name": "name", "value": "Disposable Field"}]
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(created.status(), StatusCode::CREATED);

        let first = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::DELETE)
                    .uri("/api/v1.1/schema/assets/fields/sg_disposable_field")
                    .header(header::ACCEPT, "application/json")
                    .header(header::AUTHORIZATION, &bearer)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(first.status(), StatusCode::NO_CONTENT);
        assert!(
            axum::body::to_bytes(first.into_body(), usize::MAX)
                .await
                .unwrap()
                .is_empty()
        );

        let second = app
            .oneshot(
                Request::builder()
                    .method(Method::DELETE)
                    .uri("/api/v1.1/schema/assets/fields/sg_disposable_field")
                    .header(header::ACCEPT, "application/json")
                    .header(header::AUTHORIZATION, &bearer)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(second.status(), StatusCode::NOT_FOUND);
        let bytes = axum::body::to_bytes(second.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["errors"][0]["code"], 103);
        assert_eq!(
            body["errors"][0]["detail"],
            "Field 'Asset.sg_disposable_field' does not exist."
        );
    }

    /// `POST /schema/{entity}/fields/{field}?revive=true` restores a deleted custom field and returns 204.
    #[tokio::test]
    async fn schema_field_revive_restores_deleted_field_and_validates_query() {
        let (app, bearer, _file) = test_app().await;
        let created = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/v1.1/schema/assets/fields")
                    .header(header::ACCEPT, "application/json")
                    .header(header::CONTENT_TYPE, "application/json")
                    .header(header::AUTHORIZATION, &bearer)
                    .body(Body::from(
                        json!({
                            "data_type": "text",
                            "properties": [{"property_name": "name", "value": "Revivable Field"}]
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(created.status(), StatusCode::CREATED);

        let deleted = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::DELETE)
                    .uri("/api/v1.1/schema/assets/fields/sg_revivable_field")
                    .header(header::ACCEPT, "application/json")
                    .header(header::AUTHORIZATION, &bearer)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(deleted.status(), StatusCode::NO_CONTENT);

        for (query, message) in [
            ("", "revive is missing"),
            ("?revive=false", "revive must be true"),
        ] {
            let response = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method(Method::POST)
                        .uri(format!(
                            "/api/v1.1/schema/assets/fields/sg_revivable_field{query}"
                        ))
                        .header(header::ACCEPT, "application/json")
                        .header(header::AUTHORIZATION, &bearer)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::BAD_REQUEST);
            let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            let body: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(body["errors"][0]["source"], json!({"revive": [message]}));
        }

        let revived = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/v1.1/schema/assets/fields/sg_revivable_field?revive=true")
                    .header(header::ACCEPT, "application/json")
                    .header(header::AUTHORIZATION, &bearer)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(revived.status(), StatusCode::NO_CONTENT);

        let read_back = app
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/api/v1.1/schema/assets/fields/sg_revivable_field")
                    .header(header::ACCEPT, "application/json")
                    .header(header::AUTHORIZATION, &bearer)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(read_back.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(read_back.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["data"]["name"]["value"], "Revivable Field");
    }
}
