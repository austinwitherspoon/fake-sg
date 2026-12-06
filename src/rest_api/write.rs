//! REST entity write endpoints (`POST`, `PUT`, `DELETE`, revive, and `_batch`).

use axum::{
    http::{StatusCode, header},
    response::{IntoResponse, Response},
};
use serde_json::{Map, Value, json};

use crate::{
    schema::{FieldType, Schema},
    shotgun_api::{OpContext, op_write},
};

use super::{error::RestError, run_op};

/// Resolve a REST entity path segment to a routable canonical entity type name.
pub(super) fn resolve_entity<'a>(schema: &'a Schema, segment: &str) -> Option<&'a str> {
    let normalized = normalize_entity_key(segment);
    for (name, entity) in &schema.entities {
        if entity.official_schema.is_none() {
            continue;
        }
        if name == segment {
            return Some(name.as_str());
        }
        if let Some(js) = entity.javascript_schema.as_ref() {
            if js
                .get("name_pluralized_underscored")
                .and_then(Value::as_str)
                == Some(segment)
                || js.get("name_underscored").and_then(Value::as_str) == Some(segment)
            {
                return Some(name.as_str());
            }
            if js
                .get("name_pluralized_underscored")
                .and_then(Value::as_str)
                .is_some_and(|value| normalize_entity_key(value) == normalized)
                || js
                    .get("name_underscored")
                    .and_then(Value::as_str)
                    .is_some_and(|value| normalize_entity_key(value) == normalized)
            {
                return Some(name.as_str());
            }
        }
        if normalize_entity_key(name) == normalized
            || normalize_entity_key(&format!("{name}s")) == normalized
        {
            return Some(name.as_str());
        }
    }
    None
}

/// Normalize an entity segment for case- and underscore-insensitive matching.
fn normalize_entity_key(value: &str) -> String {
    value
        .chars()
        .filter(|ch| *ch != '_')
        .flat_map(char::to_lowercase)
        .collect()
}

/// Return the canonical plural URL segment for an entity type.
pub(super) fn plural_path(schema: &Schema, entity_type: &str) -> String {
    schema
        .entities
        .get(entity_type)
        .and_then(|entity| entity.javascript_schema.as_ref())
        .and_then(|js| js.get("name_pluralized_underscored"))
        .and_then(Value::as_str)
        .map(str::to_owned)
        .unwrap_or_else(|| format!("{}s", entity_type.to_ascii_lowercase()))
}

/// Return the reference's 404 fault for an unknown entity path segment.
fn unknown_entity_error(segment: &str, content_type: &'static str) -> Response {
    RestError {
        status: StatusCode::NOT_FOUND,
        code: 103,
        title: "Not Found".into(),
        source: Value::Null,
        detail: json!(format!("Entity type '{segment}' does not exist.")),
        id: None,
        crud_error_uuid: false,
    }
    .render(content_type, false)
}

/// Convert a JSON object of field values into the engine's `{field_name, value}` list.
fn body_to_field_entries(object: &Map<String, Value>) -> Vec<Value> {
    object
        .iter()
        .map(|(name, value)| json!({"field_name": name, "value": value}))
        .collect()
}

/// Collect every field name defined in the schema for an entity type.
fn all_entity_fields(schema: &Schema, entity_type: &str) -> Vec<String> {
    schema
        .entities
        .get(entity_type)
        .map(|entity| entity.fields.keys().cloned().collect())
        .unwrap_or_default()
}

/// Split a flat engine record into a REST `{type, attributes, relationships, id, links}` object.
pub(super) fn record_envelope(
    schema: &Schema,
    prefix: &str,
    entity_type: &str,
    record: &Map<String, Value>,
) -> Value {
    let id = record.get("id").cloned().unwrap_or(Value::Null);
    let plural = plural_path(schema, entity_type);
    let self_link = format!("{prefix}/entity/{plural}/{id}");
    let entity = schema.entities.get(entity_type);
    let mut attributes = Map::new();
    let mut relationships = Map::new();

    if let Some(entity) = entity {
        for (field_name, field) in &entity.fields {
            if field_name == "id" || field_name == "type" {
                continue;
            }
            let Some(value) = record.get(field_name) else {
                continue;
            };
            insert_field(
                schema,
                prefix,
                &plural,
                &id,
                field_name,
                &field.data_type,
                value.clone(),
                &mut attributes,
                &mut relationships,
            );
        }
    }
    for (field_name, value) in record {
        if field_name == "id"
            || field_name == "type"
            || attributes.contains_key(field_name)
            || relationships.contains_key(field_name)
        {
            continue;
        }
        attributes.insert(field_name.clone(), value.clone());
    }

    let mut data = Map::new();
    data.insert("type".into(), json!(entity_type));
    data.insert("attributes".into(), Value::Object(attributes));
    data.insert("relationships".into(), Value::Object(relationships));
    data.insert("id".into(), id);
    data.insert("links".into(), json!({"self": self_link}));
    Value::Object(data)
}

/// Insert one projected field into either `attributes` or `relationships`.
#[allow(clippy::too_many_arguments)]
fn insert_field(
    schema: &Schema,
    prefix: &str,
    plural: &str,
    id: &Value,
    field_name: &str,
    data_type: &FieldType,
    value: Value,
    attributes: &mut Map<String, Value>,
    relationships: &mut Map<String, Value>,
) {
    match data_type {
        FieldType::Entity(_) => {
            let mut links = Map::new();
            links.insert(
                "self".into(),
                json!(format!(
                    "{prefix}/entity/{plural}/{id}/relationships/{field_name}"
                )),
            );
            if let Some(target) = value.as_object()
                && let (Some(target_type), Some(target_id)) = (
                    target.get("type").and_then(Value::as_str),
                    target.get("id").filter(|value| !value.is_null()),
                )
            {
                let target_plural = plural_path(schema, target_type);
                links.insert(
                    "related".into(),
                    json!(format!("{prefix}/entity/{target_plural}/{target_id}")),
                );
            }
            relationships.insert(
                field_name.to_owned(),
                json!({"data": value, "links": Value::Object(links)}),
            );
        }
        FieldType::MultiEntity(_) => {
            relationships.insert(
                field_name.to_owned(),
                json!({
                    "data": value,
                    "links": {"self": format!("{prefix}/entity/{plural}/{id}/relationships/{field_name}")},
                }),
            );
        }
        _ => {
            attributes.insert(field_name.to_owned(), value);
        }
    }
}

/// Handle `POST /entity/{entity}` by creating a record through the shared write engine.
pub(super) async fn create(
    prefix: &'static str,
    entity_path: &str,
    context: OpContext,
    body: &[u8],
    content_type: &'static str,
) -> Response {
    let (entity_type, return_fields) = {
        let schema = context.schema.read().unwrap_or_else(|e| e.into_inner());
        let Some(entity_type) = resolve_entity(&schema, entity_path).map(str::to_owned) else {
            return unknown_entity_error(entity_path, content_type);
        };
        let fields = all_entity_fields(&schema, &entity_type);
        (entity_type, fields)
    };
    let Ok(Value::Object(object)) = serde_json::from_slice::<Value>(body) else {
        return super::error::server_error(content_type);
    };
    let params = json!({
        "type": entity_type,
        "fields": body_to_field_entries(&object),
        "return_fields": return_fields,
    });
    let schema = context.schema.clone();
    let result = match run_op(context, content_type, false, move |ctx| {
        op_write(ctx, "create", Some(&params), None)
    })
    .await
    {
        Ok(value) => value,
        Err(response) => return response,
    };
    let Some(record) = result.as_object() else {
        return super::error::server_error(content_type);
    };
    let schema = schema.read().unwrap_or_else(|e| e.into_inner());
    let data = record_envelope(&schema, prefix, &entity_type, record);
    let mut envelope = Map::new();
    envelope.insert("data".into(), data);
    (
        StatusCode::CREATED,
        [(header::CONTENT_TYPE, content_type)],
        Value::Object(envelope).to_string(),
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    //! Verify REST entity write routes through the full application router.

    use axum::{
        body::Body,
        http::{HeaderValue, Method, Request, StatusCode, header},
    };
    use serde_json::{Value, json};
    use tower::ServiceExt;

    use crate::{
        ServerOptions,
        database::Database,
        schema::{Entity, Field, FieldStorage, FieldType, Metadata, Schema},
    };

    /// Build a minimal field definition for REST write tests.
    fn field(data_type: &str, storage: FieldStorage) -> Field {
        Field {
            display_column_id: None,
            data_type: FieldType::new(data_type, Metadata::default()).unwrap(),
            display_name: None,
            description: None,
            storage,
        }
    }

    /// Create a temporary SQLite site with Project and Asset tables and a bearer token.
    async fn test_app() -> (axum::Router, String, tempfile::NamedTempFile) {
        let file = tempfile::NamedTempFile::new().unwrap();
        let connection = rusqlite::Connection::open(file.path()).unwrap();
        connection
            .execute_batch(
                "CREATE TABLE \"Project\" (id INTEGER PRIMARY KEY, name TEXT, cached_display_name TEXT);
                 CREATE TABLE \"Asset\" (
                     id INTEGER PRIMARY KEY,
                     code TEXT,
                     description TEXT,
                     project_type TEXT,
                     project_id INTEGER,
                     created_at TEXT,
                     updated_at TEXT
                 );
                 INSERT INTO \"Project\" VALUES (1, 'Demo', 'Demo');",
            )
            .unwrap();
        drop(connection);

        let mut schema = Schema::default();
        let mut project = Entity {
            official_schema: Some(json!({"name": {"value": "Project"}})),
            javascript_schema: Some(json!({
                "name_underscored": "project",
                "name_pluralized_underscored": "projects"
            })),
            ..Default::default()
        };
        project.fields.insert(
            "id".into(),
            field("number", FieldStorage::Scalar("id".into())),
        );
        project.fields.insert(
            "name".into(),
            field("text", FieldStorage::Scalar("name".into())),
        );
        project.fields.insert(
            "cached_display_name".into(),
            field("text", FieldStorage::Scalar("cached_display_name".into())),
        );
        schema.entities.insert("Project".into(), project);

        let mut asset = Entity {
            official_schema: Some(json!({"name": {"value": "Asset"}})),
            javascript_schema: Some(json!({
                "name_underscored": "asset",
                "name_pluralized_underscored": "assets"
            })),
            ..Default::default()
        };
        asset.fields.insert(
            "id".into(),
            field("number", FieldStorage::Scalar("id".into())),
        );
        asset.fields.insert(
            "code".into(),
            field("text", FieldStorage::Scalar("code".into())),
        );
        asset.fields.insert(
            "description".into(),
            field("text", FieldStorage::Scalar("description".into())),
        );
        asset.fields.insert(
            "project".into(),
            Field {
                display_column_id: None,
                data_type: FieldType::new(
                    "entity",
                    Metadata {
                        official: Some(
                            json!({"properties": {"valid_types": {"value": ["Project"]}}}),
                        ),
                        ..Default::default()
                    },
                )
                .unwrap(),
                display_name: None,
                description: None,
                storage: FieldStorage::EntityRef {
                    type_column: "project_type".into(),
                    id_column: "project_id".into(),
                },
            },
        );
        asset.fields.insert(
            "created_at".into(),
            field("date_time", FieldStorage::Scalar("created_at".into())),
        );
        asset.fields.insert(
            "updated_at".into(),
            field("date_time", FieldStorage::Scalar("updated_at".into())),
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

    /// Create returns 201 with no top-level links and uses the called version prefix.
    #[tokio::test]
    async fn post_entity_creates_record_with_201_and_no_top_level_links() {
        let (app, bearer, _file) = test_app().await;
        for (prefix, code) in [("/api/v1.1", "Hero"), ("/api/v1", "Prop")] {
            let response = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method(Method::POST)
                        .uri(format!("{prefix}/entity/assets"))
                        .header(header::HOST, "example.test")
                        .header(header::ACCEPT, "application/json")
                        .header(header::CONTENT_TYPE, "application/json")
                        .header(
                            header::AUTHORIZATION,
                            HeaderValue::from_str(&bearer).unwrap(),
                        )
                        .body(Body::from(
                            json!({"code": code, "project": {"type": "Project", "id": 1}})
                                .to_string(),
                        ))
                        .unwrap(),
                )
                .await
                .unwrap();
            let status = response.status();
            let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            assert_eq!(
                status,
                StatusCode::CREATED,
                "{}",
                String::from_utf8_lossy(&bytes)
            );
            let body: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(
                body.as_object().unwrap().keys().collect::<Vec<_>>(),
                vec!["data"]
            );
            let data = &body["data"];
            assert_eq!(data["type"], "Asset");
            let id = data["id"].as_i64().unwrap();
            assert_eq!(data["attributes"]["code"], code);
            assert_eq!(
                data["links"]["self"],
                format!("{prefix}/entity/assets/{id}")
            );
            assert_eq!(data["relationships"]["project"]["data"]["id"], 1);
            assert_eq!(
                data["relationships"]["project"]["links"]["self"],
                format!("{prefix}/entity/assets/{id}/relationships/project")
            );
            assert_eq!(
                data["relationships"]["project"]["links"]["related"],
                format!("{prefix}/entity/projects/1")
            );
        }

        let unknown = app
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/v1.1/entity/nonsense")
                    .header(header::ACCEPT, "application/json")
                    .header(header::CONTENT_TYPE, "application/json")
                    .header(header::AUTHORIZATION, &bearer)
                    .body(Body::from("{}"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unknown.status(), StatusCode::NOT_FOUND);
        let bytes = axum::body::to_bytes(unknown.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["errors"][0]["code"], 103);
        assert_eq!(
            body["errors"][0]["detail"],
            "Entity type 'nonsense' does not exist."
        );
    }
}
