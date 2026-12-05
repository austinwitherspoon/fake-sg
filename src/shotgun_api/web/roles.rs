//! Serve the permission page's role editing endpoints.
//!
//! These create, duplicate, rename, reset, and retire roles and delete rules,
//! with the request formats, responses, and errors observed on a reference
//! site (see `UNOFFICIAL_APIS.md`). They keep each role's `PermissionRuleSet`
//! record and its users' role links in step with the permission tables.

use std::path::{Path, PathBuf};

use axum::{
    Extension, Json, Router,
    body::Bytes,
    http::{HeaderMap, StatusCode},
    response::{Html, IntoResponse, Response},
    routing::post,
};
use rusqlite::{Connection, OpenFlags, Transaction, types::Value as SqlValue};
use serde_json::{Map, Value, json};

use super::{NO_SET_PERMISSIONS, WebCaller, check_rule, page};
use crate::{
    SharedSchema,
    permissions::{self as permission_store, roles},
    schema::{self, Schema},
    shotgun_api::{not_implemented, permissions::assigned_role, write},
};

/// Register the role editing routes; the caller adds the session check.
pub(super) fn routes() -> Router {
    Router::new()
        .route(
            "/page/delete_permission_rule",
            page(post(delete_permission_rule)),
        )
        .route("/permissions/new_group", post(new_group).fallback(to_index))
        .route(
            "/page/new_permission_group",
            page(post(new_permission_group)),
        )
        .route(
            "/page/rename_permission_group",
            page(post(rename_permission_group)),
        )
        .route(
            "/permissions/reset_group",
            post(reset_group).fallback(to_index),
        )
        .route(
            "/page/reset_permission_group",
            page(post(reset_permission_group)),
        )
        .route(
            "/page/retire_permission_group",
            page(post(retire_permission_group)),
        )
}

/// Send other methods on the `/permissions` role pages to the home page, as observed.
async fn to_index(headers: HeaderMap) -> Response {
    super::redirect(&headers, "/page/index")
}

/// Parse a form body into key/value pairs; repeated keys keep every value.
fn form(body: &Bytes) -> Vec<(String, String)> {
    let body = String::from_utf8_lossy(body);
    reqwest::Url::parse(&format!("http://localhost/?{body}"))
        .map(|url| url.query_pairs().into_owned().collect())
        .unwrap_or_default()
}

/// Read a form parameter; like Rails, the last repeated value wins.
fn param<'a>(pairs: &'a [(String, String)], key: &str) -> Option<&'a str> {
    pairs
        .iter()
        .rev()
        .find(|(name, _)| name == key)
        .map(|(_, value)| value.as_str())
}

/// The source's `400` JSON error used by the role editing pages.
fn bad_request(message: impl Into<String>) -> Response {
    (
        StatusCode::BAD_REQUEST,
        Json(json!({"status": "error", "error": message.into()})),
    )
        .into_response()
}

/// What a role editing request produced, before it becomes a response.
enum Outcome {
    /// The database has no permission data.
    Unavailable,
    /// A finished response.
    Done(Response),
}

/// Run a role edit in one transaction on a blocking thread and turn it into a response.
///
/// The transaction is committed whenever the edit returns, including when it
/// returns an error response, because the source keeps partial changes.
async fn run_edit<F>(database: PathBuf, label: &'static str, edit: F) -> Response
where
    F: FnOnce(&Transaction<'_>) -> schema::Result<Outcome> + Send + 'static,
{
    let result = tokio::task::spawn_blocking(move || -> schema::Result<Outcome> {
        let mut connection = Connection::open(&database)?;
        if !permission_store::has_data(&connection)? {
            return Ok(Outcome::Unavailable);
        }
        let transaction = connection.transaction()?;
        let outcome = edit(&transaction)?;
        transaction.commit()?;
        Ok(outcome)
    })
    .await;
    match result {
        Ok(Ok(Outcome::Done(response))) => response,
        Ok(Ok(Outcome::Unavailable)) => not_implemented().into_response(),
        Ok(Err(error)) => {
            eprintln!("Shotgun {label} internal error: {error}");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
        Err(error) => {
            eprintln!("Shotgun {label} task failed: {error}");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

/// Check the caller's rule for a role edit, returning the denial response if refused.
async fn require(
    schema: &SharedSchema,
    database: &Path,
    caller: &WebCaller,
    rule_type: &'static str,
    denied: fn() -> Response,
) -> Option<Response> {
    match check_rule(
        schema.clone(),
        database.to_path_buf(),
        caller.clone(),
        rule_type,
    )
    .await
    {
        Ok(true) => None,
        Ok(false) => Some(denied()),
        Err(response) => Some(response),
    }
}

/// The `400` denial most role edits return.
fn no_set_permissions() -> Response {
    bad_request(NO_SET_PERMISSIONS)
}

/// Look up a role by a form `set_id`, or produce the source's `Invalid rule set id` error.
fn role_by_raw_id(
    transaction: &Transaction<'_>,
    raw: Option<&str>,
) -> schema::Result<Result<roles::Role, Response>> {
    let raw = raw.unwrap_or_default();
    let role = match raw.parse::<i64>() {
        Ok(id) => roles::by_id(transaction, id)?,
        Err(_) => None,
    };
    Ok(role.ok_or_else(|| bad_request(format!("Invalid rule set id: {raw}"))))
}

/// Delete rules by ID: `permission_rule_ids` is a JSON array.
///
/// IDs are converted like Ruby's `to_i` and deleted in order; an unknown ID
/// stops with `Permission Rule not found`, keeping earlier deletions.
async fn delete_permission_rule(
    Extension(schema): Extension<SharedSchema>,
    Extension(database): Extension<PathBuf>,
    Extension(caller): Extension<WebCaller>,
    body: Bytes,
) -> Response {
    let denied = || Json(json!({"error_message": NO_SET_PERMISSIONS})).into_response();
    if let Some(response) = require(&schema, &database, &caller, "set_permissions", denied).await {
        return response;
    }
    let pairs = form(&body);
    let error = |message: String| Json(json!({"error_message": message})).into_response();
    let parsed = param(&pairs, "permission_rule_ids")
        .and_then(|value| serde_json::from_str::<Value>(value).ok());
    let ids: Vec<i64> = match parsed {
        None => return error("invalid permission_rule_ids".to_owned()),
        Some(Value::Array(items)) => {
            let mut ids = Vec::with_capacity(items.len());
            for item in items {
                match ruby_to_i(&item) {
                    Ok(id) => ids.push(id),
                    Err(class) => {
                        return error(format!(
                            "undefined method 'to_i' for an instance of {class}"
                        ));
                    }
                }
            }
            ids
        }
        Some(Value::Object(_)) => {
            return error("undefined method 'to_i' for an instance of Array".to_owned());
        }
        Some(other) => {
            return error(format!(
                "undefined method 'each' for an instance of {}",
                ruby_class(&other)
            ));
        }
    };
    run_edit(database, "delete_permission_rule", move |transaction| {
        for id in ids {
            if !roles::delete_rule(transaction, id)? {
                return Ok(Outcome::Done(error("Permission Rule not found".to_owned())));
            }
        }
        Ok(Outcome::Done(
            Json(json!({"success": "SUCCESS"})).into_response(),
        ))
    })
    .await
}

/// Convert a JSON value like Ruby's `to_i`, or name the class that lacks it.
fn ruby_to_i(value: &Value) -> Result<i64, &'static str> {
    match value {
        Value::Null => Ok(0),
        Value::Number(number) => Ok(number
            .as_i64()
            .or_else(|| number.as_f64().map(|value| value.trunc() as i64))
            .unwrap_or_default()),
        Value::String(text) => {
            let text = text.trim_start();
            let (sign, digits) = match text.strip_prefix('-') {
                Some(rest) => (-1, rest),
                None => (1, text.strip_prefix('+').unwrap_or(text)),
            };
            let digits: String = digits.chars().take_while(char::is_ascii_digit).collect();
            Ok(sign * digits.parse::<i64>().unwrap_or(0))
        }
        other => Err(ruby_class(other)),
    }
}

/// Name a JSON value's Ruby class, as the source's errors do.
fn ruby_class(value: &Value) -> &'static str {
    match value {
        Value::Null => "NilClass",
        Value::Bool(true) => "TrueClass",
        Value::Bool(false) => "FalseClass",
        Value::Number(number) if number.is_f64() => "Float",
        Value::Number(_) => "Integer",
        Value::String(_) => "String",
        Value::Array(_) => "Array",
        Value::Object(_) => "Hash",
    }
}

/// Create a role by copying another and return it with every permission section.
async fn new_group(
    Extension(schema): Extension<SharedSchema>,
    Extension(database): Extension<PathBuf>,
    Extension(caller): Extension<WebCaller>,
    body: Bytes,
) -> Response {
    if let Some(response) = require(
        &schema,
        &database,
        &caller,
        "set_permissions",
        no_set_permissions,
    )
    .await
    {
        return response;
    }
    create_role(schema, database, caller, form(&body), true).await
}

/// Create a role like `new_group`, returning only the rule set (the legacy page).
///
/// The source refused this page for a copied admin role that had every rule
/// `new_group` needs, so fake-sg also requires the caller's role to be `admin`.
async fn new_permission_group(
    Extension(schema): Extension<SharedSchema>,
    Extension(database): Extension<PathBuf>,
    Extension(caller): Extension<WebCaller>,
    body: Bytes,
) -> Response {
    if let Some(response) = require_legacy(&schema, &database, &caller).await {
        return response;
    }
    create_role(schema, database, caller, form(&body), false).await
}

/// Refuse the legacy role pages unless the caller has `set_permissions` and the `admin` role.
async fn require_legacy(
    schema: &SharedSchema,
    database: &Path,
    caller: &WebCaller,
) -> Option<Response> {
    if let Some(response) = require(
        schema,
        database,
        caller,
        "set_permissions",
        no_set_permissions,
    )
    .await
    {
        return Some(response);
    }
    let (schema, database, caller) = (schema.clone(), database.to_path_buf(), caller.clone());
    let result = tokio::task::spawn_blocking(move || -> schema::Result<bool> {
        let connection = Connection::open_with_flags(&database, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        if !permission_store::has_data(&connection)? {
            return Ok(true);
        }
        let schema = schema.read().unwrap_or_else(|error| error.into_inner());
        let Some(id) = caller.0.user_id else {
            return Ok(false);
        };
        let Ok(role) = assigned_role(&schema, &connection, caller.0.claim.kind(), id) else {
            return Ok(false);
        };
        Ok(roles::by_id(&connection, role)?.is_some_and(|role| role.code == "admin"))
    })
    .await;
    match result {
        Ok(Ok(true)) => None,
        Ok(Ok(false)) => Some(no_set_permissions()),
        Ok(Err(error)) => {
            eprintln!("Shotgun legacy permission check internal error: {error}");
            Some(StatusCode::INTERNAL_SERVER_ERROR.into_response())
        }
        Err(error) => {
            eprintln!("Shotgun legacy permission check task failed: {error}");
            Some(StatusCode::INTERNAL_SERVER_ERROR.into_response())
        }
    }
}

/// Copy the `set_id` role into a new role named `new_name`.
///
/// The new role has the template's caller type, a code derived from its name,
/// the template as `parent_set_id`, and copies of the template's rules. An
/// empty name is refused rather than creating the source's unusable role.
async fn create_role(
    schema: SharedSchema,
    database: PathBuf,
    caller: WebCaller,
    pairs: Vec<(String, String)>,
    sections: bool,
) -> Response {
    run_edit(database, "new_group", move |transaction| {
        let template = match role_by_raw_id(transaction, param(&pairs, "set_id"))? {
            Ok(role) => role,
            Err(response) => return Ok(Outcome::Done(response)),
        };
        let name = param(&pairs, "new_name").unwrap_or_default();
        if name.is_empty() {
            return Ok(Outcome::Done(bad_request("Role name can't be blank")));
        }
        let description = param(&pairs, "new_description").filter(|value| !value.is_empty());
        let schema = schema.read().unwrap_or_else(|error| error.into_inner());
        let set_id = next_set_id(&schema, transaction)?;
        let role = roles::Role {
            set_id,
            entity_type: template.entity_type.clone(),
            code: unique_code(&schema, transaction, name)?,
            is_default: false,
        };
        roles::insert(
            transaction,
            &role,
            Some(name),
            description,
            Some(template.set_id),
        )?;
        roles::copy_rules(transaction, template.set_id, set_id)?;
        save_record(
            &schema,
            transaction,
            &caller,
            set_id,
            true,
            &[
                ("code", Field::Text(Some(role.code.clone()))),
                ("display_name", Field::Text(Some(name.to_owned()))),
                ("cached_display_name", Field::Text(Some(name.to_owned()))),
                ("entity_type", Field::Text(Some(role.entity_type.clone()))),
                ("description", Field::Text(description.map(str::to_owned))),
                ("parent_set", Field::Link(Some(template.set_id))),
            ],
        )?;
        let body = if sections {
            role_sections(&schema, transaction, &role)?
        } else {
            rule_set(transaction, set_id, true)?
        };
        Ok(Outcome::Done(Json(body).into_response()))
    })
    .await
}

/// Choose an unused role ID, also unused by `PermissionRuleSet` records.
fn next_set_id(schema: &Schema, transaction: &Transaction<'_>) -> schema::Result<i64> {
    let stored = roles::max_set_id(transaction)? + 1;
    if !schema.entities.contains_key("PermissionRuleSet") {
        return Ok(stored);
    }
    let record = write::next_id(transaction, "PermissionRuleSet")?;
    Ok(stored.max(record))
}

/// Derive a role code from its name like the source: lowercase ASCII letters
/// and digits are kept, every other character becomes `_`, and a taken code
/// gets `_1`, `_2`, and so on.
fn unique_code(
    schema: &Schema,
    transaction: &Transaction<'_>,
    name: &str,
) -> schema::Result<String> {
    let base: String = name
        .chars()
        .map(|character| {
            let lower = character.to_ascii_lowercase();
            if lower.is_ascii_lowercase() || lower.is_ascii_digit() {
                lower
            } else {
                '_'
            }
        })
        .collect();
    let mut code = base.clone();
    let mut suffix = 0;
    while roles::code_taken(transaction, &code)? || record_code_taken(schema, transaction, &code)? {
        suffix += 1;
        code = format!("{base}_{suffix}");
    }
    Ok(code)
}

/// Tell whether any `PermissionRuleSet` record, retired or not, has a code.
fn record_code_taken(
    schema: &Schema,
    transaction: &Transaction<'_>,
    code: &str,
) -> schema::Result<bool> {
    let Some(column) = schema
        .entities
        .get("PermissionRuleSet")
        .and_then(|entity| entity.fields.get("code"))
        .and_then(|field| field.storage.scalar_column())
    else {
        return Ok(false);
    };
    Ok(transaction.query_row(
        &format!(
            "SELECT EXISTS(SELECT 1 FROM {} WHERE {} = ?1)",
            schema::quote("PermissionRuleSet"),
            schema::quote(column)
        ),
        [code],
        |row| row.get(0),
    )?)
}

/// A `PermissionRuleSet` field value to store.
enum Field {
    /// A scalar text value.
    Text(Option<String>),
    /// A link to another role.
    Link(Option<i64>),
}

/// Create or update a role's `PermissionRuleSet` record, when the schema has one.
///
/// Fields the schema lacks are skipped. Creating also fills `created_at`,
/// `created_by`, `updated_at`, and `updated_by`; updating refreshes the last two.
fn save_record(
    schema: &Schema,
    transaction: &Transaction<'_>,
    caller: &WebCaller,
    id: i64,
    create: bool,
    fields: &[(&str, Field)],
) -> schema::Result<()> {
    let Some(entity) = schema.entities.get("PermissionRuleSet") else {
        return Ok(());
    };
    let table = schema::quote("PermissionRuleSet");
    if create {
        transaction.execute(&format!("INSERT INTO {table} (id) VALUES (?1)"), [id])?;
    }
    let mut assignments: Vec<(String, SqlValue)> = Vec::new();
    let timestamp: String =
        transaction.query_row("SELECT strftime('%Y-%m-%dT%H:%M:%SZ', 'now')", [], |row| {
            row.get(0)
        })?;
    let actor = caller
        .0
        .user_id
        .map(|user| (caller.0.claim.kind().to_owned(), user));
    let mut stamps = vec!["updated_at"];
    let mut authors = vec!["updated_by"];
    if create {
        stamps.push("created_at");
        authors.push("created_by");
    }
    for (name, value) in fields {
        let Some(field) = entity.fields.get(*name) else {
            continue;
        };
        match (
            value,
            field.storage.scalar_column(),
            field.storage.entity_columns(),
        ) {
            (Field::Text(text), Some(column), _) => assignments.push((
                column.to_owned(),
                text.clone().map_or(SqlValue::Null, SqlValue::Text),
            )),
            (Field::Link(link), _, Some((type_column, id_column))) => {
                assignments.push((
                    type_column.to_owned(),
                    link.map_or(SqlValue::Null, |_| {
                        SqlValue::Text("PermissionRuleSet".to_owned())
                    }),
                ));
                assignments.push((
                    id_column.to_owned(),
                    link.map_or(SqlValue::Null, SqlValue::Integer),
                ));
            }
            _ => {}
        }
    }
    for name in stamps {
        if let Some(column) = entity
            .fields
            .get(name)
            .and_then(|field| field.storage.scalar_column())
        {
            assignments.push((column.to_owned(), SqlValue::Text(timestamp.clone())));
        }
    }
    if let Some((kind, user)) = &actor {
        for name in authors {
            if let Some((type_column, id_column)) = entity
                .fields
                .get(name)
                .and_then(|field| field.storage.entity_columns())
            {
                assignments.push((type_column.to_owned(), SqlValue::Text(kind.clone())));
                assignments.push((id_column.to_owned(), SqlValue::Integer(*user)));
            }
        }
    }
    for (column, value) in assignments {
        transaction.execute(
            &format!(
                "UPDATE {table} SET {} = ?1 WHERE id = ?2",
                schema::quote(&column)
            ),
            rusqlite::params![value, id],
        )?;
    }
    Ok(())
}

/// Load a role's rule set for a response.
///
/// `full` gives `set_id`, `code`, `display_name`, `description`, `rule_groups`,
/// and `parent_set_id`, as `new_group` returns; otherwise only the first three
/// and `rule_groups`, as the legacy reset page returns.
fn rule_set(transaction: &Transaction<'_>, set_id: i64, full: bool) -> schema::Result<Value> {
    let role = permission_store::load_role(transaction, set_id)?
        .ok_or_else(|| std::io::Error::other("permission role disappeared"))?;
    let keys: &[&str] = if full {
        &[
            "set_id",
            "code",
            "display_name",
            "description",
            "rule_groups",
            "parent_set_id",
        ]
    } else {
        &["set_id", "code", "display_name", "rule_groups"]
    };
    Ok(Value::Object(
        keys.iter()
            .map(|key| {
                (
                    (*key).to_owned(),
                    role.get(*key).cloned().unwrap_or(Value::Null),
                )
            })
            .collect(),
    ))
}

/// Build the `new_group` / `reset_group` response: the rule set and every
/// permission section for that role, shaped like the per-role values of
/// `/permissions/data` and `/permissions/fields_data`.
fn role_sections(
    schema: &Schema,
    transaction: &Transaction<'_>,
    role: &roles::Role,
) -> schema::Result<Value> {
    let data = permission_store::load(transaction, &role.entity_type)?.unwrap_or(Value::Null);
    let code = role.code.as_str();
    let rule_set = rule_set(transaction, role.set_id, true)?;
    let identity = json!({
        "set_id": role.set_id, "code": code, "display_name": rule_set["display_name"],
    });
    let section = |name: &str, fallback: Value| {
        data.get(name)
            .and_then(|section| section.get(code))
            .cloned()
            .unwrap_or(fallback)
    };
    let loaded = permission_store::load_role(transaction, role.set_id)?.unwrap_or(Value::Null);
    let fields = permission_store::load_fields(transaction, &role.entity_type)?;
    let field_permissions = fields
        .as_ref()
        .and_then(|fields| {
            fields
                .get(code)
                .or_else(|| fields.as_object().and_then(|fields| fields.values().next()))
        })
        .map_or_else(
            || json!({}),
            |template| permission_store::field_summaries(&loaded, template, schema),
        );
    let advanced = permission_store::simple_global(&data)
        .ok()
        .and_then(|roles| {
            roles
                .as_array()?
                .iter()
                .find(|entry| entry.get("code").and_then(Value::as_str) == Some(code))
                .cloned()
        })
        .unwrap_or_else(|| {
            let mut entry = identity.clone();
            entry["permissions"] = json!([]);
            entry["see_app_permissions"] = json!([]);
            entry
        });
    let mut workflow = identity.clone();
    workflow["use_connected_workflow_permissions"] = json!([]);
    let mut result = Map::new();
    result.insert("rule_set".to_owned(), rule_set);
    result.insert(
        "entity_permissions".to_owned(),
        section("entity_permissions", json!([])),
    );
    result.insert(
        "app_permissions".to_owned(),
        section("app_permissions", json!({})),
    );
    result.insert(
        "advanced_admin_menu_items".to_owned(),
        section("advanced_admin_menu_items", json!([])),
    );
    result.insert("field_permissions".to_owned(), field_permissions);
    result.insert("advanced_permissions".to_owned(), advanced);
    result.insert(
        "connected_workflow_permissions".to_owned(),
        section("connected_workflow_permissions", workflow),
    );
    Ok(Value::Object(result))
}

/// Rename a role: `set_id`, `new_name`, and optional `new_description`.
///
/// Returns the HTML-escaped new name. The code never changes, and an empty
/// name clears the display name, as on the source.
async fn rename_permission_group(
    Extension(schema): Extension<SharedSchema>,
    Extension(database): Extension<PathBuf>,
    Extension(caller): Extension<WebCaller>,
    body: Bytes,
) -> Response {
    if let Some(response) = require(
        &schema,
        &database,
        &caller,
        "set_permissions",
        no_set_permissions,
    )
    .await
    {
        return response;
    }
    let pairs = form(&body);
    run_edit(database, "rename_permission_group", move |transaction| {
        let role = match role_by_raw_id(transaction, param(&pairs, "set_id"))? {
            Ok(role) => role,
            Err(response) => return Ok(Outcome::Done(response)),
        };
        let name = param(&pairs, "new_name").unwrap_or_default();
        let display_name = (!name.is_empty()).then_some(name);
        let description =
            param(&pairs, "new_description").map(|value| (!value.is_empty()).then_some(value));
        roles::rename(transaction, role.set_id, display_name, description)?;
        let schema = schema.read().unwrap_or_else(|error| error.into_inner());
        let mut fields = vec![
            ("display_name", Field::Text(display_name.map(str::to_owned))),
            (
                "cached_display_name",
                Field::Text(display_name.map(str::to_owned)),
            ),
        ];
        if let Some(description) = description {
            fields.push(("description", Field::Text(description.map(str::to_owned))));
        }
        save_record(&schema, transaction, &caller, role.set_id, false, &fields)?;
        Ok(Outcome::Done(Html(html_escape(name)).into_response()))
    })
    .await
}

/// Escape text for an HTML response, as Rails does.
fn html_escape(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for character in text.chars() {
        match character {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&#39;"),
            other => escaped.push(other),
        }
    }
    escaped
}

/// Replace a role's rules with copies of another role's rules and return every section.
async fn reset_group(
    Extension(schema): Extension<SharedSchema>,
    Extension(database): Extension<PathBuf>,
    Extension(caller): Extension<WebCaller>,
    body: Bytes,
) -> Response {
    if let Some(response) = require(
        &schema,
        &database,
        &caller,
        "set_permissions",
        no_set_permissions,
    )
    .await
    {
        return response;
    }
    reset_role(schema, database, caller, form(&body), true).await
}

/// Reset a role like `reset_group`, returning only the rule set (the legacy page).
async fn reset_permission_group(
    Extension(schema): Extension<SharedSchema>,
    Extension(database): Extension<PathBuf>,
    Extension(caller): Extension<WebCaller>,
    body: Bytes,
) -> Response {
    if let Some(response) = require_legacy(&schema, &database, &caller).await {
        return response;
    }
    reset_role(schema, database, caller, form(&body), false).await
}

/// Replace `reset_permission_group_code`'s rules with `copy_permission_group_code`'s.
///
/// Any stored role can be the source, including another caller type's
/// template; the reset role keeps its name and parent.
async fn reset_role(
    schema: SharedSchema,
    database: PathBuf,
    caller: WebCaller,
    pairs: Vec<(String, String)>,
    sections: bool,
) -> Response {
    run_edit(database, "reset_group", move |transaction| {
        let mut found = Vec::new();
        for key in ["reset_permission_group_code", "copy_permission_group_code"] {
            let code = param(&pairs, key).unwrap_or_default();
            match roles::by_code(transaction, code)? {
                Some(role) => found.push(role),
                None => {
                    return Ok(Outcome::Done(bad_request(format!(
                        "Invalid rule set code: {code}"
                    ))));
                }
            }
        }
        let source = found.pop().expect("two roles were found");
        let target = found.pop().expect("two roles were found");
        roles::delete_rules(transaction, target.set_id)?;
        roles::copy_rules(transaction, source.set_id, target.set_id)?;
        let schema = schema.read().unwrap_or_else(|error| error.into_inner());
        save_record(&schema, transaction, &caller, target.set_id, false, &[])?;
        let body = if sections {
            role_sections(&schema, transaction, &target)?
        } else {
            rule_set(transaction, target.set_id, false)?
        };
        Ok(Outcome::Done(Json(body).into_response()))
    })
    .await
}

/// Retire a role, moving its users to `retarget_set_id` or to no role for `-1`.
///
/// Retiring an already retired role succeeds again. The role's
/// `PermissionRuleSet` record is retired and its rules are removed.
async fn retire_permission_group(
    Extension(schema): Extension<SharedSchema>,
    Extension(database): Extension<PathBuf>,
    Extension(caller): Extension<WebCaller>,
    body: Bytes,
) -> Response {
    if let Some(response) = require(
        &schema,
        &database,
        &caller,
        "admin_ui_access",
        no_set_permissions,
    )
    .await
    {
        return response;
    }
    let pairs = form(&body);
    run_edit(database, "retire_permission_group", move |transaction| {
        let schema = schema.read().unwrap_or_else(|error| error.into_inner());
        let raw = param(&pairs, "set_id").unwrap_or_default();
        let retired = match raw.parse::<i64>() {
            Ok(id) => match roles::by_id(transaction, id)? {
                Some(role) => Some(role),
                None if schema.entities.contains_key("PermissionRuleSet")
                    && write::is_retired(transaction, "PermissionRuleSet", id)? =>
                {
                    return Ok(Outcome::Done(Html("SUCCESS").into_response()));
                }
                None => None,
            },
            Err(_) => None,
        };
        let Some(role) = retired else {
            return Ok(Outcome::Done(bad_request(format!(
                "Invalid rule set id: {raw}"
            ))));
        };
        let raw_target = param(&pairs, "retarget_set_id").unwrap_or_default();
        let target = match raw_target.parse::<i64>() {
            Ok(-1) => None,
            Ok(id) if roles::by_id(transaction, id)?.is_some() => Some(id),
            _ => {
                return Ok(Outcome::Done(bad_request(format!(
                    "Invalid rule set id: {raw_target}"
                ))));
            }
        };
        retarget_users(&schema, transaction, &role, target)?;
        roles::delete(transaction, role.set_id)?;
        if schema.entities.contains_key("PermissionRuleSet") {
            save_record(&schema, transaction, &caller, role.set_id, false, &[])?;
            write::mark_retired(transaction, "PermissionRuleSet", role.set_id)?;
        }
        Ok(Outcome::Done(Html("SUCCESS").into_response()))
    })
    .await
}

/// Point every user of a role's caller type at another role, or at none.
fn retarget_users(
    schema: &Schema,
    transaction: &Transaction<'_>,
    role: &roles::Role,
    target: Option<i64>,
) -> schema::Result<()> {
    let Some((type_column, id_column)) = schema
        .entities
        .get(&role.entity_type)
        .and_then(|entity| entity.fields.get("permission_rule_set"))
        .and_then(|field| field.storage.entity_columns())
    else {
        return Ok(());
    };
    transaction.execute(
        &format!(
            "UPDATE {table} SET {kind} = ?1, {id} = ?2 WHERE {kind} = 'PermissionRuleSet' AND {id} = ?3",
            table = schema::quote(&role.entity_type),
            kind = schema::quote(type_column),
            id = schema::quote(id_column),
        ),
        rusqlite::params![
            target.map(|_| "PermissionRuleSet"),
            target,
            role.set_id
        ],
    )?;
    Ok(())
}
