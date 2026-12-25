//! REST social, navigation, preference, schedule, export, and site endpoints.

use axum::{
    body::Bytes,
    http::{Method, StatusCode, header},
    response::{IntoResponse, Response},
};
use rusqlite::OptionalExtension;
use serde_json::{Map, Value, json};

use crate::shotgun_api::{
    OpContext, fault::OpError, op_activity_stream, op_export_page, op_follow, op_followers,
    op_following, op_nav_expand, op_nav_search, op_note_thread, op_permission_access,
    op_permission_groups, op_preferences_read, op_unfollow, op_update_project_last_accessed,
    op_user_subscriptions_create, op_user_subscriptions_read, op_work_schedule_read,
    op_work_schedule_update,
};

use super::{
    error::{self, RestError},
    inflect,
    params::Failures,
};

/// Return whether a method and path belong to one of this module's endpoints.
pub(super) fn is_route(method: &Method, route: &str) -> bool {
    let parts: Vec<_> = route.split('/').collect();
    let read = *method == Method::GET || *method == Method::HEAD;
    let post = *method == Method::POST;
    let put = *method == Method::PUT;
    match parts.as_slice() {
        ["entity", "human_users", id, "follow"] => post && record_id(id).is_some(),
        ["entity", entity, id, "unfollow"] => put && entity_name(entity) && record_id(id).is_some(),
        ["entity", "human_users", id, "following"] => read && record_id(id).is_some(),
        ["entity", entity, id, "followers" | "activity_stream"] => {
            read && entity_name(entity) && record_id(id).is_some()
        }
        ["entity", "notes", id, "thread_contents"] => read && record_id(id).is_some(),
        ["entity", "projects", id, "_update_last_accessed"] => put && record_id(id).is_some(),
        ["hierarchy", "_expand" | "_search"] => post,
        ["preferences"] => read,
        ["preferences", "update"] => put,
        ["schedule", "work_day_rules"] => read || put,
        ["license_info"] => read,
        ["subscription_seat", "user_subscriptions"] => read || post,
        ["exports", "page", page] => read && export_path(page).is_some(),
        ["exports", "page", page, layout] => {
            read && export_path(layout).is_some() && !page.is_empty()
        }
        ["spec.json" | "spec.yaml"] => read,
        ["schema", "permission_groups"] => read,
        ["schema", "permission_groups", code, "entity_types", entity]
        | [
            "schema",
            "permission_groups",
            code,
            "entity_types",
            entity,
            "fields",
        ] => read && !code.is_empty() && entity_name(entity),
        _ => false,
    }
}

/// Dispatch a supported site endpoint after shared REST authentication.
#[allow(clippy::too_many_arguments)]
pub(super) async fn dispatch(
    method: &Method,
    route: &str,
    prefix: &str,
    query: Option<&str>,
    body: &Bytes,
    context: OpContext,
    content_type: &'static str,
    accept: Option<&str>,
) -> Response {
    let parts: Vec<_> = route.split('/').collect();
    match parts.as_slice() {
        ["entity", "human_users", id, "follow"] => follow(id, body, context, content_type).await,
        ["entity", entity, id, "unfollow"] => {
            unfollow(entity, id, body, context, content_type).await
        }
        ["entity", "human_users", id, "following"] => {
            following(id, query, context, content_type).await
        }
        ["entity", entity, id, "followers"] => {
            followers(entity, id, prefix, context, content_type).await
        }
        ["entity", entity, id, "activity_stream"] => {
            activity_stream(entity, id, prefix, query, context, content_type).await
        }
        ["entity", "notes", id, "thread_contents"] => {
            note_thread(id, prefix, query, context, content_type).await
        }
        ["hierarchy", "_expand"] => hierarchy_expand(body, context, content_type).await,
        ["hierarchy", "_search"] => hierarchy_search(body, context, content_type).await,
        ["entity", "projects", id, "_update_last_accessed"] => {
            update_last_accessed(id, body, context, content_type).await
        }
        ["preferences"] => preferences(prefix, query, context, content_type).await,
        ["preferences", "update"] => preferences_update(content_type),
        ["schedule", "work_day_rules"] if *method == Method::GET || *method == Method::HEAD => {
            work_schedule_read(prefix, query, context, content_type).await
        }
        ["schedule", "work_day_rules"] => {
            work_schedule_update(prefix, body, context, content_type).await
        }
        ["license_info"] => license_info(content_type),
        ["subscription_seat", "user_subscriptions"] if *method == Method::GET => {
            subscriptions_read(context, content_type).await
        }
        ["subscription_seat", "user_subscriptions"] => {
            subscriptions_create(body, context, content_type).await
        }
        ["exports", "page", page] => export_page(page, None, context, accept, content_type).await,
        ["exports", "page", page, layout] => {
            export_page(page, Some(layout), context, accept, content_type).await
        }
        ["schema", "permission_groups", ..] => {
            permission_groups(&parts, prefix, query, context, content_type).await
        }
        ["spec.json"] => spec("spec.json", context, content_type).await,
        ["spec.yaml"] => spec("spec.yaml", context, content_type).await,
        _ => error::not_found(content_type, false),
    }
}

/// Parse a positive decimal record ID without accepting signs or whitespace.
fn record_id(value: &str) -> Option<i64> {
    (!value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit()))
        .then(|| value.parse().ok())
        .flatten()
}

/// Return whether an entity path is a nonempty ASCII word.
fn entity_name(value: &str) -> bool {
    inflect::is_entity_segment(value)
}

/// Parse a supported export URL suffix into its Page ID and format.
fn export_path(value: &str) -> Option<(&str, &str)> {
    let (page, format) = value.rsplit_once('.')?;
    (!page.is_empty() && !format.is_empty()).then_some((page, format))
}

/// Make the empty response used by successful follow, unfollow, and last-accessed requests.
fn no_content() -> Response {
    StatusCode::NO_CONTENT.into_response()
}

/// Return JSON with the negotiated response media type.
pub(super) fn json_response(body: Value, content_type: &'static str) -> Response {
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, content_type)],
        body.to_string(),
    )
        .into_response()
}

/// Return a JSON response with the usual REST data member and optional links.
fn data_response(data: Value, links: Option<Value>, content_type: &'static str) -> Response {
    let mut envelope = Map::new();
    envelope.insert("data".into(), data);
    if let Some(links) = links {
        envelope.insert("links".into(), links);
    }
    json_response(Value::Object(envelope), content_type)
}

/// Convert an operation error, keeping hierarchy faults' REST-specific form.
fn operation_error(error: OpError, content_type: &'static str, hierarchy: bool) -> Response {
    match error {
        OpError::Fault(fault) if hierarchy && fault.code == 107 => RestError {
            status: StatusCode::BAD_REQUEST,
            code: 107,
            title: fault
                .message
                .strip_prefix("Uncaught exception! ")
                .unwrap_or(&fault.message)
                .to_owned(),
            source: Value::Null,
            detail: Value::Null,
            id: None,
            crud_error_uuid: false,
        }
        .render(content_type, false),
        OpError::Fault(fault) => RestError::from(fault).render(content_type, false),
        OpError::Internal(error) => {
            eprintln!("REST site operation failed: {error}");
            error::server_error(content_type)
        }
    }
}

/// Run one shared operation on the blocking pool and return REST-formatted faults.
async fn run_operation<F>(
    context: OpContext,
    content_type: &'static str,
    hierarchy: bool,
    operation: F,
) -> Result<Value, Response>
where
    F: FnOnce(&OpContext) -> Result<Value, OpError> + Send + 'static,
{
    match tokio::task::spawn_blocking(move || operation(&context)).await {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(error)) => Err(operation_error(error, content_type, hierarchy)),
        Err(error) => {
            eprintln!("REST site operation task failed: {error}");
            Err(error::server_error(content_type))
        }
    }
}

/// Decode a JSON object body or return an empty-object validation response.
fn object_body(body: &[u8], content_type: &'static str) -> Result<Map<String, Value>, Response> {
    let parsed = serde_json::from_slice::<Value>(body).ok();
    match parsed {
        Some(Value::Object(object)) => Ok(object),
        _ => Err(Failures::default().into_error().render(content_type, false)),
    }
}

/// Create a REST parameter error with an ordered validation tree.
fn validation_error(failures: Failures, content_type: &'static str) -> Response {
    failures.into_error().render(content_type, false)
}

/// Follow every entity in the REST request for the HumanUser in the path.
async fn follow(id: &str, body: &[u8], context: OpContext, content_type: &'static str) -> Response {
    let Some(user_id) = record_id(id) else {
        return error::not_found(content_type, false);
    };
    let object = match object_body(body, content_type) {
        Ok(object) => object,
        Err(response) => return response,
    };
    let mut failures = Failures::default();
    let entities = match object.get("entities") {
        Some(Value::Array(entities)) => Some(entities),
        None => {
            failures.add(&["entities"], "is missing");
            None
        }
        Some(_) => {
            failures.add(&["entities"], "must be an array");
            None
        }
    };
    let Some(entities) = entities else {
        return validation_error(failures, content_type);
    };
    let mut requests = Vec::with_capacity(entities.len());
    for (index, entity) in entities.iter().enumerate() {
        let Some(entity) = entity.as_object() else {
            failures.add(&["entities", &index.to_string()], "must be a hash");
            continue;
        };
        let kind = entity.get("entity").and_then(Value::as_str);
        let record_id = entity.get("record_id").and_then(Value::as_i64);
        if kind.is_none() {
            failures.add(&["entities", &index.to_string(), "entity"], "is missing");
        }
        if record_id.is_none() {
            failures.add(
                &["entities", &index.to_string(), "record_id"],
                "must be an integer",
            );
        }
        if let (Some(kind), Some(record_id)) = (kind, record_id) {
            requests.push(json!({
                "user": {"type": "HumanUser", "id": user_id},
                "entity": {"type": kind, "id": record_id},
            }));
        }
    }
    if !failures.is_empty() {
        return validation_error(failures, content_type);
    }
    match run_operation(context, content_type, false, move |context| {
        for request in requests {
            op_follow(context, Some(&request))?;
        }
        Ok(Value::Null)
    })
    .await
    {
        Ok(_) => no_content(),
        Err(response) => response,
    }
}

/// Stop the requested HumanUser from following the entity in the path.
async fn unfollow(
    entity: &str,
    id: &str,
    body: &[u8],
    context: OpContext,
    content_type: &'static str,
) -> Response {
    let Some(record_id) = record_id(id) else {
        return error::not_found(content_type, false);
    };
    let object = match object_body(body, content_type) {
        Ok(object) => object,
        Err(response) => return response,
    };
    let mut failures = Failures::default();
    let user_id = match object.get("user_id") {
        None => {
            failures.add(&["user_id"], "is missing");
            None
        }
        Some(value) => match value.as_i64() {
            Some(id) => Some(id),
            None => {
                failures.add(&["user_id"], "must be an integer");
                None
            }
        },
    };
    let Some(user_id) = user_id else {
        return validation_error(failures, content_type);
    };
    let entity_type = match resolve_entity_type(entity, &context, content_type).await {
        Ok(entity_type) => entity_type,
        Err(response) => return response,
    };
    let parameters = json!({
        "user": {"type": "HumanUser", "id": user_id},
        "entity": {"type": entity_type, "id": record_id},
    });
    match run_operation(context, content_type, false, move |context| {
        op_unfollow(context, Some(&parameters))
    })
    .await
    {
        Ok(_) => no_content(),
        Err(response) => response,
    }
}

/// Read a user's followed entities with optional entity and Project filters.
async fn following(
    id: &str,
    query: Option<&str>,
    context: OpContext,
    content_type: &'static str,
) -> Response {
    let Some(user_id) = record_id(id) else {
        return error::not_found(content_type, false);
    };
    let query = super::params::parse_query(query.unwrap_or_default());
    let mut failures = Failures::default();
    let project_id = query.get("project_id").and_then(|value| {
        if let Some(text) = value.as_str() {
            match text.parse::<i64>() {
                Ok(id) => Some(id),
                Err(_) => {
                    failures.add(&["project_id"], "must be an integer");
                    None
                }
            }
        } else {
            failures.add(&["project_id"], "must be an integer");
            None
        }
    });
    if !failures.is_empty() {
        return validation_error(failures, content_type);
    }
    let mut parameters = Map::new();
    parameters.insert("user".into(), json!({"type": "HumanUser", "id": user_id}));
    if let Some(kind) = query.get("entity").and_then(Value::as_str) {
        parameters.insert("entity_type".into(), json!(kind));
    }
    if let Some(project_id) = project_id {
        parameters.insert(
            "project".into(),
            json!({"type": "Project", "id": project_id}),
        );
    }
    match run_operation(context, content_type, false, move |context| {
        op_following(context, Some(&Value::Object(parameters)))
    })
    .await
    {
        Ok(value) => data_response(value, None, content_type),
        Err(response) => response,
    }
}

/// Read an entity's followers as CamelCase REST links with no collection links.
async fn followers(
    entity: &str,
    id: &str,
    prefix: &str,
    context: OpContext,
    content_type: &'static str,
) -> Response {
    let Some(record_id) = record_id(id) else {
        return error::not_found(content_type, false);
    };
    let kind = match resolve_entity_type(entity, &context, content_type).await {
        Ok(kind) => kind,
        Err(response) => return response,
    };
    let parameters = json!({"entity": {"type": kind, "id": record_id}});
    match run_operation(context, content_type, false, move |context| {
        op_followers(context, Some(&parameters))
    })
    .await
    {
        Ok(Value::Array(items)) => {
            let data = items
                .into_iter()
                .map(|item| {
                    let id = item.get("id").cloned().unwrap_or(Value::Null);
                    let name = item.get("name").cloned().unwrap_or(Value::Null);
                    let link = format!("{prefix}/entity/human_users/{id}");
                    json!({
                        "type": "HumanUser",
                        "id": id,
                        "attributes": {"name": name},
                        "links": {"self": link},
                    })
                })
                .collect::<Vec<_>>();
            data_response(Value::Array(data), None, content_type)
        }
        Ok(_) => data_response(Value::Array(Vec::new()), None, content_type),
        Err(response) => response,
    }
}

/// Resolve a REST entity path through the site's enabled entity metadata.
async fn resolve_entity_type(
    segment: &str,
    context: &OpContext,
    content_type: &'static str,
) -> Result<String, Response> {
    let schema = context.schema.clone();
    let database = context.database.clone();
    let segment_for_lookup = segment.to_owned();
    match tokio::task::spawn_blocking(move || {
        let schema = schema.read().unwrap_or_else(|error| error.into_inner());
        let connection = database.open_read_only()?;
        let preferences = crate::preferences::SitePreferences::load(&connection)?;
        Ok::<_, Box<dyn std::error::Error + Send + Sync>>(
            inflect::resolve_entity_type(&schema, &preferences, &segment_for_lookup)
                .map(str::to_owned),
        )
    })
    .await
    {
        Ok(Ok(Some(kind))) => Ok(kind),
        Ok(Ok(None)) => Err(error::unknown_entity_type(segment).render(content_type, false)),
        Ok(Err(error)) => {
            eprintln!("REST entity path lookup failed: {error}");
            Err(error::server_error(content_type))
        }
        Err(error) => {
            eprintln!("REST entity path lookup task failed: {error}");
            Err(error::server_error(content_type))
        }
    }
}

/// Turn the repeated `entity_fields[Type]` query values into arrays of names.
fn entity_fields(query: &str) -> Value {
    let parsed = super::params::parse_query(query);
    let Some(fields) = parsed.get("entity_fields").and_then(Value::as_object) else {
        return Value::Null;
    };
    Value::Object(
        fields
            .iter()
            .map(|(kind, fields)| {
                let values = fields
                    .as_str()
                    .map(|text| {
                        text.split(',')
                            .map(|field| Value::String(field.to_owned()))
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default();
                (kind.clone(), Value::Array(values))
            })
            .collect(),
    )
}

/// Read one activity stream and expose the source's paging self link.
async fn activity_stream(
    entity: &str,
    id: &str,
    prefix: &str,
    query: Option<&str>,
    context: OpContext,
    content_type: &'static str,
) -> Response {
    let Some(record_id) = record_id(id) else {
        return error::not_found(content_type, false);
    };
    let kind = match resolve_entity_type(entity, &context, content_type).await {
        Ok(kind) => kind,
        Err(response) => return response,
    };
    let raw = super::params::parse_query(query.unwrap_or_default());
    let mut parameters = Map::new();
    parameters.insert("type".into(), json!(kind));
    parameters.insert("id".into(), json!(record_id));
    for name in ["limit", "min_id", "max_id"] {
        if let Some(value) = raw.get(name).and_then(Value::as_str) {
            parameters.insert(name.into(), json!(value));
        }
    }
    let fields = entity_fields(query.unwrap_or_default());
    if !fields.is_null() {
        parameters.insert("entity_fields".into(), fields);
    }
    match run_operation(context, content_type, false, move |context| {
        op_activity_stream(context, Some(&Value::Object(parameters)))
    })
    .await
    {
        Ok(value) => {
            let next = value
                .get("latest_update_id")
                .and_then(Value::as_i64)
                .unwrap_or_default()
                .saturating_add(1000);
            let links = json!({
                "self": format!(
                    "{prefix}/entity/{entity}/{id}/activity_stream?max_id={next}"
                )
            });
            data_response(value, Some(links), content_type)
        }
        Err(response) => response,
    }
}

/// Read a Note thread with optional comma-separated entity fields.
async fn note_thread(
    id: &str,
    prefix: &str,
    query: Option<&str>,
    context: OpContext,
    content_type: &'static str,
) -> Response {
    let Some(note_id) = record_id(id) else {
        return error::not_found(content_type, false);
    };
    let mut parameters = Map::new();
    parameters.insert("note_id".into(), json!(note_id));
    let fields = entity_fields(query.unwrap_or_default());
    if !fields.is_null() {
        parameters.insert("entity_fields".into(), fields);
    }
    match run_operation(context, content_type, false, move |context| {
        op_note_thread(context, Some(&Value::Object(parameters)))
    })
    .await
    {
        Ok(value) => data_response(
            value,
            Some(json!({
                "self": format!("{prefix}/entity/notes/{id}/thread_contents")
            })),
            content_type,
        ),
        Err(response) => response,
    }
}

/// Validate and expand a hierarchy path using the shared navigation engine.
async fn hierarchy_expand(body: &[u8], context: OpContext, content_type: &'static str) -> Response {
    let object = match object_body(body, content_type) {
        Ok(object) => object,
        Err(response) => return response,
    };
    let mut failures = Failures::default();
    if !object.get("path").is_some_and(Value::is_string) {
        failures.add(
            &["path"],
            if object.contains_key("path") {
                "must be a string"
            } else {
                "is missing"
            },
        );
    }
    if !failures.is_empty() {
        return validation_error(failures, content_type);
    }
    match run_operation(context, content_type, true, move |context| {
        op_nav_expand(context, Some(&Value::Object(object)))
    })
    .await
    {
        Ok(value) => data_response(value, None, content_type),
        Err(response) => response,
    }
}

/// Validate and run a hierarchy search using the shared navigation engine.
async fn hierarchy_search(body: &[u8], context: OpContext, content_type: &'static str) -> Response {
    let object = match object_body(body, content_type) {
        Ok(object) => object,
        Err(response) => return response,
    };
    let mut failures = Failures::default();
    if !object.get("search_criteria").is_some_and(Value::is_object) {
        failures.add(
            &["search_criteria"],
            if object.contains_key("search_criteria") {
                "must be a hash"
            } else {
                "is missing"
            },
        );
    }
    if !failures.is_empty() {
        return validation_error(failures, content_type);
    }
    match run_operation(context, content_type, true, move |context| {
        op_nav_search(context, Some(&Value::Object(object)))
    })
    .await
    {
        Ok(value) => data_response(value, None, content_type),
        Err(response) => response,
    }
}

/// Update the calling user's Project access time without changing the Project.
async fn update_last_accessed(
    id: &str,
    body: &[u8],
    context: OpContext,
    content_type: &'static str,
) -> Response {
    let Some(project_id) = record_id(id) else {
        return error::not_found(content_type, false);
    };
    let object = if body.is_empty() {
        Map::new()
    } else {
        match object_body(body, content_type) {
            Ok(object) => object,
            Err(response) => return response,
        }
    };
    let mut parameters = object;
    parameters.insert("project_id".into(), json!(project_id));
    if !parameters.contains_key("user_id") {
        let mut failures = Failures::default();
        failures.add(&["user_id"], "is missing");
        return validation_error(failures, content_type);
    }
    match run_operation(context, content_type, false, move |context| {
        op_update_project_last_accessed(context, Some(&Value::Object(parameters)))
    })
    .await
    {
        Ok(value) => data_response(value, Some(json!({})), content_type),
        Err(response) => response,
    }
}

/// Read whitelisted preferences and add a self link only for filtered reads.
async fn preferences(
    prefix: &str,
    query: Option<&str>,
    context: OpContext,
    content_type: &'static str,
) -> Response {
    let parsed = super::params::parse_query(query.unwrap_or_default());
    let requested = parsed
        .get("prefs")
        .and_then(Value::as_str)
        .map(|value| {
            value
                .split(',')
                .map(|item| Value::String(item.to_owned()))
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let filtered = parsed.contains_key("prefs");
    let parameters = json!({"prefs": requested});
    match run_operation(context, content_type, false, move |context| {
        op_preferences_read(context, Some(&parameters))
    })
    .await
    {
        Ok(value) => {
            let links = filtered.then(
                || json!({"self": format!("{prefix}/preferences?{}", query.unwrap_or_default())}),
            );
            data_response(value, links, content_type)
        }
        Err(response) => response,
    }
}

/// Read permission groups, or one group's access to an entity type or its fields.
async fn permission_groups(
    parts: &[&str],
    prefix: &str,
    query: Option<&str>,
    context: OpContext,
    content_type: &'static str,
) -> Response {
    let raw = super::params::parse_query(query.unwrap_or_default());
    let mut parameters = Map::new();
    if let Some(kind) = raw.get("permission_rule_set_entity_type") {
        if !matches!(kind.as_str(), Some("HumanUser" | "ApiUser")) {
            let mut failures = Failures::default();
            failures.add(
                &["permission_rule_set_entity_type"],
                "must be one of: HumanUser, ApiUser",
            );
            return validation_error(failures, content_type);
        }
        parameters.insert("permission_rule_set_entity_type".into(), kind.clone());
    }
    let path = format!("{prefix}/{}", parts.join("/"));
    let fields = parts.last() == Some(&"fields");
    let group = match parts {
        [_, _, code, _, entity, ..] => {
            match resolve_entity_type(entity, &context, content_type).await {
                Ok(kind) => {
                    parameters.insert("type".into(), json!(kind));
                    parameters.insert("permission_group_code".into(), json!(code));
                    true
                }
                Err(response) => return response,
            }
        }
        _ => false,
    };
    match run_operation(context, content_type, false, move |context| {
        let parameters = Value::Object(parameters);
        if group {
            op_permission_access(context, Some(&parameters), fields)
        } else {
            op_permission_groups(context, Some(&parameters))
        }
    })
    .await
    {
        Ok(value) => data_response(value, Some(json!({"self": path})), content_type),
        Err(response) => response,
    }
}

/// Return the source server's stable preference-update failure.
fn preferences_update(content_type: &'static str) -> Response {
    RestError {
        status: StatusCode::BAD_REQUEST,
        code: 111,
        title: "Updating the preferences is not available".into(),
        source: Value::Null,
        detail: Value::Null,
        id: None,
        crud_error_uuid: false,
    }
    .render(content_type, false)
}

/// Read a work schedule for its date range and optional Project or user.
async fn work_schedule_read(
    prefix: &str,
    query: Option<&str>,
    context: OpContext,
    content_type: &'static str,
) -> Response {
    let query = query.unwrap_or_default();
    let raw = super::params::parse_query(query);
    let mut failures = Failures::default();
    let start_date = required_string(&raw, "start_date", &mut failures);
    let end_date = required_string(&raw, "end_date", &mut failures);
    let project_id = optional_id(&raw, "project_id", &mut failures);
    let user_id = optional_id(&raw, "user_id", &mut failures);
    if !failures.is_empty() {
        return validation_error(failures, content_type);
    }
    let mut parameters = Map::new();
    parameters.insert("start_date".into(), json!(start_date));
    parameters.insert("end_date".into(), json!(end_date));
    if let Some(project_id) = project_id {
        parameters.insert(
            "project".into(),
            json!({"type": "Project", "id": project_id}),
        );
    }
    if let Some(user_id) = user_id {
        parameters.insert("user".into(), json!({"type": "HumanUser", "id": user_id}));
    }
    match run_operation(context, content_type, false, move |context| {
        op_work_schedule_read(context, Some(&Value::Object(parameters)))
    })
    .await
    {
        Ok(value) => {
            let mut query_pairs = vec![
                ("start_date", start_date.unwrap_or_default()),
                ("end_date", end_date.unwrap_or_default()),
            ];
            if let Some(id) = project_id {
                query_pairs.push(("project_id", id.to_string()));
            }
            if let Some(id) = user_id {
                query_pairs.push(("user_id", id.to_string()));
            }
            let encoded = form_urlencoded::Serializer::new(String::new())
                .extend_pairs(query_pairs)
                .finish();
            data_response(
                value,
                Some(json!({
                    "self": format!("{prefix}/schedule/work_day_rules?{encoded}")
                })),
                content_type,
            )
        }
        Err(response) => response,
    }
}

/// Parse a required string query parameter and collect its validation error.
fn required_string(
    raw: &Map<String, Value>,
    name: &'static str,
    failures: &mut Failures,
) -> Option<String> {
    match raw.get(name) {
        None => {
            failures.add(&[name], "is missing");
            None
        }
        Some(Value::String(value)) if !value.is_empty() => Some(value.clone()),
        Some(_) => {
            failures.add(&[name], "must be a string");
            None
        }
    }
}

/// Parse an optional positive integer query parameter and collect errors.
fn optional_id(
    raw: &Map<String, Value>,
    name: &'static str,
    failures: &mut Failures,
) -> Option<i64> {
    match raw.get(name) {
        None => None,
        Some(Value::String(value)) => match value.parse::<i64>() {
            Ok(id) if id >= 0 => Some(id),
            _ => {
                failures.add(&[name], "must be an integer");
                None
            }
        },
        Some(_) => {
            failures.add(&[name], "must be an integer");
            None
        }
    }
}

/// Convert a work-schedule request body into the shared operation parameters.
fn work_schedule_parameters(
    body: &[u8],
    content_type: &'static str,
) -> Result<Map<String, Value>, Response> {
    let object = object_body(body, content_type)?;
    let mut failures = Failures::default();
    let date = object.get("date").and_then(Value::as_str);
    if date.is_none() {
        failures.add(
            &["date"],
            if object.contains_key("date") {
                "must be a string"
            } else {
                "is missing"
            },
        );
    }
    let working = object.get("working").and_then(Value::as_bool);
    if working.is_none() {
        failures.add(
            &["working"],
            if object.contains_key("working") {
                "must be a boolean"
            } else {
                "is missing"
            },
        );
    }
    let project_id = body_id(&object, "project_id", &mut failures);
    let user_id = body_id(&object, "user_id", &mut failures);
    if !failures.is_empty() {
        return Err(validation_error(failures, content_type));
    }
    let mut parameters = Map::new();
    for (name, value) in object {
        parameters.insert(name, value);
    }
    if let Some(project_id) = project_id {
        parameters.insert(
            "project".into(),
            json!({"type": "Project", "id": project_id}),
        );
    }
    if let Some(user_id) = user_id {
        parameters.insert("user".into(), json!({"type": "HumanUser", "id": user_id}));
    }
    Ok(parameters)
}

/// Parse an optional integer from a JSON body and collect validation errors.
fn body_id(
    object: &Map<String, Value>,
    name: &'static str,
    failures: &mut Failures,
) -> Option<i64> {
    match object.get(name) {
        None => None,
        Some(value) => match value.as_i64() {
            Some(id) if id >= 0 => Some(id),
            _ => {
                failures.add(&[name], "must be an integer");
                None
            }
        },
    }
}

/// Add request dates and a date-range self link when updating a work schedule.
async fn work_schedule_update(
    prefix: &str,
    body: &[u8],
    context: OpContext,
    content_type: &'static str,
) -> Response {
    let parameters = match work_schedule_parameters(body, content_type) {
        Ok(parameters) => parameters,
        Err(response) => return response,
    };
    let date = parameters
        .get("date")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let parameters_for_op = Value::Object(parameters);
    match run_operation(context, content_type, false, move |context| {
        op_work_schedule_update(context, Some(&parameters_for_op), None)
    })
    .await
    {
        Ok(value) => {
            let path = format!("{prefix}/schedule/work_day_rules");
            let link = format!("{path}?start_date={date}&end_date={date}");
            data_response(value, Some(json!({"self": link})), content_type)
        }
        Err(response) => response,
    }
}

/// Report that the site does not provide Identity license information.
fn license_info(content_type: &'static str) -> Response {
    RestError {
        status: StatusCode::UNAUTHORIZED,
        code: 110,
        title: "License information is available only for Identity enabled sites".into(),
        source: Value::Null,
        detail: Value::Null,
        id: None,
        crud_error_uuid: false,
    }
    .render(content_type, false)
}

/// Read subscription assignments, or return the default unconfigured-site fault.
async fn subscriptions_read(context: OpContext, content_type: &'static str) -> Response {
    if !context.options.user_subscriptions {
        return subscription_not_found(content_type);
    }
    match run_operation(context, content_type, false, op_user_subscriptions_read).await {
        Ok(value) => json_response(value, content_type),
        Err(response) => response,
    }
}

/// Store per-user subscriptions and report individual failures with HTTP 207.
async fn subscriptions_create(
    body: &[u8],
    context: OpContext,
    content_type: &'static str,
) -> Response {
    if !context.options.user_subscriptions {
        return subscription_not_found(content_type);
    }
    let object = match object_body(body, content_type) {
        Ok(object) => object,
        Err(response) => return response,
    };
    let operations = object
        .into_iter()
        .map(|(id, subscription)| {
            let user_id = id.parse::<i64>().ok();
            (user_id, id, subscription)
        })
        .collect::<Vec<_>>();
    let count = operations.len();
    let update = tokio::task::spawn_blocking(move || {
        let mut results = Map::new();
        let mut failures = 0usize;
        for (user_id, key, subscription) in operations {
            if user_id.is_none() {
                failures += 1;
                results.insert(key, json!("Invalid HumanUser ID"));
                continue;
            }
            let request = json!({key.clone(): subscription});
            match op_user_subscriptions_create(&context, Some(&request)) {
                Ok(answer) => {
                    let error = answer.get(&key).cloned().unwrap_or(Value::Null);
                    failures += usize::from(!error.is_null());
                    results.insert(key, error);
                }
                Err(OpError::Fault(fault)) => {
                    failures += 1;
                    results.insert(key, json!(fault.message));
                }
                Err(OpError::Internal(error)) => return Err(error),
            }
        }
        Ok::<_, Box<dyn std::error::Error + Send + Sync>>((results, failures))
    })
    .await;
    let (results, failures) = match update {
        Ok(Ok(value)) => value,
        Ok(Err(error)) => {
            eprintln!("REST subscription update failed: {error}");
            return error::server_error(content_type);
        }
        Err(error) => {
            eprintln!("REST subscription update task failed: {error}");
            return error::server_error(content_type);
        }
    };
    let status = if failures == 0 {
        StatusCode::OK
    } else if count > failures {
        StatusCode::MULTI_STATUS
    } else {
        StatusCode::BAD_REQUEST
    };
    (
        status,
        [(header::CONTENT_TYPE, content_type)],
        Value::Object(results).to_string(),
    )
        .into_response()
}

/// Return the reference's response when subscription management is unavailable.
fn subscription_not_found(content_type: &'static str) -> Response {
    RestError {
        status: StatusCode::NOT_FOUND,
        code: -1,
        title: "Not Found".into(),
        source: Value::Null,
        detail: json!("Not available in non-identity context"),
        id: None,
        crud_error_uuid: false,
    }
    .render(content_type, false)
}

/// Export one Page layout as CSV or report the retired-Page text fault.
async fn export_page(
    page: &str,
    layout: Option<&str>,
    context: OpContext,
    accept: Option<&str>,
    content_type: &'static str,
) -> Response {
    let Some((path_name, format)) = export_path(layout.unwrap_or(page)) else {
        return error::not_found(content_type, false);
    };
    let page_id = if layout.is_some() {
        record_id(page)
    } else {
        record_id(path_name)
    };
    let Some(page_id) = page_id else {
        return error::not_found(content_type, false);
    };
    if format != "csv" {
        return error::not_found(content_type, false);
    }
    if accept.is_some_and(|accept| !accept.split(',').any(|value| value.trim() == "text/csv")) {
        return (
            StatusCode::NOT_ACCEPTABLE,
            [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
            " ",
        )
            .into_response();
    }
    let mut parameters = Map::new();
    parameters.insert("page_id".into(), json!(page_id));
    parameters.insert("format".into(), json!(format));
    if layout.is_some() {
        parameters.insert("layout_name".into(), json!(path_name));
    }
    let result = tokio::task::spawn_blocking(move || {
        op_export_page(&context, Some(&Value::Object(parameters)))
    })
    .await;
    let result = match result {
        Ok(result) => result,
        Err(error) => {
            eprintln!("REST export operation task failed: {error}");
            return error::server_error(content_type);
        }
    };
    match result {
        Ok(Value::String(csv)) => (
            StatusCode::OK,
            [(header::CONTENT_TYPE, "text/csv; charset=utf-8")],
            csv,
        )
            .into_response(),
        Ok(value) => json_response(value, content_type),
        Err(OpError::Fault(fault))
            if fault
                .message
                .starts_with("Trying to perform export for retired Page id=") =>
        {
            (
                StatusCode::UNPROCESSABLE_ENTITY,
                [(header::CONTENT_TYPE, "text/csv; charset=utf-8")],
                fault.message,
            )
                .into_response()
        }
        Err(error) => operation_error(error, content_type, false),
    }
}

/// Read a cloned OpenAPI document and rewrite its server origin for this request.
async fn spec(path: &str, context: OpContext, content_type: &'static str) -> Response {
    let database = context.database;
    let path_for_lookup = path.to_owned();
    let stored = tokio::task::spawn_blocking(move || {
        let connection = database.open_read_only()?;
        let exists: bool = connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='_fake_sg_rest_metadata')",
            [],
            |row| row.get(0),
        )?;
        if !exists {
            return Ok::<_, rusqlite::Error>(None);
        }
        connection
            .query_row(
                "SELECT content_type, body, source_origin FROM _fake_sg_rest_metadata WHERE path = ?1",
                [&path_for_lookup],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, String>(2)?)),
            )
            .optional()
    })
    .await;
    let (source_type, body, source_origin) = match stored {
        Ok(Ok(Some(value))) => value,
        Ok(Ok(None)) => return error::not_found(content_type, false),
        Ok(Err(error)) => {
            eprintln!("REST spec lookup failed: {error}");
            return error::server_error(content_type);
        }
        Err(error) => {
            eprintln!("REST spec lookup task failed: {error}");
            return error::server_error(content_type);
        }
    };
    let origin = context.origin.unwrap_or_default();
    let body = rewrite_spec_servers(path, &body, &source_origin, &origin);
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, source_type)
        .body(axum::body::Body::from(body))
        .unwrap_or_else(|error| {
            eprintln!("REST spec response construction failed: {error}");
            error::server_error(content_type)
        })
}

/// Rewrite stored JSON or YAML server URLs from the source site to this request origin.
fn rewrite_spec_servers(path: &str, body: &str, source: &str, request: &str) -> String {
    if source.is_empty() || request.is_empty() {
        return body.to_owned();
    }
    if path == "spec.json"
        && let Ok(mut document) = serde_json::from_str::<Value>(body)
        && let Some(servers) = document.get_mut("servers").and_then(Value::as_array_mut)
    {
        for server in servers {
            if let Some(url) = server
                .get_mut("url")
                .and_then(|value| value.as_str())
                .map(str::to_owned)
            {
                server["url"] = Value::String(url.replacen(source, request, 1));
            }
        }
        return document.to_string();
    }
    if path != "spec.yaml" {
        return body.to_owned();
    }
    let mut rewritten = String::with_capacity(body.len());
    let mut in_servers = false;
    let mut servers_indent = 0usize;
    for line in body.split_inclusive('\n') {
        let trimmed = line.trim_start();
        let indent = line.len() - trimmed.len();
        if trimmed.starts_with("servers:") {
            in_servers = true;
            servers_indent = indent;
        } else if in_servers
            && !trimmed.trim().is_empty()
            && !trimmed.starts_with('#')
            && indent <= servers_indent
        {
            in_servers = false;
        }
        if in_servers
            && (trimmed.starts_with("servers:")
                || trimmed.starts_with("- url:")
                || trimmed.starts_with("url:")
                || trimmed.contains("{url:"))
        {
            rewritten.push_str(&line.replace(source, request));
        } else {
            rewritten.push_str(line);
        }
    }
    rewritten
}

#[cfg(test)]
mod tests {
    //! Check REST route recognition and server-origin rewriting.

    use super::*;

    /// Recognize the Phase 7 routes without capturing unrelated REST paths.
    #[test]
    fn recognizes_social_and_site_routes() {
        for (method, path) in [
            (Method::POST, "entity/human_users/12/follow"),
            (Method::PUT, "entity/shots/12/unfollow"),
            (Method::GET, "entity/human_users/12/following"),
            (Method::GET, "entity/assets/12/followers"),
            (Method::GET, "entity/assets/12/activity_stream"),
            (Method::GET, "entity/notes/12/thread_contents"),
            (Method::POST, "hierarchy/_expand"),
            (Method::PUT, "schedule/work_day_rules"),
            (Method::GET, "exports/page/12.csv"),
            (Method::GET, "spec.yaml"),
        ] {
            assert!(is_route(&method, path), "{method} {path}");
        }
        assert!(!is_route(&Method::GET, "entity/assets/12/code"));
        assert!(!is_route(&Method::POST, "entity/assets/12/follow"));
    }

    /// Rewrite only server URLs in a JSON OpenAPI document.
    #[test]
    fn rewrites_json_spec_server_origins() {
        let body = r#"{"servers":[{"url":"https://source.example/api/v1.1"}],"externalDocs":{"url":"https://source.example/docs"}}"#;
        let rewritten = rewrite_spec_servers(
            "spec.json",
            body,
            "https://source.example",
            "http://localhost:9000",
        );
        let document: Value = serde_json::from_str(&rewritten).unwrap();
        assert_eq!(
            document["servers"][0]["url"],
            "http://localhost:9000/api/v1.1"
        );
        assert_eq!(
            document["externalDocs"]["url"],
            "https://source.example/docs"
        );
    }

    /// Rewrite YAML server URLs without changing other references to the source site.
    #[test]
    fn rewrites_yaml_spec_server_origins() {
        let body = "servers:\n  - url: https://source.example/api/v1.1\nexternalDocs:\n  url: https://source.example/docs\n";
        assert_eq!(
            rewrite_spec_servers(
                "spec.yaml",
                body,
                "https://source.example",
                "http://localhost:9000",
            ),
            "servers:\n  - url: http://localhost:9000/api/v1.1\nexternalDocs:\n  url: https://source.example/docs\n"
        );
    }
}
