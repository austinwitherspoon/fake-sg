//! REST `_summarize` and `_text_search` query endpoints.

use axum::{
    body::Bytes,
    http::{StatusCode, header},
    response::{IntoResponse, Response},
};
use serde_json::{Map, Value, json};

use crate::{
    preferences::SitePreferences,
    schema::FieldType,
    shotgun_api::{OpContext, op_rest_summarize, op_text_search},
};

use super::{
    entity::ReadFailure,
    error::RestError,
    inflect, run_op,
    search::{self, FilterMedia},
};

/// Summary types accepted by `POST /entity/{entity}/_summarize`.
const SUMMARY_TYPES: &[&str] = &[
    "record_count",
    "count",
    "sum",
    "maximum",
    "minimum",
    "average",
    "earliest",
    "latest",
    "percentage",
    "status_percentage",
    "status_percentage_as_float",
    "status_list",
    "checked",
    "unchecked",
];

/// Grouping types accepted by `POST /entity/{entity}/_summarize`.
const GROUPING_TYPES: &[&str] = &[
    "exact",
    "tens",
    "hundreds",
    "thousands",
    "tensofthousands",
    "hundredsofthousands",
    "millions",
    "day",
    "week",
    "month",
    "quarter",
    "year",
    "clustered_date",
    "oneday",
    "fivedays",
    "entitytype",
    "firstletter",
];

/// Render a dry-validation-style parameter error (`400`, code `103`).
fn parameter_invalid(source: Value, content_type: &'static str) -> Response {
    RestError {
        status: StatusCode::BAD_REQUEST,
        code: 103,
        title: "Request Parameters invalid.".into(),
        source,
        detail: Value::Null,
        id: None,
        crud_error_uuid: false,
    }
    .render(content_type, false)
}

/// Render a `ReadFailure` produced during filter translation.
fn render_failure(failure: ReadFailure, content_type: &'static str) -> Response {
    match failure {
        ReadFailure::Rest(error) => error.render(content_type, false),
        ReadFailure::Rendered(response) => response,
        ReadFailure::Server => super::error::server_error(content_type),
    }
}

/// Validated parameters extracted from a REST `_summarize` request body.
struct SummarizeInput<'a> {
    summary_fields: Vec<Value>,
    grouping: Option<Vec<Value>>,
    filters: &'a Value,
    include_archived: bool,
}

/// Validate `summary_fields`, `grouping`, and `filters` presence before media checks.
fn validate_summarize_body<'a>(
    body: &'a Map<String, Value>,
    entity_valid: bool,
) -> Result<SummarizeInput<'a>, Value> {
    let mut errors = Map::new();
    if !entity_valid {
        errors.insert("entity".into(), json!(["entity is not valid"]));
    }
    let filters = match body.get("filters") {
        Some(filters) => Some(filters),
        None => {
            errors.insert("filters".into(), json!(["filters is missing"]));
            None
        }
    };
    let mut summary_fields = Vec::new();
    match body.get("summary_fields") {
        None => {
            errors.insert(
                "summary_fields".into(),
                json!(["summary_fields is missing"]),
            );
        }
        Some(Value::Array(items)) => {
            let mut item_errors = Map::new();
            for (index, item) in items.iter().enumerate() {
                let mut field_errors = Map::new();
                let Some(obj) = item.as_object() else {
                    field_errors.insert("field".into(), json!(["field is missing"]));
                    field_errors.insert("type".into(), json!(["type is missing"]));
                    item_errors.insert(index.to_string(), Value::Object(field_errors));
                    continue;
                };
                if obj
                    .get("field")
                    .and_then(Value::as_str)
                    .is_none_or(str::is_empty)
                {
                    field_errors.insert("field".into(), json!(["field is missing"]));
                }
                match obj.get("type").and_then(Value::as_str) {
                    None => {
                        field_errors.insert("type".into(), json!(["type is missing"]));
                    }
                    Some(kind) if SUMMARY_TYPES.contains(&kind) => {}
                    Some(_) => {
                        field_errors.insert(
                            "type".into(),
                            json!([format!("type must be one of: {}", SUMMARY_TYPES.join(", "))]),
                        );
                    }
                }
                if !field_errors.is_empty() {
                    item_errors.insert(index.to_string(), Value::Object(field_errors));
                } else {
                    summary_fields.push(item.clone());
                }
            }
            if !item_errors.is_empty() {
                errors.insert("summary_fields".into(), Value::Object(item_errors));
            }
        }
        Some(_) => {
            errors.insert(
                "summary_fields".into(),
                json!(["summary_fields must be an array"]),
            );
        }
    }

    let mut grouping = None;
    if let Some(raw_grouping) = body.get("grouping")
        && !raw_grouping.is_null()
    {
        match raw_grouping.as_array() {
            Some(items) => {
                let mut item_errors = Map::new();
                let mut normalized = Vec::with_capacity(items.len());
                for (index, item) in items.iter().enumerate() {
                    let mut group_errors = Map::new();
                    let Some(obj) = item.as_object() else {
                        group_errors.insert("field".into(), json!(["field is missing"]));
                        group_errors.insert("type".into(), json!(["type is missing"]));
                        item_errors.insert(index.to_string(), Value::Object(group_errors));
                        continue;
                    };
                    if obj
                        .get("field")
                        .and_then(Value::as_str)
                        .is_none_or(str::is_empty)
                    {
                        group_errors.insert("field".into(), json!(["field is missing"]));
                    }
                    match obj.get("type").and_then(Value::as_str) {
                        None => {
                            group_errors.insert("type".into(), json!(["type is missing"]));
                        }
                        Some(kind) if GROUPING_TYPES.contains(&kind) => {}
                        Some(_) => {
                            group_errors.insert(
                                "type".into(),
                                json!([format!(
                                    "type must be one of: {}",
                                    GROUPING_TYPES.join(", ")
                                )]),
                            );
                        }
                    }
                    let direction = match obj.get("direction") {
                        None | Some(Value::Null) => "asc",
                        Some(Value::String(dir)) if matches!(dir.as_str(), "asc" | "desc") => {
                            dir.as_str()
                        }
                        Some(_) => {
                            group_errors.insert(
                                "direction".into(),
                                json!(["direction must be one of: asc, desc"]),
                            );
                            "asc"
                        }
                    };
                    if !group_errors.is_empty() {
                        item_errors.insert(index.to_string(), Value::Object(group_errors));
                    } else {
                        let mut entry = obj.clone();
                        entry.insert("direction".into(), json!(direction));
                        normalized.push(Value::Object(entry));
                    }
                }
                if !item_errors.is_empty() {
                    errors.insert("grouping".into(), Value::Object(item_errors));
                } else {
                    grouping = Some(normalized);
                }
            }
            None => {
                errors.insert("grouping".into(), json!(["grouping must be an array"]));
            }
        }
    }

    if !errors.is_empty() {
        return Err(Value::Object(errors));
    }

    let include_archived = body
        .get("options")
        .and_then(Value::as_object)
        .and_then(|options| options.get("include_archived_projects"))
        .and_then(Value::as_bool)
        .unwrap_or(true);
    Ok(SummarizeInput {
        summary_fields,
        grouping,
        filters: filters.expect("filters validated"),
        include_archived,
    })
}

/// Handle `POST /entity/{entity}/_summarize` through the shared summarize engine.
pub(super) async fn summarize(
    context: OpContext,
    segment: &str,
    body: Bytes,
    media: Result<FilterMedia, Response>,
    content_type: &'static str,
) -> Response {
    let Ok(Value::Object(object)) = serde_json::from_slice::<Value>(&body) else {
        return super::error::server_error(content_type);
    };
    let resolved_entity = {
        let schema = context.schema.read().unwrap_or_else(|e| e.into_inner());
        let prefs = context
            .database
            .open_read_only()
            .ok()
            .and_then(|conn| SitePreferences::load(&conn).ok())
            .unwrap_or_default();
        inflect::resolve_entity_type(&schema, &prefs, segment).map(str::to_owned)
    };
    let input = match validate_summarize_body(&object, resolved_entity.is_some()) {
        Ok(input) => input,
        Err(source) => return parameter_invalid(source, content_type),
    };
    let media = match media {
        Ok(media) => media,
        Err(response) => return response,
    };
    let engine_filters = match search::engine_filters(input.filters, media) {
        Ok(filters) => filters,
        Err(failure) => return render_failure(failure, content_type),
    };
    let entity_type = resolved_entity.expect("validated entity");
    // REST leaves URL template fields out of the summaries instead of
    // refusing them as JSON-RPC does.
    let summary_fields = {
        let schema = context.schema.read().unwrap_or_else(|e| e.into_inner());
        let fields = schema
            .entities
            .get(&entity_type)
            .map(|entity| &entity.fields);
        input
            .summary_fields
            .into_iter()
            .filter(|item| {
                let name = item.get("field").and_then(Value::as_str);
                !name
                    .and_then(|name| fields?.get(name))
                    .is_some_and(|field| matches!(field.data_type, FieldType::UrlTemplate(_)))
            })
            .collect()
    };
    let mut params = Map::new();
    params.insert("type".into(), json!(entity_type));
    params.insert("filters".into(), engine_filters);
    params.insert("summaries".into(), Value::Array(summary_fields));
    if let Some(grouping) = input.grouping {
        params.insert("grouping".into(), Value::Array(grouping));
    }
    params.insert(
        "include_archived_projects".into(),
        json!(input.include_archived),
    );
    let params = Value::Object(params);

    let result = match run_op(context, content_type, false, move |ctx| {
        op_rest_summarize(ctx, Some(&params))
    })
    .await
    {
        Ok(value) => value,
        Err(response) => return response,
    };
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, content_type)],
        json!({"data": result}).to_string(),
    )
        .into_response()
}

/// Parse and validate optional `_text_search` `page` bounds (`size` in 1..=5000, `number` >= 1).
fn parse_text_search_page(body: &Map<String, Value>) -> Result<(usize, usize), Value> {
    let Some(page) = body.get("page") else {
        return Ok((500, 1));
    };
    if page.is_null() {
        return Ok((500, 1));
    }
    let Some(obj) = page.as_object() else {
        return Err(json!({"page": ["page must be a hash"]}));
    };
    let mut page_errors = Map::new();
    let mut size: usize = 500;
    if let Some(raw_size) = obj.get("size") {
        match raw_size
            .as_i64()
            .or_else(|| raw_size.as_f64().map(|v| v as i64))
            .or_else(|| raw_size.as_str().and_then(|s| s.parse::<i64>().ok()))
        {
            None => {
                page_errors.insert("size".into(), json!(["size must be an integer"]));
            }
            Some(v) if v <= 0 => {
                page_errors.insert("size".into(), json!(["size must be greater than 0"]));
            }
            Some(v) if v > 5000 => {
                page_errors.insert("size".into(), json!(["size must be less than 5000"]));
            }
            Some(v) => size = v as usize,
        }
    }
    let mut number: usize = 1;
    if let Some(raw_number) = obj.get("number") {
        match raw_number
            .as_i64()
            .or_else(|| raw_number.as_f64().map(|v| v as i64))
            .or_else(|| raw_number.as_str().and_then(|s| s.parse::<i64>().ok()))
        {
            None => {
                page_errors.insert("number".into(), json!(["number must be an integer"]));
            }
            Some(v) if v <= 0 => {
                page_errors.insert("number".into(), json!(["number must be greater than 0"]));
            }
            Some(v) => number = v as usize,
        }
    }
    if !page_errors.is_empty() {
        return Err(json!({"page": Value::Object(page_errors)}));
    }
    Ok((size, number))
}

/// Handle `POST /entity/_text_search` through the shared text-search engine.
pub(super) async fn text_search(
    prefix: &'static str,
    context: OpContext,
    body: Bytes,
    media: Result<FilterMedia, Response>,
    content_type: &'static str,
) -> Response {
    let Ok(Value::Object(object)) = serde_json::from_slice::<Value>(&body) else {
        return super::error::server_error(content_type);
    };
    let mut errors = Map::new();
    let text = match object.get("text").and_then(Value::as_str) {
        Some(text) => Some(text.to_owned()),
        None => {
            errors.insert("text".into(), json!(["text is missing"]));
            None
        }
    };
    let entity_types_map = match object.get("entity_types") {
        Some(Value::Object(map)) => Some(map),
        None => {
            errors.insert("entity_types".into(), json!(["entity_types is missing"]));
            None
        }
        Some(_) => {
            errors.insert(
                "entity_types".into(),
                json!(["entity_types must be a hash"]),
            );
            None
        }
    };
    let page = match parse_text_search_page(&object) {
        Ok(page) => Some(page),
        Err(Value::Object(page_err)) => {
            errors.extend(page_err);
            None
        }
        Err(_) => None,
    };
    if !errors.is_empty() {
        return parameter_invalid(Value::Object(errors), content_type);
    }
    let media = match media {
        Ok(media) => media,
        Err(response) => return response,
    };
    let mut translated_types = Map::new();
    for (etype, raw_filter) in entity_types_map.expect("validated entity_types") {
        let engine_filter = match search::engine_filters(raw_filter, media) {
            Ok(filter) => filter,
            Err(failure) => return render_failure(failure, content_type),
        };
        translated_types.insert(etype.clone(), engine_filter);
    }
    let (page_size, page_number) = page.expect("validated page");
    let max_results = page_size.saturating_mul(page_number);
    let params = json!({
        "text": text.expect("validated text"),
        "entity_types": Value::Object(translated_types),
        "max_results": max_results,
        "_fake_sg_rest": true,
    });
    let schema = context.schema.clone();
    let result = match run_op(context, content_type, false, move |ctx| {
        op_text_search(ctx, Some(&params))
    })
    .await
    {
        Ok(value) => value,
        Err(response) => return response,
    };
    let matches = result
        .get("matches")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let start = page_size.saturating_mul(page_number - 1);
    let schema = schema.read().unwrap_or_else(|e| e.into_inner());
    let mut items = Vec::new();
    for item in matches.into_iter().skip(start).take(page_size) {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let id = obj.get("id").cloned().unwrap_or(Value::Null);
        let entity_type = obj.get("type").and_then(Value::as_str).unwrap_or_default();
        let plural = schema
            .entities
            .get(entity_type)
            .and_then(|e| e.name_pluralized_underscored())
            .map(str::to_owned)
            .unwrap_or_else(|| format!("{}s", entity_type.to_ascii_lowercase()));
        let mut attrs = Map::new();
        attrs.insert(
            "name".into(),
            obj.get("name").cloned().unwrap_or(Value::Null),
        );
        attrs.insert(
            "links".into(),
            obj.get("links").cloned().unwrap_or_else(|| json!([])),
        );
        attrs.insert(
            "status".into(),
            obj.get("status").cloned().unwrap_or(Value::Null),
        );
        let mut entry = Map::new();
        entry.insert("id".into(), id.clone());
        entry.insert("type".into(), json!(entity_type));
        entry.insert("attributes".into(), Value::Object(attrs));
        entry.insert(
            "links".into(),
            json!({"self": format!("{prefix}/entity/{plural}/{id}")}),
        );
        items.push(Value::Object(entry));
    }
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, content_type)],
        json!({"data": items}).to_string(),
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    //! Verify REST `_summarize` validation, grouping, and aggregation through the router.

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

    /// Build a minimal scalar field for query tests.
    fn field(data_type: &str, column: &str) -> Field {
        Field {
            display_column_id: None,
            data_type: FieldType::new(data_type, Metadata::default()).unwrap(),
            display_name: None,
            description: None,
            storage: FieldStorage::Scalar(column.into()),
        }
    }

    /// Create a temporary site with Shots and return an authenticated router.
    async fn test_app() -> (axum::Router, String, tempfile::NamedTempFile) {
        let file = tempfile::NamedTempFile::new().unwrap();
        let connection = rusqlite::Connection::open(file.path()).unwrap();
        connection
            .execute_batch(
                "CREATE TABLE \"Shot\" (
                     id INTEGER PRIMARY KEY,
                     code TEXT,
                     cached_display_name TEXT,
                     sg_cut_duration INTEGER,
                     sg_status_list TEXT
                 );
                 INSERT INTO \"Shot\" VALUES (1, 'sh010', 'sh010', 10, 'ip');
                 INSERT INTO \"Shot\" VALUES (2, 'sh020', 'sh020', 25, 'ip');
                 INSERT INTO \"Shot\" VALUES (3, 'sh030', 'sh030', 15, 'fin');",
            )
            .unwrap();
        drop(connection);

        let mut schema = Schema::default();
        let mut shot = Entity {
            official_schema: Some(json!({"name": {"value": "Shot"}})),
            javascript_schema: Some(json!({
                "name_underscored": "shot",
                "name_pluralized_underscored": "shots"
            })),
            ..Default::default()
        };
        shot.fields.insert("id".into(), field("number", "id"));
        shot.fields.insert("code".into(), field("text", "code"));
        shot.fields.insert(
            "cached_display_name".into(),
            field("text", "cached_display_name"),
        );
        shot.fields
            .insert("sg_cut_duration".into(), field("number", "sg_cut_duration"));
        shot.fields.insert(
            "sg_status_list".into(),
            field("status_list", "sg_status_list"),
        );
        schema.entities.insert("Shot".into(), shot);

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

    /// Summarize returns `{"data": {summaries, groups}}` and validates enum trees.
    #[tokio::test]
    async fn summarize_aggregates_groups_and_validates_enums() {
        let (app, bearer, _file) = test_app().await;
        let post = |path: &str, payload: Value| {
            let app = app.clone();
            let bearer = bearer.clone();
            let path = path.to_owned();
            async move {
                let response = app
                    .oneshot(
                        Request::builder()
                            .method(Method::POST)
                            .uri(path)
                            .header(header::ACCEPT, "application/json")
                            .header(
                                header::CONTENT_TYPE,
                                "application/vnd+shotgun.api3_array+json",
                            )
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

        let (status, body) = post(
            "/api/v1.1/entity/shots/_summarize",
            json!({
                "filters": [],
                "summary_fields": [
                    {"field": "id", "type": "record_count"},
                    {"field": "sg_cut_duration", "type": "sum"},
                ],
                "grouping": [{"field": "sg_status_list", "type": "exact"}],
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["data"]["summaries"]["id"], 3);
        assert_eq!(body["data"]["summaries"]["sg_cut_duration"], 50);
        assert_eq!(body["data"]["groups"].as_array().unwrap().len(), 2);

        // Unknown entity reports `entity is not valid`.
        let (status, body) = post(
            "/api/v1.1/entity/no_such_entities/_summarize",
            json!({
                "filters": [],
                "summary_fields": [{"field": "id", "type": "record_count"}],
            }),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["errors"][0]["code"], 103);
        assert_eq!(
            body["errors"][0]["source"],
            json!({"entity": ["entity is not valid"]})
        );

        // Invalid summary type, grouping type, and direction report full enum lists.
        let (status, body) = post(
            "/api/v1.1/entity/shots/_summarize",
            json!({
                "filters": [],
                "summary_fields": [{"field": "id", "type": "bogus"}],
                "grouping": [{"field": "code", "type": "bogus", "direction": "sideways"}],
            }),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["errors"][0]["code"], 103);
        assert_eq!(body["errors"][0]["title"], "Request Parameters invalid.");
        assert!(
            body["errors"][0]["source"]["summary_fields"]["0"]["type"][0]
                .as_str()
                .unwrap()
                .starts_with("type must be one of: record_count, count, sum,")
        );
        assert!(
            body["errors"][0]["source"]["grouping"]["0"]["type"][0]
                .as_str()
                .unwrap()
                .starts_with("type must be one of: exact, tens, hundreds,")
        );
        assert_eq!(
            body["errors"][0]["source"]["grouping"]["0"]["direction"],
            json!(["direction must be one of: asc, desc"])
        );
    }

    /// `_text_search` maps engine matches to REST item envelopes with no pagination links.
    #[tokio::test]
    async fn text_search_maps_matches_without_pagination_links() {
        let (app, bearer, _file) = test_app().await;
        let response = app
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/v1.1/entity/_text_search")
                    .header(header::ACCEPT, "application/json")
                    .header(
                        header::CONTENT_TYPE,
                        "application/vnd+shotgun.api3_array+json",
                    )
                    .header(header::AUTHORIZATION, &bearer)
                    .body(Body::from(
                        json!({"text": "sh", "entity_types": {"Shot": []}}).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(
            body.as_object().unwrap().keys().collect::<Vec<_>>(),
            vec!["data"]
        );
        let data = body["data"].as_array().unwrap();
        assert_eq!(data.len(), 3);
        let first = &data[0];
        assert_eq!(first["type"], "Shot");
        assert!(first["attributes"]["name"].is_string());
        assert!(first["attributes"]["links"].is_array());
        assert_eq!(
            first["links"]["self"],
            format!("/api/v1.1/entity/shots/{}", first["id"])
        );
    }

    /// `_text_search` validates and applies `page` slicing while ignoring `sort`.
    #[tokio::test]
    async fn text_search_paginates_and_ignores_sort() {
        let (app, bearer, _file) = test_app().await;
        let post = |payload: Value| {
            let app = app.clone();
            let bearer = bearer.clone();
            async move {
                let response = app
                    .oneshot(
                        Request::builder()
                            .method(Method::POST)
                            .uri("/api/v1.1/entity/_text_search")
                            .header(header::ACCEPT, "application/json")
                            .header(
                                header::CONTENT_TYPE,
                                "application/vnd+shotgun.api3_array+json",
                            )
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

        let (status, base) = post(json!({"text": "sh", "entity_types": {"Shot": []}})).await;
        assert_eq!(status, StatusCode::OK);
        let base_ids: Vec<i64> = base["data"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["id"].as_i64().unwrap())
            .collect();
        assert_eq!(base_ids.len(), 3);

        // `sort` values (including empty string) are ignored and preserve engine order.
        for sort in ["name", "-name", "-id", ""] {
            let (status, sorted) =
                post(json!({"text": "sh", "entity_types": {"Shot": []}, "sort": sort})).await;
            assert_eq!(status, StatusCode::OK);
            let ids: Vec<i64> = sorted["data"]
                .as_array()
                .unwrap()
                .iter()
                .map(|item| item["id"].as_i64().unwrap())
                .collect();
            assert_eq!(ids, base_ids);
        }

        // `page.size` and `page.number` slice the ranked matches.
        let (status, page1) = post(json!({
            "text": "sh",
            "entity_types": {"Shot": []},
            "page": {"size": 2, "number": 1},
        }))
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(page1["data"].as_array().unwrap().len(), 2);

        let (status, page2) = post(json!({
            "text": "sh",
            "entity_types": {"Shot": []},
            "page": {"size": 2, "number": 2},
        }))
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(page2["data"].as_array().unwrap().len(), 1);
        assert_eq!(page2["data"][0]["id"], base_ids[2]);

        // Invalid `page.size` returns dry-validation fault.
        let (status, invalid) = post(json!({
            "text": "sh",
            "entity_types": {"Shot": []},
            "page": {"size": 0},
        }))
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(
            invalid["errors"][0]["source"],
            json!({"page": {"size": ["size must be greater than 0"]}})
        );
    }
}
