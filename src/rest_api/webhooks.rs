//! REST endpoints for webhooks and their deliveries.
//!
//! Parameter checks and their messages follow the reference server, which
//! validates requests even on a site without webhooks. Successful answers
//! follow Autodesk's REST documentation, because the reference site has the
//! feature turned off. Unlike a hosted site, local target URLs are accepted.

use axum::{
    http::{Method, StatusCode},
    response::{IntoResponse, Response},
};
use chrono::Utc;
use reqwest::Url;
use serde_json::{Map, Value, json};

use crate::{
    shotgun_api::{self, OpContext},
    webhooks::{self, Dispatcher, Settings, Webhook, WebhookResult},
};

use super::{
    envelope::{canonical_link, to_query},
    error,
    params::{
        DEFAULT_PAGE_SIZE, Failures, MAX_PAGE_SIZE, coerce_boolean, coerce_integer, page_integer,
        parse_query,
    },
};

/// The actions a webhook can subscribe to for an entity type.
const ACTIONS: [&str; 4] = ["create", "update", "delete", "revive"];
/// The most bytes a delivery's acknowledgement holds.
const ACKNOWLEDGEMENT_LIMIT: usize = 4096;

/// One webhook request after authentication.
pub(super) struct WebhookRequest<'a> {
    pub(super) method: &'a Method,
    /// The path below the version prefix.
    pub(super) route: &'a str,
    pub(super) prefix: &'static str,
    pub(super) query: Option<&'a str>,
    pub(super) body: &'a [u8],
    pub(super) content_type: &'static str,
}

/// Return whether a method and path belong to a webhook endpoint.
///
/// Paths whose ID is not a UUID reach the generic `Not Found` answer.
pub(super) fn is_route(method: &Method, route: &str) -> bool {
    let read = *method == Method::GET || *method == Method::HEAD;
    let post = *method == Method::POST;
    let put = *method == Method::PUT;
    match route.split('/').collect::<Vec<_>>().as_slice() {
        ["webhook", "hooks"] => read || post,
        ["webhook", "hooks", id] => is_uuid(id) && (read || put || *method == Method::DELETE),
        ["webhook", "hooks", id, "test_connection"] => is_uuid(id) && post,
        ["webhook", "hooks", id, "deliveries"] => is_uuid(id) && read,
        ["webhook", "deliveries", id] => is_uuid(id) && (read || put),
        ["webhook", "deliveries", id, "redeliver"] => is_uuid(id) && post,
        _ => false,
    }
}

/// Return whether text is a hyphenated hexadecimal UUID.
fn is_uuid(text: &str) -> bool {
    text.len() == 36
        && text.bytes().enumerate().all(|(index, byte)| {
            if matches!(index, 8 | 13 | 18 | 23) {
                byte == b'-'
            } else {
                byte.is_ascii_hexdigit()
            }
        })
}

/// Run a webhook endpoint and render internal failures as server errors.
pub(super) async fn dispatch(
    request: WebhookRequest<'_>,
    context: OpContext,
    dispatcher: Dispatcher,
) -> Response {
    let content_type = request.content_type;
    match run(request, context, dispatcher).await {
        Ok(response) => response,
        Err(error) => {
            eprintln!("REST webhook request failed: {error}");
            error::server_error(content_type)
        }
    }
}

/// Validate a request's parameters, then read or change webhooks.
async fn run(
    request: WebhookRequest<'_>,
    context: OpContext,
    dispatcher: Dispatcher,
) -> WebhookResult<Response> {
    let content_type = request.content_type;
    let query = parse_query(request.query.unwrap_or_default());
    // Bodies that aren't JSON objects count as empty, so required keys are reported.
    let body = match serde_json::from_slice(request.body) {
        Ok(Value::Object(body)) => body,
        _ => Map::new(),
    };
    let path = format!("{}/{}", request.prefix, request.route);
    let database = context.database.clone();
    let access = context.clone();
    let allowed =
        tokio::task::spawn_blocking(move || shotgun_api::op_allows(&access, "api_webhooks_access"))
            .await??;
    let not_found = || Ok(error::not_found(content_type, false));
    let invalid = |failures: Failures| Ok(failures.into_error().render(content_type, false));
    if !allowed {
        return Ok(forbidden(content_type));
    }
    let parts: Vec<_> = request.route.split('/').collect();
    match parts.as_slice() {
        ["webhook", "hooks"] if *request.method == Method::POST => {
            let mut failures = Failures::default();
            let settings = read_settings(&body, None, &context, &mut failures);
            if !failures.is_empty() {
                return invalid(failures);
            }
            let origin = context.origin.clone().unwrap_or_default();
            let (hook, data) = tokio::task::spawn_blocking(move || {
                let id = webhooks::random_uuid()?;
                let hook = webhooks::create(&database, id, settings, &origin)?;
                let data = describe(&database, &hook)?;
                WebhookResult::Ok((hook, data))
            })
            .await??;
            Ok(answer(data, format!("{path}/{}", hook.id), content_type))
        }
        ["webhook", "hooks"] => {
            let mut failures = Failures::default();
            let page = Page::read(&query, &mut failures);
            if !failures.is_empty() {
                return invalid(failures);
            }
            let wanted = |key: &str| query.get(key).and_then(Value::as_str).map(str::to_owned);
            let (status, url) = (wanted("status"), wanted("url"));
            let hooks = tokio::task::spawn_blocking(move || {
                webhooks::list(&database)?
                    .iter()
                    .map(|hook| describe(&database, hook))
                    .collect::<WebhookResult<Vec<_>>>()
            })
            .await??;
            let hooks = hooks
                .into_iter()
                .filter(|hook| status_matches(hook, status.as_deref()))
                .filter(|hook| url.as_deref().is_none_or(|url| hook["url"] == url))
                .collect();
            Ok(page.answer(hooks, &path, &query, content_type))
        }
        ["webhook", "hooks", id] if *request.method == Method::DELETE => {
            let id = (*id).to_owned();
            let deleted =
                tokio::task::spawn_blocking(move || webhooks::delete(&database, &id)).await??;
            if deleted {
                Ok(no_content())
            } else {
                not_found()
            }
        }
        ["webhook", "hooks", id] if *request.method == Method::PUT => {
            let mut failures = Failures::default();
            if !SETTING_KEYS.iter().any(|key| body.contains_key(*key)) {
                failures.add(
                    &["ensure_field_present"],
                    "at least one field must be provided",
                );
                return invalid(failures);
            }
            let id = (*id).to_owned();
            let store = database.clone();
            let found = tokio::task::spawn_blocking(move || webhooks::find(&store, &id)).await??;
            let current = found.as_ref().map(|hook| &hook.settings);
            let settings = read_settings(
                &body,
                Some(current.unwrap_or(&blank_settings())),
                &context,
                &mut failures,
            );
            if !failures.is_empty() {
                return invalid(failures);
            }
            let Some(mut hook) = found else {
                return not_found();
            };
            let restart = body.get("status").and_then(Value::as_str) == Some("active");
            let data = tokio::task::spawn_blocking(move || {
                webhooks::update(&database, &mut hook, settings, restart)?;
                describe(&database, &hook)
            })
            .await??;
            Ok(answer(data, path, content_type))
        }
        ["webhook", "hooks", id] => {
            let id = (*id).to_owned();
            let data = tokio::task::spawn_blocking(move || {
                webhooks::find(&database, &id)?
                    .map(|hook| describe(&database, &hook))
                    .transpose()
            })
            .await??;
            data.map_or_else(not_found, |data| Ok(answer(data, path, content_type)))
        }
        ["webhook", "hooks", id, "test_connection"] => {
            let id = (*id).to_owned();
            // The reference answers 204 whether or not the webhook exists.
            if let Some(hook) =
                tokio::task::spawn_blocking(move || webhooks::find(&database, &id)).await??
            {
                dispatcher.test(hook)?;
            }
            Ok(no_content())
        }
        ["webhook", "hooks", id, "deliveries"] => {
            let mut failures = Failures::default();
            let filters = DeliveryFilters::read(&query, &mut failures);
            let page = Page::read(&query, &mut failures);
            if !failures.is_empty() {
                return invalid(failures);
            }
            let id = (*id).to_owned();
            let found = tokio::task::spawn_blocking(move || {
                if webhooks::find(&database, &id)?.is_none() {
                    return Ok(None);
                }
                webhooks::deliveries(&database, &id).map(Some)
            })
            .await??;
            let Some(mut deliveries) = found else {
                return not_found();
            };
            deliveries.retain(|delivery| filters.matches(delivery));
            Ok(page.answer(deliveries, &path, &query, content_type))
        }
        ["webhook", "deliveries", id, "redeliver"] => {
            if dispatcher.redeliver((*id).to_owned()).await? {
                Ok(no_content())
            } else {
                not_found()
            }
        }
        ["webhook", "deliveries", id] => {
            let mut note = None;
            if *request.method == Method::PUT {
                let mut failures = Failures::default();
                match body.get("acknowledgement") {
                    None | Some(Value::Null) => {}
                    Some(Value::String(text)) if text.len() > ACKNOWLEDGEMENT_LIMIT => {
                        failures.add(&["acknowledgement"], "must be 4096 bytes long or less");
                    }
                    Some(Value::String(text)) => note = Some(text.clone()),
                    Some(_) => failures.add(&["acknowledgement"], "must be a string"),
                }
                if !failures.is_empty() {
                    return invalid(failures);
                }
            }
            let id = (*id).to_owned();
            let data = tokio::task::spawn_blocking(move || {
                if let Some(note) = note {
                    webhooks::acknowledge(&database, &id, &note)?;
                }
                webhooks::delivery(&database, &id)
            })
            .await??;
            data.map_or_else(not_found, |data| Ok(answer(data, path, content_type)))
        }
        _ => not_found(),
    }
}

/// Body keys that change a webhook.
const SETTING_KEYS: [&str; 10] = [
    "url",
    "entity_types",
    "event_type",
    "token",
    "projects",
    "name",
    "description",
    "validate_ssl_cert",
    "batch_deliveries",
    "status",
];

/// Settings of a webhook before a client chose any.
fn blank_settings() -> Settings {
    Settings {
        url: String::new(),
        entity_types: json!({}),
        event_type: None,
        token: None,
        projects: Vec::new(),
        name: None,
        description: None,
        validate_ssl_cert: true,
        batch_deliveries: false,
        disabled: false,
    }
}

/// Apply a create or update body to a webhook's settings.
///
/// `current` holds the settings an update starts from; without it, `url` and
/// something to subscribe to are required. The reference reports wrong value
/// types before the rules that look inside values, so type checks run first.
fn read_settings(
    body: &Map<String, Value>,
    current: Option<&Settings>,
    context: &OpContext,
    failures: &mut Failures,
) -> Settings {
    let creating = current.is_none();
    let mut settings = current.cloned().unwrap_or_else(blank_settings);
    let mut texts = [None, None, None, None];
    for (slot, key) in texts
        .iter_mut()
        .zip(["token", "name", "description", "event_type"])
    {
        match body.get(key) {
            None => {}
            Some(Value::String(text)) => *slot = Some(text.clone()),
            Some(Value::Null) if key == "name" => failures.add(&[key], "must be filled"),
            Some(Value::Null) => {}
            Some(_) => failures.add(&[key], "must be a string"),
        }
    }
    let [token, name, description, event_type] = texts;
    settings.token = token.or(settings.token);
    settings.name = name.or(settings.name);
    settings.description = description.or(settings.description);
    for (key, target) in [
        ("validate_ssl_cert", &mut settings.validate_ssl_cert),
        ("batch_deliveries", &mut settings.batch_deliveries),
    ] {
        if let Some(value) = body.get(key) {
            match coerce_boolean(value) {
                Some(flag) => *target = flag,
                None => failures.add(&[key], "must be boolean"),
            }
        }
    }
    if !creating && let Some(status) = body.get("status") {
        match status.as_str() {
            Some("active") => settings.disabled = false,
            Some("disabled") => settings.disabled = true,
            _ => failures.add(&["status"], "must be one of: active, disabled"),
        }
    }
    let projects = body.get("projects").filter(|value| !value.is_null());
    if projects.is_some_and(|value| !value.is_array()) {
        failures.add(&["projects"], "must be an array");
    }
    let entity_types = body.get("entity_types").filter(|value| !value.is_null());
    if entity_types.is_some_and(|value| !value.is_object()) {
        failures.add(&["entity_types"], "must be a hash");
    }
    match body.get("url") {
        None if creating => failures.add(&["url"], "is missing"),
        None => {}
        Some(url) => match url.as_str().filter(|url| is_target(url)) {
            Some(url) => settings.url = url.to_owned(),
            None => failures.add(
                &["url"],
                "should be a valid url, not a shotgun site or reserved/internal ip address",
            ),
        },
    }
    if let Some(projects) = projects.and_then(Value::as_array) {
        let ids: Vec<_> = projects.iter().filter_map(Value::as_i64).collect();
        if ids.len() == projects.len() {
            settings.projects = ids;
        } else {
            failures.add(&["projects"], "array is not valid");
        }
    } else if body.get("projects") == Some(&Value::Null) {
        settings.projects.clear();
    }
    let types = entity_types
        .and_then(Value::as_object)
        .filter(|types| !types.is_empty());
    if let Some(types) = types {
        if subscriptions_are_valid(types, context) {
            settings.entity_types = Value::Object(types.clone());
            settings.event_type = None;
        } else {
            failures.add(&["entity_types"], "is not valid");
        }
    }
    if let Some(event_type) = event_type {
        if types.is_none() {
            settings.entity_types = json!({});
        }
        settings.event_type = Some(event_type);
    } else if types.is_none()
        && (creating || body.contains_key("entity_types"))
        && entity_types.is_none_or(Value::is_object)
    {
        failures.add(
            &["entity_types"],
            "either entity types or event type is required",
        );
    }
    settings
}

/// Return whether a URL can receive deliveries: absolute HTTP or HTTPS with a host.
fn is_target(url: &str) -> bool {
    Url::parse(url).is_ok_and(|url| matches!(url.scheme(), "http" | "https") && url.has_host())
}

/// Return whether subscriptions name known entity types and actions with field lists.
///
/// Unknown field names are accepted, as on the reference server.
fn subscriptions_are_valid(types: &Map<String, Value>, context: &OpContext) -> bool {
    let schema = context
        .schema
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    types.iter().all(|(kind, actions)| {
        schema.entities.contains_key(kind)
            && actions.as_object().is_some_and(|actions| {
                actions.iter().all(|(action, fields)| {
                    ACTIONS.contains(&action.as_str())
                        && fields
                            .as_array()
                            .is_some_and(|fields| fields.iter().all(Value::is_string))
                })
            })
    })
}

/// Build the `data` of a webhook, without its token.
fn describe(database: &crate::database::Database, hook: &Webhook) -> WebhookResult<Value> {
    let settings = &hook.settings;
    let mut data = json!({
        "id": hook.id,
        "num_deliveries": webhooks::delivery_count(database, &hook.id)?,
        "url": settings.url,
        "entity_types": settings.entity_types,
        "status": webhooks::status(database, hook)?,
        "name": settings.name,
        "description": settings.description,
        "validate_ssl_cert": settings.validate_ssl_cert,
        "batch_deliveries": settings.batch_deliveries,
    });
    if let Some(event_type) = &settings.event_type {
        data["event_type"] = json!(event_type);
    }
    Ok(data)
}

/// Match the `status` list filter; `active` means any webhook that isn't disabled.
fn status_matches(hook: &Value, status: Option<&str>) -> bool {
    match status {
        None => true,
        Some("active") => hook["status"] != "disabled",
        Some(status) => hook["status"] == status,
    }
}

/// Filters of a webhook's delivery list.
struct DeliveryFilters {
    from: i64,
    to: Option<i64>,
    entity_id: Option<i64>,
    entity_type: Option<String>,
    status: Option<String>,
    acknowledgement: Option<String>,
}

impl DeliveryFilters {
    /// Read the filters, reporting numbers in the reference's order.
    fn read(query: &Map<String, Value>, failures: &mut Failures) -> Self {
        let mut integer = |key: &str| {
            let number = coerce_integer(query.get(key)?);
            if number.is_none() {
                failures.add(&[key], "must be an integer");
            }
            number
        };
        let to = integer("to");
        let from = integer("from");
        let entity_id = integer("entity_id");
        let text = |key: &str| query.get(key).and_then(Value::as_str).map(str::to_owned);
        Self {
            from: from.unwrap_or_else(|| Utc::now().timestamp() - 24 * 60 * 60),
            to,
            entity_id,
            entity_type: text("entity_type"),
            status: text("status"),
            acknowledgement: text("acknowledgement"),
        }
    }

    /// Return whether a delivery passes every filter given.
    ///
    /// A batched delivery passes the entity filters when one of its events does.
    fn matches(&self, delivery: &Value) -> bool {
        let time = delivery["event_time"].as_i64().unwrap_or_default();
        let data = &delivery["request_body"]["data"];
        let of_entity = |event: &Value| {
            let entity = &event["entity"];
            self.entity_id.is_none_or(|id| entity["id"] == id)
                && self
                    .entity_type
                    .as_deref()
                    .is_none_or(|kind| entity["type"] == kind)
        };
        time >= self.from
            && self.to.is_none_or(|to| time <= to)
            && self
                .status
                .as_deref()
                .is_none_or(|status| delivery["status"] == status)
            && self.acknowledgement.as_deref().is_none_or(|part| {
                delivery["acknowledgement"]
                    .as_str()
                    .is_some_and(|text| text.contains(part))
            })
            && match data["deliveries"].as_array() {
                Some(events) => events.iter().any(of_entity),
                None => of_entity(data),
            }
    }
}

/// The page of a list a client asked for.
struct Page {
    size: i64,
    number: i64,
}

impl Page {
    /// Read `page[size]` and `page[number]`, recording invalid ones.
    fn read(query: &Map<String, Value>, failures: &mut Failures) -> Self {
        let empty = Map::new();
        let page = query
            .get("page")
            .and_then(Value::as_object)
            .unwrap_or(&empty);
        Self {
            size: page_integer(page, "size", Some(MAX_PAGE_SIZE), failures)
                .unwrap_or(DEFAULT_PAGE_SIZE),
            number: page_integer(page, "number", None, failures).unwrap_or(1),
        }
    }

    /// Render one page of items with links that keep the request's filters.
    fn answer(
        &self,
        items: Vec<Value>,
        path: &str,
        query: &Map<String, Value>,
        content_type: &'static str,
    ) -> Response {
        let filters: Vec<String> = query
            .iter()
            .filter(|(key, value)| *key != "page" && value.is_string())
            .map(|(key, value)| to_query(key, value))
            .collect();
        let link = |number: i64| {
            let mut entries = filters.clone();
            entries.push(to_query("page[number]", &json!(number)));
            entries.push(to_query("page[size]", &json!(self.size)));
            json!(canonical_link(path, entries))
        };
        let mut links = Map::new();
        links.insert("self".into(), link(self.number));
        links.insert("next".into(), link(self.number.saturating_add(1)));
        if self.number > 1 {
            links.insert("prev".into(), link(self.number - 1));
        }
        let size = usize::try_from(self.size).unwrap_or(usize::MAX);
        let skipped = usize::try_from(self.number - 1)
            .unwrap_or(usize::MAX)
            .saturating_mul(size);
        let data: Vec<_> = items.into_iter().skip(skipped).take(size).collect();
        super::site::json_response(json!({"data": data, "links": links}), content_type)
    }
}

/// Render one record with its `self` link.
fn answer(data: Value, link: String, content_type: &'static str) -> Response {
    super::site::json_response(json!({"data": data, "links": {"self": link}}), content_type)
}

/// Refuse a caller whose role can't manage webhooks.
///
/// The reference's answer is unknown, because its administrators had the rule.
fn forbidden(content_type: &'static str) -> Response {
    error::RestError {
        status: StatusCode::FORBIDDEN,
        code: 104,
        title: "Forbidden".into(),
        source: Value::Null,
        detail: json!("The user's permission role can't manage webhooks."),
        id: None,
        crud_error_uuid: false,
    }
    .render(content_type, false)
}

/// Make the empty response of requests that only start or remove something.
fn no_content() -> Response {
    StatusCode::NO_CONTENT.into_response()
}
