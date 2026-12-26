//! REST entity write endpoints (`POST`, `PUT`, `DELETE`, revive, and `_batch`).

use axum::{
    http::{StatusCode, header},
    response::{IntoResponse, Response},
};
use chrono::{DateTime, Utc};
use serde_json::{Map, Value, json};

use crate::{
    preferences::SitePreferences,
    schema::{FieldType, Schema},
    shotgun_api::{
        OpContext, op_read, op_write,
        write::{ValueRules, rejects_as_read_only},
    },
};

use super::{error::RestError, inflect, run_op};

/// Resolve a REST entity path segment to a routable canonical entity type name.
pub(super) fn resolve_entity<'a>(
    schema: &'a Schema,
    preferences: &SitePreferences,
    segment: &str,
) -> Option<&'a str> {
    inflect::resolve_entity_type(schema, preferences, segment)
}

/// Load site preferences away from the async runtime before resolving routable entities.
async fn load_site_preferences(
    context: &OpContext,
    content_type: &'static str,
) -> Result<SitePreferences, Response> {
    let database = context.database.clone();
    match tokio::task::spawn_blocking(move || {
        let connection = database.open_read_only()?;
        SitePreferences::load(&connection)
    })
    .await
    {
        Ok(Ok(preferences)) => Ok(preferences),
        Ok(Err(error)) => {
            eprintln!("REST write preference lookup failed: {error}");
            Err(super::error::server_error(content_type))
        }
        Err(error) => {
            eprintln!("REST write preference lookup task failed: {error}");
            Err(super::error::server_error(content_type))
        }
    }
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

/// Parse `options[fields]` from a query string into absent, empty, or named fields.
pub(super) fn parse_options_fields(query: Option<&str>) -> Option<Vec<String>> {
    let query = query?;
    let mut found = None;
    for (key, value) in form_urlencoded::parse(query.as_bytes()) {
        if key == "options[fields]" {
            let trimmed = value.trim();
            if trimmed.is_empty() {
                found = Some(Vec::new());
            } else {
                found = Some(
                    trimmed
                        .split(',')
                        .map(|part| part.trim().to_owned())
                        .filter(|part| !part.is_empty())
                        .collect(),
                );
            }
        }
    }
    found
}

/// Resolve requested fields against the schema, expanding `*` and preserving schema order.
fn resolve_return_fields(
    schema: &Schema,
    entity_type: &str,
    requested: Option<&[String]>,
) -> Vec<String> {
    let all = || {
        super::entity::all_fields(schema, entity_type)
            .into_iter()
            .map(str::to_owned)
            .collect()
    };
    match requested {
        None => all(),
        Some([]) => vec!["id".into()],
        Some(fields) if fields.iter().any(|field| field == "*") => all(),
        Some(fields) => fields.to_vec(),
    }
}

/// Format an ISO-8601 datetime value as Ruby's `Time#to_s` UTC string.
pub(super) fn format_ruby_datetime(value: &Value) -> Value {
    let Some(text) = value.as_str() else {
        return value.clone();
    };
    match DateTime::parse_from_rfc3339(text) {
        Ok(dt) => Value::String(
            dt.with_timezone(&Utc)
                .format("%Y-%m-%d %H:%M:%S UTC")
                .to_string(),
        ),
        Err(_) => value.clone(),
    }
}

/// Split a flat engine record into a REST `{type, attributes, relationships, id, links}` object.
///
/// In `create_mode`, `date_time` values render in Ruby `Time#to_s` form and,
/// when `explicit_fields` is `false`, null attributes and null single-entity
/// relationships are omitted while multi-entity relationships are always emitted.
pub(super) fn record_envelope(
    schema: &Schema,
    prefix: &str,
    entity_type: &str,
    record: &Map<String, Value>,
    requested_fields: Option<&[String]>,
    create_mode: bool,
) -> Value {
    let id = record.get("id").cloned().unwrap_or(Value::Null);
    let plural = plural_path(schema, entity_type);
    let self_link = format!("{prefix}/entity/{plural}/{id}");
    let entity = schema.entities.get(entity_type);
    let mut attributes = Map::new();
    let mut relationships = Map::new();
    let explicit_fields = requested_fields.is_some();
    let empty_requested = requested_fields.is_some_and(|fields| fields.is_empty());
    let wildcard = requested_fields.is_some_and(|fields| fields.iter().any(|f| f == "*"));
    let allowed = |name: &str| match requested_fields {
        None => true,
        Some(_) if empty_requested => false,
        Some(_) if wildcard => true,
        Some(fields) => fields.iter().any(|field| field == name),
    };

    if !empty_requested {
        if let Some(entity) = entity {
            for (field_name, field) in &entity.fields {
                if field_name == "id" || field_name == "type" || !allowed(field_name) {
                    continue;
                }
                let value = match record.get(field_name) {
                    Some(value) => value.clone(),
                    None if create_mode
                        && !explicit_fields
                        && field.official_schema().is_some()
                        && matches!(field.data_type, FieldType::MultiEntity(_)) =>
                    {
                        Value::Array(Vec::new())
                    }
                    None => continue,
                };
                if create_mode && !explicit_fields {
                    match field.data_type {
                        FieldType::MultiEntity(_) => {}
                        _ if value.is_null() => continue,
                        _ => {}
                    }
                }
                let value = if create_mode && matches!(field.data_type, FieldType::DateTime(_)) {
                    format_ruby_datetime(&value)
                } else if matches!(field.data_type, FieldType::MultiEntity(_)) && value.is_null() {
                    Value::Array(Vec::new())
                } else {
                    value
                };
                insert_field(
                    schema,
                    prefix,
                    &plural,
                    &id,
                    field_name,
                    &field.data_type,
                    value,
                    &mut attributes,
                    &mut relationships,
                );
            }
        }
        for (field_name, value) in record {
            if field_name == "id"
                || field_name == "type"
                || !allowed(field_name)
                || attributes.contains_key(field_name)
                || relationships.contains_key(field_name)
            {
                continue;
            }
            if create_mode && !explicit_fields && value.is_null() {
                continue;
            }
            attributes.insert(field_name.clone(), value.clone());
        }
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
    query: Option<&str>,
    context: OpContext,
    body: &[u8],
    content_type: &'static str,
) -> Response {
    let requested_fields = parse_options_fields(query);
    let preferences = match load_site_preferences(&context, content_type).await {
        Ok(preferences) => preferences,
        Err(response) => return response,
    };
    let (entity_type, return_fields) = {
        let schema = context.schema.read().unwrap_or_else(|e| e.into_inner());
        let Some(entity_type) =
            resolve_entity(&schema, &preferences, entity_path).map(str::to_owned)
        else {
            return unknown_entity_error(entity_path, content_type);
        };
        let fields = resolve_return_fields(&schema, &entity_type, requested_fields.as_deref());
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
        op_write(ctx, "create", Some(&params), None, ValueRules::Rest)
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
    let data = record_envelope(
        &schema,
        prefix,
        &entity_type,
        record,
        requested_fields.as_deref(),
        true,
    );
    let mut envelope = Map::new();
    envelope.insert("data".into(), data);
    (
        StatusCode::CREATED,
        [(header::CONTENT_TYPE, content_type)],
        Value::Object(envelope).to_string(),
    )
        .into_response()
}

/// Handle `PUT /entity/{entity}/{id}` by updating, re-reading, and adding REST update metadata.
pub(super) async fn update(
    prefix: &'static str,
    entity_path: &str,
    record_id: i64,
    query: Option<&str>,
    context: OpContext,
    body: &[u8],
    content_type: &'static str,
) -> Response {
    let requested_fields = parse_options_fields(query);
    let preferences = match load_site_preferences(&context, content_type).await {
        Ok(preferences) => preferences,
        Err(response) => return response,
    };
    let (entity_type, return_fields) = {
        let schema = context.schema.read().unwrap_or_else(|e| e.into_inner());
        let Some(entity_type) =
            resolve_entity(&schema, &preferences, entity_path).map(str::to_owned)
        else {
            return unknown_entity_error(entity_path, content_type);
        };
        let fields = resolve_return_fields(&schema, &entity_type, requested_fields.as_deref());
        (entity_type, fields)
    };
    let Ok(Value::Object(object)) = serde_json::from_slice::<Value>(body) else {
        return super::error::server_error(content_type);
    };
    let is_empty_update = object.is_empty();
    let update_params = json!({
        "type": entity_type,
        "id": record_id,
        "fields": body_to_field_entries(&object),
    });
    let read_params = json!({
        "type": entity_type,
        "return_fields": return_fields,
        "filters": {
            "logical_operator": "and",
            "conditions": [{"path": "id", "relation": "is", "values": [record_id]}],
        },
        "paging": {"entities_per_page": 1, "current_page": 1},
        "include_archived_projects": true,
    });
    let entity_for_missing = entity_type.clone();
    let schema = context.schema.clone();
    let result = match run_op(context, content_type, false, move |ctx| {
        if is_empty_update {
            let read = op_read(ctx, Some(&read_params))?;
            let record = read
                .get("entities")
                .and_then(Value::as_array)
                .and_then(|entities| entities.first())
                .cloned();
            return record.ok_or_else(|| {
                let detail = format!(
                    "Entity of type [{entity_for_missing}] with id={record_id} does not exist."
                );
                crate::shotgun_api::fault::OpError::Fault(crate::shotgun_api::fault::Fault {
                    code: 104,
                    omit_rpc_code: false,
                    message: format!("API update() CRUD ERROR #3: {detail}"),
                    summary: Some("Not Found".into()),
                    field: None,
                    detail: Some(detail),
                    kind: crate::shotgun_api::fault::FaultKind::NotFound,
                })
            });
        }
        let updated = op_write(ctx, "update", Some(&update_params), None, ValueRules::Rest)?;
        let read = op_read(ctx, Some(&read_params))?;
        let record = read
            .get("entities")
            .and_then(Value::as_array)
            .and_then(|entities| entities.first())
            .cloned()
            .unwrap_or(updated);
        Ok(record)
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
    let data = record_envelope(
        &schema,
        prefix,
        &entity_type,
        record,
        requested_fields.as_deref(),
        false,
    );
    let mut envelope = Map::new();
    envelope.insert("data".into(), data);
    envelope.insert("links".into(), json!({}));
    envelope.insert("status".into(), json!("successful"));
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, content_type)],
        Value::Object(envelope).to_string(),
    )
        .into_response()
}

/// Handle `DELETE /entity/{entity}/{id}` by retiring a record through the shared write engine.
pub(super) async fn delete(
    entity_path: &str,
    record_id: i64,
    context: OpContext,
    content_type: &'static str,
) -> Response {
    let preferences = match load_site_preferences(&context, content_type).await {
        Ok(preferences) => preferences,
        Err(response) => return response,
    };
    let entity_type = {
        let schema = context.schema.read().unwrap_or_else(|e| e.into_inner());
        let Some(entity_type) =
            resolve_entity(&schema, &preferences, entity_path).map(str::to_owned)
        else {
            return unknown_entity_error(entity_path, content_type);
        };
        entity_type
    };
    let params = json!({"type": entity_type, "id": record_id});
    let result = match run_op(context, content_type, false, move |ctx| {
        op_write(ctx, "delete", Some(&params), None, ValueRules::Rpc)
    })
    .await
    {
        Ok(value) => value,
        Err(response) => return response,
    };
    if result == Value::Bool(false) {
        return RestError {
            status: StatusCode::NOT_FOUND,
            code: 103,
            title: "Not Found".into(),
            source: Value::Null,
            detail: json!(format!(
                "Entity of type [{entity_type}] with id={record_id} does not exist."
            )),
            id: None,
            crud_error_uuid: false,
        }
        .render(content_type, false);
    }
    StatusCode::NO_CONTENT.into_response()
}

/// Render a dry-validation-style parameter fault (`400`, code `103`).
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

/// Handle `POST /entity/{entity}/{id}?revive=true` through the shared revive engine.
pub(super) async fn revive(
    prefix: &'static str,
    entity_path: &str,
    record_id: i64,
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
            return parameter_invalid(json!({"revive": ["revive is missing"]}), content_type);
        }
        Some("true") => {}
        Some(_) => {
            return parameter_invalid(json!({"revive": ["revive must be true"]}), content_type);
        }
    }
    let preferences = match load_site_preferences(&context, content_type).await {
        Ok(preferences) => preferences,
        Err(response) => return response,
    };
    let (entity_type, plural) = {
        let schema = context.schema.read().unwrap_or_else(|e| e.into_inner());
        let Some(entity_type) =
            resolve_entity(&schema, &preferences, entity_path).map(str::to_owned)
        else {
            return unknown_entity_error(entity_path, content_type);
        };
        let plural = plural_path(&schema, &entity_type);
        (entity_type, plural)
    };
    let params = json!({"type": entity_type, "id": record_id});
    let result = match run_op(context, content_type, false, move |ctx| {
        op_write(ctx, "revive", Some(&params), None, ValueRules::Rpc)
    })
    .await
    {
        Ok(value) => value,
        Err(response) => return response,
    };
    let did_revive = result.as_bool().unwrap_or(false);
    let body = json!({
        "data": {"type": entity_type, "id": record_id},
        "links": {"self": format!("{prefix}/entity/{plural}/{record_id}")},
        "meta": {"did_revive": did_revive},
    });
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, content_type)],
        body.to_string(),
    )
        .into_response()
}

/// Parsed REST batch subrequest ready for transactional execution.
struct BatchItem {
    request_type: String,
    entity: String,
    record_id: i64,
    data: Map<String, Value>,
    requested_fields: Option<Vec<String>>,
}

/// Validate a REST `_batch` body and convert each request into a typed `BatchItem`.
fn parse_batch_requests(
    schema: &Schema,
    preferences: &SitePreferences,
    object: &Map<String, Value>,
    content_type: &'static str,
) -> Result<Vec<BatchItem>, Response> {
    let Some(requests) = object.get("requests") else {
        return Err(parameter_invalid(
            json!({"requests": ["requests is missing"]}),
            content_type,
        ));
    };
    let Some(items) = requests.as_array() else {
        return Err(parameter_invalid(
            json!({"requests": ["requests must be an array"]}),
            content_type,
        ));
    };

    let mut param_errors = Map::new();
    for (index, item) in items.iter().enumerate() {
        let mut item_errors = Map::new();
        let Some(obj) = item.as_object() else {
            item_errors.insert("request_type".into(), json!(["request_type is missing"]));
            param_errors.insert(index.to_string(), Value::Object(item_errors));
            continue;
        };
        match obj.get("request_type").and_then(Value::as_str) {
            None => {
                item_errors.insert("request_type".into(), json!(["request_type is missing"]));
            }
            Some("create" | "update" | "delete") => {}
            Some(_) => {
                item_errors.insert(
                    "request_type".into(),
                    json!(["request_type must be one of: create, update, delete"]),
                );
            }
        }
        if obj
            .get("entity")
            .and_then(Value::as_str)
            .is_none_or(str::is_empty)
        {
            item_errors.insert("entity".into(), json!(["entity is missing"]));
        }
        if !item_errors.is_empty() {
            param_errors.insert(index.to_string(), Value::Object(item_errors));
        }
    }
    if !param_errors.is_empty() {
        return Err(parameter_invalid(
            json!({"requests": Value::Object(param_errors)}),
            content_type,
        ));
    }

    let mut parsed = Vec::with_capacity(items.len());
    for item in items {
        let obj = item.as_object().expect("validated object");
        let request_type = obj["request_type"].as_str().expect("validated").to_owned();
        let entity = obj["entity"].as_str().expect("validated").to_owned();
        let Some(entity_schema) = schema
            .entities
            .get(&entity)
            .filter(|e| e.official_schema.is_some() && preferences.is_entity_enabled(&entity))
        else {
            return Err(RestError {
                status: StatusCode::BAD_REQUEST,
                code: 104,
                title: format!("Invalid entity type: entity type [{entity}] does not exist."),
                source: Value::Null,
                detail: Value::Null,
                id: None,
                crud_error_uuid: false,
            }
            .render(content_type, false));
        };
        let data = if matches!(request_type.as_str(), "create" | "update") {
            let Some(data) = obj
                .get("data")
                .and_then(Value::as_object)
                .filter(|map| !map.is_empty())
            else {
                return Err(parameter_invalid(
                    json!({"data": ["data hash containing field/value pairs is required for the given request"]}),
                    content_type,
                ));
            };
            for field_name in data.keys() {
                let Some(field) = entity_schema.fields.get(field_name) else {
                    return Err(RestError {
                        status: StatusCode::BAD_REQUEST,
                        code: 104,
                        title: format!(
                            "Invalid field name: field [{entity}.{field_name}] does not exist or user does not have access permission."
                        ),
                        source: Value::Null,
                        detail: Value::Null,
                        id: None,
                        crud_error_uuid: false,
                    }
                    .render(content_type, false));
                };
                // Batch checks read-only fields before running any request,
                // with its own wording (seen for URL template fields). Fields
                // that are only writable on create keep the engine's fault.
                if rejects_as_read_only(&entity, field_name, field, true) {
                    return Err(RestError {
                        status: StatusCode::BAD_REQUEST,
                        code: 104,
                        title: format!(
                            "Invalid field: field [{entity}.{field_name}] is read-only."
                        ),
                        source: Value::Null,
                        detail: Value::Null,
                        id: None,
                        crud_error_uuid: false,
                    }
                    .render(content_type, false));
                }
            }
            data.clone()
        } else {
            Map::new()
        };
        let record_id = obj
            .get("record_id")
            .and_then(|value| {
                value
                    .as_i64()
                    .or_else(|| value.as_str().and_then(|s| s.parse::<i64>().ok()))
            })
            .unwrap_or(0);
        let requested_fields = obj
            .get("options")
            .and_then(Value::as_object)
            .and_then(|options| options.get("fields"))
            .and_then(|fields| match fields {
                Value::Array(list) => Some(
                    list.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect::<Vec<_>>(),
                ),
                Value::String(text) => {
                    let trimmed = text.trim();
                    if trimmed.is_empty() {
                        Some(Vec::new())
                    } else {
                        Some(
                            trimmed
                                .split(',')
                                .map(|s| s.trim().to_owned())
                                .filter(|s| !s.is_empty())
                                .collect(),
                        )
                    }
                }
                _ => None,
            });
        parsed.push(BatchItem {
            request_type,
            entity,
            record_id,
            data,
            requested_fields,
        });
    }
    Ok(parsed)
}

/// Handle `POST /entity/_batch` validation and transactional execution.
pub(super) async fn batch(
    prefix: &'static str,
    context: OpContext,
    body: &[u8],
    content_type: &'static str,
) -> Response {
    let Ok(Value::Object(object)) = serde_json::from_slice::<Value>(body) else {
        return super::error::server_error(content_type);
    };
    let preferences = match load_site_preferences(&context, content_type).await {
        Ok(preferences) => preferences,
        Err(response) => return response,
    };
    let (items, engine_requests, update_reads) = {
        let schema = context.schema.read().unwrap_or_else(|e| e.into_inner());
        let items = match parse_batch_requests(&schema, &preferences, &object, content_type) {
            Ok(items) => items,
            Err(response) => return response,
        };
        let mut engine_requests = Vec::with_capacity(items.len());
        let mut update_reads: Vec<Option<Value>> = Vec::with_capacity(items.len());
        for item in &items {
            match item.request_type.as_str() {
                "create" => {
                    let return_fields = resolve_return_fields(
                        &schema,
                        &item.entity,
                        item.requested_fields.as_deref(),
                    );
                    engine_requests.push(json!({
                        "request_type": "create",
                        "type": item.entity,
                        "fields": body_to_field_entries(&item.data),
                        "return_fields": return_fields,
                    }));
                    update_reads.push(None);
                }
                "update" => {
                    let return_fields = resolve_return_fields(
                        &schema,
                        &item.entity,
                        item.requested_fields.as_deref(),
                    );
                    engine_requests.push(json!({
                        "request_type": "update",
                        "type": item.entity,
                        "id": item.record_id,
                        "fields": body_to_field_entries(&item.data),
                    }));
                    update_reads.push(Some(json!({
                        "type": item.entity,
                        "return_fields": return_fields,
                        "filters": {
                            "logical_operator": "and",
                            "conditions": [{"path": "id", "relation": "is", "values": [item.record_id]}],
                        },
                        "paging": {"entities_per_page": 1, "current_page": 1},
                        "include_archived_projects": true,
                    })));
                }
                "delete" => {
                    engine_requests.push(json!({
                        "request_type": "delete",
                        "type": item.entity,
                        "id": item.record_id,
                    }));
                    update_reads.push(None);
                }
                _ => unreachable!("validated request_type"),
            }
        }
        (items, engine_requests, update_reads)
    };
    if items.is_empty() {
        return (
            StatusCode::OK,
            [(header::CONTENT_TYPE, content_type)],
            json!({"data": []}).to_string(),
        )
            .into_response();
    }
    let schema = context.schema.clone();
    let batch_params = Value::Array(engine_requests);
    let results = match run_op(context, content_type, false, move |ctx| {
        let mut raw = op_write(
            ctx,
            "batch",
            Some(&batch_params),
            None,
            ValueRules::RestBatch,
        )?;
        if let Some(array) = raw.as_array_mut() {
            for (entry, read_params) in array.iter_mut().zip(update_reads.iter()) {
                if let Some(read_params) = read_params
                    && let Ok(read) = op_read(ctx, Some(read_params))
                    && let Some(record) = read
                        .get("entities")
                        .and_then(Value::as_array)
                        .and_then(|entities| entities.first())
                        .cloned()
                {
                    *entry = record;
                }
            }
        }
        Ok(raw)
    })
    .await
    {
        Ok(value) => value,
        Err(response) => return response,
    };
    let Some(raw_results) = results.as_array() else {
        return super::error::server_error(content_type);
    };
    let schema = schema.read().unwrap_or_else(|e| e.into_inner());
    let mut rendered = Vec::with_capacity(raw_results.len());
    for (item, result) in items.iter().zip(raw_results.iter()) {
        match item.request_type.as_str() {
            "create" => {
                let Some(record) = result.as_object() else {
                    return super::error::server_error(content_type);
                };
                let mut envelope = Map::new();
                envelope.insert(
                    "data".into(),
                    record_envelope(
                        &schema,
                        prefix,
                        &item.entity,
                        record,
                        item.requested_fields.as_deref(),
                        true,
                    ),
                );
                rendered.push(Value::Object(envelope));
            }
            "update" => {
                let Some(record) = result.as_object() else {
                    return super::error::server_error(content_type);
                };
                let mut envelope = Map::new();
                envelope.insert(
                    "data".into(),
                    record_envelope(
                        &schema,
                        prefix,
                        &item.entity,
                        record,
                        item.requested_fields.as_deref(),
                        false,
                    ),
                );
                envelope.insert("links".into(), json!({}));
                envelope.insert("status".into(), json!("successful"));
                rendered.push(Value::Object(envelope));
            }
            "delete" => {
                let Ok(uuid) = super::token::new_uuid() else {
                    return super::error::server_error(content_type);
                };
                let mut entry = Map::new();
                entry.insert("request_type".into(), json!("delete"));
                entry.insert("type".into(), json!(item.entity));
                entry.insert("id".into(), json!(item.record_id));
                entry.insert("uuid".into(), json!(uuid));
                entry.insert(
                    "did_delete".into(),
                    json!(result.as_bool().unwrap_or(false)),
                );
                rendered.push(Value::Object(entry));
            }
            _ => unreachable!("validated request_type"),
        }
    }
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, content_type)],
        json!({"data": rendered}).to_string(),
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    //! Verify REST entity write routes through the full application router.

    use super::*;
    use axum::{
        body::Body,
        http::{HeaderValue, Method, Request, StatusCode, header},
    };
    use serde_json::{Value, json};
    use tower::ServiceExt;

    use crate::{
        ServerOptions,
        database::Database,
        preferences::SitePreferences,
        schema::{Entity, Field, FieldStorage, FieldType, Metadata, Schema},
    };

    /// Reject mutation entity paths that the REST read resolver does not route.
    #[test]
    fn mutation_entity_paths_match_rest_routability() {
        let mut schema = Schema::default();
        schema.entities.insert(
            "HumanUser".into(),
            Entity {
                official_schema: Some(json!({"name": {"value": "HumanUser"}})),
                ..Default::default()
            },
        );
        schema.entities.insert(
            "CustomEntity01".into(),
            Entity {
                official_schema: Some(json!({"name": {"value": "CustomEntity01"}})),
                ..Default::default()
            },
        );
        let mut preferences = SitePreferences::default();

        assert_eq!(
            resolve_entity(&schema, &preferences, "human_users"),
            Some("HumanUser")
        );
        assert_eq!(resolve_entity(&schema, &preferences, "humanuser"), None);
        assert_eq!(
            resolve_entity(&schema, &preferences, "custom_entity01s"),
            Some("CustomEntity01")
        );

        preferences
            .prefs
            .insert("use_custom_entity01s".into(), json!({"value": "no"}));
        assert_eq!(
            resolve_entity(&schema, &preferences, "custom_entity01s"),
            None
        );
    }

    /// Reject batch writes for custom entities disabled by site preferences.
    #[test]
    fn batch_rejects_disabled_custom_entity_types() {
        let mut schema = Schema::default();
        schema.entities.insert(
            "CustomEntity01".into(),
            Entity {
                official_schema: Some(json!({"name": {"value": "CustomEntity01"}})),
                ..Default::default()
            },
        );
        let mut preferences = SitePreferences::default();
        preferences
            .prefs
            .insert("use_custom_entity01s".into(), json!({"value": "no"}));
        let request = json!({
            "requests": [{
                "request_type": "create",
                "entity": "CustomEntity01",
                "data": {"name": "Disabled"},
            }]
        });

        let response = match parse_batch_requests(
            &schema,
            &preferences,
            request.as_object().unwrap(),
            "application/json; charset=utf-8",
        ) {
            Ok(_) => panic!("disabled custom entity was accepted"),
            Err(response) => response,
        };
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }

    /// Build a minimal field definition for REST write tests.
    fn field(data_type: &str, storage: FieldStorage) -> Field {
        Field {
            display_column_id: None,
            data_type: FieldType::new(
                data_type,
                Metadata {
                    official: Some(json!({"data_type": {"value": data_type}})),
                    ..Default::default()
                },
            )
            .unwrap(),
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
                     sg_count INTEGER,
                     project_type TEXT,
                     project_id INTEGER,
                     created_at TEXT,
                     updated_at TEXT
                 );
                 CREATE TABLE \"Shot\" (
                     id INTEGER PRIMARY KEY,
                     code TEXT,
                     cached_display_name TEXT,
                     asset_type TEXT,
                     asset_id INTEGER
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
            "sg_count".into(),
            field("number", FieldStorage::Scalar("sg_count".into())),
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
        asset.fields.insert(
            "shots".into(),
            Field {
                display_column_id: None,
                data_type: FieldType::new(
                    "multi_entity",
                    Metadata {
                        official: Some(json!({"properties": {"valid_types": {"value": ["Shot"]}}})),
                        javascript: Some(json!({"inverse_association": "Shot.asset"})),
                        ..Default::default()
                    },
                )
                .unwrap(),
                display_name: None,
                description: None,
                storage: FieldStorage::None,
            },
        );
        schema.entities.insert("Asset".into(), asset);

        let mut shot = Entity {
            official_schema: Some(json!({"name": {"value": "Shot"}})),
            javascript_schema: Some(json!({
                "name_underscored": "shot",
                "name_pluralized_underscored": "shots"
            })),
            ..Default::default()
        };
        shot.fields.insert(
            "id".into(),
            field("number", FieldStorage::Scalar("id".into())),
        );
        shot.fields.insert(
            "code".into(),
            field("text", FieldStorage::Scalar("code".into())),
        );
        shot.fields.insert(
            "cached_display_name".into(),
            field("text", FieldStorage::Scalar("cached_display_name".into())),
        );
        shot.fields.insert(
            "asset".into(),
            Field {
                display_column_id: None,
                data_type: FieldType::new(
                    "entity",
                    Metadata {
                        official: Some(
                            json!({"properties": {"valid_types": {"value": ["Asset"]}}}),
                        ),
                        ..Default::default()
                    },
                )
                .unwrap(),
                display_name: None,
                description: None,
                storage: FieldStorage::EntityRef {
                    type_column: "asset_type".into(),
                    id_column: "asset_id".into(),
                },
            },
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

    /// Format RFC 3339 UTC and offset datetimes as Ruby `Time#to_s` strings.
    #[test]
    fn ruby_datetime_renderer_formats_utc_and_offset_timestamps() {
        assert_eq!(
            super::format_ruby_datetime(&json!("2026-12-06T03:45:24Z")),
            json!("2026-12-06 03:45:24 UTC")
        );
        assert_eq!(
            super::format_ruby_datetime(&json!("2026-12-06T03:45:24-07:00")),
            json!("2026-12-06 10:45:24 UTC")
        );
        assert_eq!(
            super::format_ruby_datetime(&json!("2026-12-06T03:45:24+02:00")),
            json!("2026-12-06 01:45:24 UTC")
        );
        assert_eq!(
            super::format_ruby_datetime(&json!("2026-12-06 03:45:24 UTC")),
            json!("2026-12-06 03:45:24 UTC")
        );
        assert_eq!(super::format_ruby_datetime(&Value::Null), Value::Null);
    }

    /// Omit null fields by default on create, keep multi-entity links, and honor `options[fields]`.
    #[tokio::test]
    async fn create_format_omits_nulls_keeps_multi_entity_and_honors_options_fields() {
        let (app, bearer, _file) = test_app().await;
        // Default create: omits null `description`, keeps `tags: []`, formats `created_at` in Ruby form.
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/v1.1/entity/assets")
                    .header(header::ACCEPT, "application/json")
                    .header(header::CONTENT_TYPE, "application/json")
                    .header(header::AUTHORIZATION, &bearer)
                    .body(Body::from(
                        json!({"code": "CreateFormat", "project": {"type": "Project", "id": 1}})
                            .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::CREATED);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        let attrs = body["data"]["attributes"].as_object().unwrap();
        assert_eq!(attrs["code"], "CreateFormat");
        assert!(!attrs.contains_key("description"));
        assert!(attrs["created_at"].as_str().unwrap().ends_with(" UTC"));
        let rels = body["data"]["relationships"].as_object().unwrap();
        assert_eq!(rels["shots"]["data"], json!([]));
        assert_eq!(rels["project"]["data"]["id"], 1);

        // Empty `options[fields]=` yields empty attributes and relationships.
        let empty = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/v1.1/entity/assets?options[fields]=")
                    .header(header::ACCEPT, "application/json")
                    .header(header::CONTENT_TYPE, "application/json")
                    .header(header::AUTHORIZATION, &bearer)
                    .body(Body::from(
                        json!({"code": "EmptyFields", "project": {"type": "Project", "id": 1}})
                            .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(empty.status(), StatusCode::CREATED);
        let bytes = axum::body::to_bytes(empty.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["data"]["attributes"], json!({}));
        assert_eq!(body["data"]["relationships"], json!({}));

        // Explicit `options[fields]=code,description` includes null `description` and excludes unrequested links.
        let explicit = app
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/v1.1/entity/assets?options[fields]=code,description")
                    .header(header::ACCEPT, "application/json")
                    .header(header::CONTENT_TYPE, "application/json")
                    .header(header::AUTHORIZATION, &bearer)
                    .body(Body::from(
                        json!({"code": "ExplicitFields", "project": {"type": "Project", "id": 1}})
                            .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(explicit.status(), StatusCode::CREATED);
        let bytes = axum::body::to_bytes(explicit.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(
            body["data"]["attributes"],
            json!({"code": "ExplicitFields", "description": null})
        );
        assert_eq!(body["data"]["relationships"], json!({}));
    }

    /// Translate invalid numeric data, bad datetimes, and unknown create fields to REST errors.
    #[tokio::test]
    async fn create_translates_invalid_data_datetime_and_unknown_field_faults() {
        let (app, bearer, _file) = test_app().await;

        let invalid_number = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/v1.1/entity/assets")
                    .header(header::ACCEPT, "application/json")
                    .header(header::CONTENT_TYPE, "application/json")
                    .header(header::AUTHORIZATION, &bearer)
                    .body(Body::from(json!({"sg_count": "bad"}).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(invalid_number.status(), StatusCode::BAD_REQUEST);
        let bytes = axum::body::to_bytes(invalid_number.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["errors"][0]["code"], 103);
        assert_eq!(
            body["errors"][0]["title"],
            "Invalid data for 'number' data type"
        );
        assert_eq!(
            body["errors"][0]["source"],
            json!({"sg_count": "Invalid data for 'number' data type. Value: bad"})
        );

        let bad_datetime = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/v1.1/entity/assets")
                    .header(header::ACCEPT, "application/json")
                    .header(header::CONTENT_TYPE, "application/json")
                    .header(header::AUTHORIZATION, &bearer)
                    .body(Body::from(
                        json!({"project": {"type": "Project", "id": 1}, "created_at": "garbage"})
                            .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(bad_datetime.status(), StatusCode::BAD_REQUEST);
        let bytes = axum::body::to_bytes(bad_datetime.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["errors"][0]["code"], 103);
        assert_eq!(
            body["errors"][0]["title"],
            "Invalid date time format: garbage. Correct format is 2011-01-21T13:26:09Z (UTC), 2011-01-21T13:26:09-07:00 (UTC Offset) or any ISO8601 compatible string."
        );
        assert_eq!(body["errors"][0]["source"], json!({}));

        let unknown_field = app
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/v1.1/entity/assets")
                    .header(header::ACCEPT, "application/json")
                    .header(header::CONTENT_TYPE, "application/json")
                    .header(header::AUTHORIZATION, &bearer)
                    .body(Body::from(json!({"nope_field": "x"}).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unknown_field.status(), StatusCode::BAD_REQUEST);
        let bytes = axum::body::to_bytes(unknown_field.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["errors"][0]["code"], 103);
        assert_eq!(
            body["errors"][0]["title"],
            "API create() Asset.nope_field doesn't exist."
        );
        assert_eq!(body["errors"][0]["source"], json!({}));
    }

    /// Update re-reads requested or all fields in ISO format, adds links/status, and accepts `{}`.
    #[tokio::test]
    async fn put_entity_updates_re_reads_and_accepts_empty_body() {
        let (app, bearer, _file) = test_app().await;
        let created = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/v1.1/entity/assets")
                    .header(header::ACCEPT, "application/json")
                    .header(header::CONTENT_TYPE, "application/json")
                    .header(header::AUTHORIZATION, &bearer)
                    .body(Body::from(
                        json!({"code": "Before", "project": {"type": "Project", "id": 1}})
                            .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        let bytes = axum::body::to_bytes(created.into_body(), usize::MAX)
            .await
            .unwrap();
        let id = serde_json::from_slice::<Value>(&bytes).unwrap()["data"]["id"]
            .as_i64()
            .unwrap();

        let updated = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::PUT)
                    .uri(format!("/api/v1.1/entity/assets/{id}"))
                    .header(header::ACCEPT, "application/json")
                    .header(header::CONTENT_TYPE, "application/json")
                    .header(header::AUTHORIZATION, &bearer)
                    .body(Body::from(json!({"description": "After"}).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(updated.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(updated.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(
            body.as_object().unwrap().keys().collect::<Vec<_>>(),
            vec!["data", "links", "status"]
        );
        assert_eq!(body["links"], json!({}));
        assert_eq!(body["status"], "successful");
        let attrs = body["data"]["attributes"].as_object().unwrap();
        assert_eq!(attrs["code"], "Before");
        assert_eq!(attrs["description"], "After");
        assert_eq!(attrs["sg_count"], Value::Null);
        assert!(attrs["created_at"].as_str().unwrap().contains('T'));
        assert!(attrs["created_at"].as_str().unwrap().ends_with('Z'));

        let noop = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::PUT)
                    .uri(format!("/api/v1.1/entity/assets/{id}"))
                    .header(header::ACCEPT, "application/json")
                    .header(header::CONTENT_TYPE, "application/json")
                    .header(header::AUTHORIZATION, &bearer)
                    .body(Body::from("{}"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(noop.status(), StatusCode::OK);

        let empty_fields = app
            .oneshot(
                Request::builder()
                    .method(Method::PUT)
                    .uri(format!("/api/v1.1/entity/assets/{id}?options[fields]="))
                    .header(header::ACCEPT, "application/json")
                    .header(header::CONTENT_TYPE, "application/json")
                    .header(header::AUTHORIZATION, &bearer)
                    .body(Body::from(json!({"description": "Quiet"}).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(empty_fields.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(empty_fields.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["data"]["attributes"], json!({}));
        assert_eq!(body["data"]["relationships"], json!({}));
        assert_eq!(body["links"], json!({}));
        assert_eq!(body["status"], "successful");
    }

    /// Update and delete of missing records both return 404 code 104 with the reference detail.
    #[tokio::test]
    async fn update_and_delete_missing_records_return_404_code_104() {
        let (app, bearer, _file) = test_app().await;
        for (method, body) in [
            (
                Method::PUT,
                Body::from(json!({"code": "Missing"}).to_string()),
            ),
            (Method::PUT, Body::from("{}")),
            (Method::DELETE, Body::empty()),
        ] {
            let mut request = Request::builder()
                .method(method.clone())
                .uri("/api/v1.1/entity/assets/999999")
                .header(header::ACCEPT, "application/json")
                .header(header::AUTHORIZATION, &bearer);
            if method == Method::PUT {
                request = request.header(header::CONTENT_TYPE, "application/json");
            }
            let response = app
                .clone()
                .oneshot(request.body(body).unwrap())
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::NOT_FOUND);
            let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            let body: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(body["errors"][0]["code"], 104);
            assert_eq!(body["errors"][0]["title"], "Not Found");
            assert_eq!(body["errors"][0]["source"], Value::Null);
            assert_eq!(
                body["errors"][0]["detail"],
                "Entity of type [Asset] with id=999999 does not exist."
            );
        }
    }

    /// First delete returns 204 with an empty body; deleting a retired record returns 404 code 103.
    #[tokio::test]
    async fn delete_returns_204_then_404_code_103_on_second_delete() {
        let (app, bearer, _file) = test_app().await;
        let created = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/v1.1/entity/assets")
                    .header(header::ACCEPT, "application/json")
                    .header(header::CONTENT_TYPE, "application/json")
                    .header(header::AUTHORIZATION, &bearer)
                    .body(Body::from(
                        json!({"code": "ToDelete", "project": {"type": "Project", "id": 1}})
                            .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        let bytes = axum::body::to_bytes(created.into_body(), usize::MAX)
            .await
            .unwrap();
        let id = serde_json::from_slice::<Value>(&bytes).unwrap()["data"]["id"]
            .as_i64()
            .unwrap();

        let first = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::DELETE)
                    .uri(format!("/api/v1.1/entity/assets/{id}"))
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
                    .uri(format!("/api/v1.1/entity/assets/{id}"))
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
        assert_eq!(body["errors"][0]["title"], "Not Found");
        assert_eq!(body["errors"][0]["source"], Value::Null);
        assert_eq!(
            body["errors"][0]["detail"],
            format!("Entity of type [Asset] with id={id} does not exist.")
        );
    }

    /// Revive validates the `revive` parameter and reports `meta.did_revive`.
    #[tokio::test]
    async fn revive_validates_query_and_returns_did_revive() {
        let (app, bearer, _file) = test_app().await;
        let created = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/v1.1/entity/assets")
                    .header(header::ACCEPT, "application/json")
                    .header(header::CONTENT_TYPE, "application/json")
                    .header(header::AUTHORIZATION, &bearer)
                    .body(Body::from(
                        json!({"code": "ToRevive", "project": {"type": "Project", "id": 1}})
                            .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        let bytes = axum::body::to_bytes(created.into_body(), usize::MAX)
            .await
            .unwrap();
        let id = serde_json::from_slice::<Value>(&bytes).unwrap()["data"]["id"]
            .as_i64()
            .unwrap();

        let deleted = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::DELETE)
                    .uri(format!("/api/v1.1/entity/assets/{id}"))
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
                        .uri(format!("/api/v1.1/entity/assets/{id}{query}"))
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
            assert_eq!(body["errors"][0]["code"], 103);
            assert_eq!(body["errors"][0]["title"], "Request Parameters invalid.");
            assert_eq!(body["errors"][0]["source"], json!({"revive": [message]}));
        }

        for expected in [true, false] {
            let response = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method(Method::POST)
                        .uri(format!("/api/v1.1/entity/assets/{id}?revive=true"))
                        .header(header::ACCEPT, "application/json")
                        .header(header::AUTHORIZATION, &bearer)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            let body: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(body["data"], json!({"type": "Asset", "id": id}));
            assert_eq!(
                body["links"],
                json!({"self": format!("/api/v1.1/entity/assets/{id}")})
            );
            assert_eq!(body["meta"], json!({"did_revive": expected}));
        }
    }

    /// Validate batch `requests`, `request_type`, exact CamelCase `entity`, `data`, and field names.
    #[tokio::test]
    async fn batch_validates_entity_request_type_data_and_unknown_fields() {
        let (app, bearer, _file) = test_app().await;

        let post = |payload: Value| {
            let app = app.clone();
            let bearer = bearer.clone();
            async move {
                let response = app
                    .oneshot(
                        Request::builder()
                            .method(Method::POST)
                            .uri("/api/v1.1/entity/_batch")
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

        // Plural entity name fails with 400 code 104.
        let (status, body) = post(json!({
            "requests": [{"request_type": "create", "entity": "assets", "data": {"code": "x"}}]
        }))
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["errors"][0]["code"], 104);
        assert_eq!(
            body["errors"][0]["title"],
            "Invalid entity type: entity type [assets] does not exist."
        );
        assert_eq!(body["errors"][0]["source"], Value::Null);

        // Invalid request_type uses string index keys in source tree.
        let (status, body) = post(json!({
            "requests": [{"request_type": "bogus", "entity": "Asset", "data": {"code": "x"}}]
        }))
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["errors"][0]["code"], 103);
        assert_eq!(body["errors"][0]["title"], "Request Parameters invalid.");
        assert_eq!(
            body["errors"][0]["source"],
            json!({"requests": {"0": {"request_type": ["request_type must be one of: create, update, delete"]}}})
        );

        // Empty data hash for update fails with batch data message.
        let (status, body) = post(json!({
            "requests": [{"request_type": "update", "entity": "Asset", "record_id": 1, "data": {}}]
        }))
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["errors"][0]["code"], 103);
        assert_eq!(
            body["errors"][0]["source"],
            json!({"data": ["data hash containing field/value pairs is required for the given request"]})
        );

        // Unknown field inside batch uses batch-specific code 104 text.
        let (status, body) = post(json!({
            "requests": [{"request_type": "create", "entity": "Asset", "data": {"nope": "x"}}]
        }))
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["errors"][0]["code"], 104);
        assert_eq!(
            body["errors"][0]["title"],
            "Invalid field name: field [Asset.nope] does not exist or user does not have access permission."
        );
        assert_eq!(body["errors"][0]["source"], Value::Null);
    }

    /// Execute positional batch creates/updates/deletes, empty batches, and missing `record_id` (`id=0`).
    #[tokio::test]
    async fn batch_executes_positional_results_and_handles_empty_and_missing_id() {
        let (app, bearer, _file) = test_app().await;

        let post = |payload: Value| {
            let app = app.clone();
            let bearer = bearer.clone();
            async move {
                let response = app
                    .oneshot(
                        Request::builder()
                            .method(Method::POST)
                            .uri("/api/v1.1/entity/_batch")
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

        // Empty list returns `{"data": []}`.
        let (status, empty) = post(json!({"requests": []})).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(empty, json!({"data": []}));

        // Seed two assets for update and delete in a combined batch.
        let (status, seeded) = post(json!({
            "requests": [
                {"request_type": "create", "entity": "Asset", "data": {"code": "SeedA", "project": {"type": "Project", "id": 1}}},
                {"request_type": "create", "entity": "Asset", "data": {"code": "SeedB", "project": {"type": "Project", "id": 1}}},
            ]
        }))
        .await;
        assert_eq!(status, StatusCode::OK);
        let id_a = seeded["data"][0]["data"]["id"].as_i64().unwrap();
        let id_b = seeded["data"][1]["data"]["id"].as_i64().unwrap();

        // Positional create + update + delete in one transaction.
        let (status, combined) = post(json!({
            "requests": [
                {"request_type": "create", "entity": "Asset", "data": {"code": "BatchNew", "project": {"type": "Project", "id": 1}}},
                {"request_type": "update", "entity": "Asset", "record_id": id_a, "data": {"description": "BatchUpdated"}},
                {"request_type": "delete", "entity": "Asset", "record_id": id_b},
            ]
        }))
        .await;
        assert_eq!(status, StatusCode::OK);
        let results = combined["data"].as_array().unwrap();
        assert_eq!(results.len(), 3);
        assert_eq!(results[0]["data"]["attributes"]["code"], "BatchNew");
        assert!(
            results[0]["data"]["attributes"]["created_at"]
                .as_str()
                .unwrap()
                .ends_with(" UTC")
        );
        assert_eq!(
            results[1]["data"]["attributes"]["description"],
            "BatchUpdated"
        );
        assert_eq!(results[1]["links"], json!({}));
        assert_eq!(results[1]["status"], "successful");
        assert!(
            results[1]["data"]["attributes"]["created_at"]
                .as_str()
                .unwrap()
                .ends_with('Z')
        );
        assert_eq!(results[2]["request_type"], "delete");
        assert_eq!(results[2]["type"], "Asset");
        assert_eq!(results[2]["id"], id_b);
        assert_eq!(results[2]["did_delete"], true);
        let uuid = results[2]["uuid"].as_str().unwrap();
        assert_eq!(uuid.len(), 36);
        assert_eq!(uuid.matches('-').count(), 4);

        // Delete without `record_id` reports `id=0`.
        let (status, missing_id) = post(json!({
            "requests": [{"request_type": "delete", "entity": "Asset"}]
        }))
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(missing_id["errors"][0]["code"], 104);
        assert_eq!(
            missing_id["errors"][0]["detail"],
            "Entity of type [Asset] with id=0 does not exist."
        );
    }

    /// Roll back all earlier batch operations and return the failing subrequest's single error.
    #[tokio::test]
    async fn batch_rolls_back_and_returns_failing_request_single_error() {
        let (app, bearer, file) = test_app().await;

        let post = |payload: Value| {
            let app = app.clone();
            let bearer = bearer.clone();
            async move {
                let response = app
                    .oneshot(
                        Request::builder()
                            .method(Method::POST)
                            .uri("/api/v1.1/entity/_batch")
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

        // Create followed by missing-record update rolls back and returns 404 code 104 directly.
        let (status, body) = post(json!({
            "requests": [
                {"request_type": "create", "entity": "Asset", "data": {"code": "ShouldRollback", "project": {"type": "Project", "id": 1}}},
                {"request_type": "update", "entity": "Asset", "record_id": 999_999, "data": {"code": "Nope"}},
            ]
        }))
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body["errors"].as_array().unwrap().len(), 1);
        assert_eq!(body["errors"][0]["code"], 104);
        assert_eq!(body["errors"][0]["title"], "Not Found");
        assert_eq!(
            body["errors"][0]["detail"],
            "Entity of type [Asset] with id=999999 does not exist."
        );

        // Create followed by an illegal-value create rolls back and returns that single error.
        let (status, body) = post(json!({
            "requests": [
                {"request_type": "create", "entity": "Asset", "data": {"code": "ShouldRollback2", "project": {"type": "Project", "id": 1}}},
                {"request_type": "create", "entity": "Asset", "data": {"sg_count": "bad", "project": {"type": "Project", "id": 1}}},
            ]
        }))
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["errors"].as_array().unwrap().len(), 1);
        assert_eq!(body["errors"][0]["code"], 104);
        assert_eq!(
            body["errors"][0]["title"],
            "Invalid field value, update failed \
             [5 - Update failed for [Asset.sg_count]: Value is not legal.]"
        );
        assert_eq!(body["errors"][0]["source"], Value::Null);
        assert!(body["errors"][0]["meta"]["crud_error_uuid"].is_string());

        let connection = rusqlite::Connection::open(file.path()).unwrap();
        let count: i64 = connection
            .query_row(
                "SELECT COUNT(*) FROM \"Asset\" WHERE code IN ('ShouldRollback', 'ShouldRollback2')",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(count, 0);
    }
}
