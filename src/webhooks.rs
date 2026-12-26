//! Webhook storage and delivery.
//!
//! Hosted Shotgun sites post a JSON payload to subscribed URLs as records
//! change. Here every delivery starts from an `EventLogEntry`: each webhook
//! remembers the last event it looked at, and [`Dispatcher::notify`], called
//! after every request that may write, sends the newer events it subscribes
//! to. Deliveries of one webhook go out one at a time, in event order, and
//! webhooks don't wait for each other.
//!
//! The payloads, headers, limits, and health rules follow Autodesk's webhook
//! documentation; the reference site has webhooks turned off, so none of it
//! was compared with a real delivery. Two differences are intentional: any
//! HTTP or HTTPS URL is accepted, because test consumers run on local
//! addresses, and every event counts as its own event batch.
//!
//! `rest_api::webhooks` serves the REST endpoints on top of this module.

use std::{
    collections::HashSet,
    error::Error,
    sync::{Arc, Mutex, PoisonError},
    time::{Duration, Instant},
};

use axum::{
    extract::{Request, State},
    http::Method,
    middleware::Next,
    response::Response,
};
use chrono::{DateTime, SecondsFormat, Utc};
use hmac::{Hmac, Mac};
use rusqlite::{Connection, OptionalExtension, Row, TransactionBehavior, params};
use serde_json::{Map, Value, json};
use sha1::Sha1;

use crate::{credentials, database::Database, file_storage::table_exists};

/// The error type of storage and delivery work, which callers only report.
pub(crate) type WebhookResult<T> = Result<T, Box<dyn Error + Send + Sync>>;

/// How long deliveries are kept, and how far back failures count, in seconds.
const HISTORY: i64 = 7 * DAY;
const DAY: i64 = 24 * 60 * 60;
/// Failures within a day that stop a webhook.
const FAILURE_LIMIT: i64 = 100;
/// The most events one batched delivery holds, and how long it gathers them.
const BATCH_LIMIT: usize = 50;
const BATCH_WINDOW: Duration = Duration::from_secs(2);
/// How many events one pass reads before moving a webhook's position.
const SCAN_LIMIT: i64 = 500;
/// The longest wait for a consumer's answer, which large batches extend.
const TIMEOUT: Duration = Duration::from_secs(6);
/// The largest payload that still carries old and new values.
const PAYLOAD_LIMIT: usize = 1024 * 1024;
/// How much of a consumer's answer is kept.
const KEPT_BODY: usize = 100;

/// The settings a client chooses for a webhook.
#[derive(Clone, Debug)]
pub(crate) struct Settings {
    pub(crate) url: String,
    /// Subscribed actions by entity type: `{"Shot": {"update": ["code"]}}`.
    pub(crate) entity_types: Value,
    /// A single event type to subscribe to, instead of entity types.
    pub(crate) event_type: Option<String>,
    /// The secret that signs payloads.
    pub(crate) token: Option<String>,
    /// Project IDs to limit deliveries to; empty for all.
    pub(crate) projects: Vec<i64>,
    pub(crate) name: Option<String>,
    pub(crate) description: Option<String>,
    pub(crate) validate_ssl_cert: bool,
    pub(crate) batch_deliveries: bool,
    pub(crate) disabled: bool,
}

/// A stored webhook.
#[derive(Clone, Debug)]
pub(crate) struct Webhook {
    pub(crate) id: String,
    pub(crate) settings: Settings,
    /// The site address clients used when they created the webhook.
    site_url: String,
    /// The newest event the webhook has looked at.
    last_event: i64,
    /// Failures before this time no longer count against the webhook.
    healthy_since: i64,
}

/// One payload to send, with the ID its result is stored under.
struct Pending {
    delivery_id: String,
    request_body: Value,
    headers: Vec<(&'static str, String)>,
    /// Whether the delivery already has a stored result to replace.
    resent: bool,
    timeout: Duration,
}

/// A consumer's answer, or why there was none.
struct Outcome {
    delivered: bool,
    response_code: Option<u16>,
    body: String,
    headers: Map<String, Value>,
    process_time: i64,
}

/// Create the webhook tables on first use.
fn ensure_tables(connection: &Connection) -> rusqlite::Result<()> {
    connection.execute_batch(
        "CREATE TABLE IF NOT EXISTS _fake_sg_webhooks (
            position INTEGER PRIMARY KEY, id TEXT NOT NULL UNIQUE, url TEXT NOT NULL,
            entity_types TEXT NOT NULL, event_type TEXT, token TEXT, projects TEXT NOT NULL,
            name TEXT, description TEXT, validate_ssl_cert INTEGER NOT NULL,
            batch_deliveries INTEGER NOT NULL, disabled INTEGER NOT NULL,
            site_url TEXT NOT NULL, last_event INTEGER NOT NULL, healthy_since INTEGER NOT NULL
        );
        CREATE TABLE IF NOT EXISTS _fake_sg_webhook_deliveries (
            position INTEGER PRIMARY KEY, id TEXT NOT NULL UNIQUE, webhook_id TEXT NOT NULL,
            event_time INTEGER NOT NULL, status TEXT NOT NULL, process_time INTEGER NOT NULL,
            body TEXT NOT NULL, response_code INTEGER, request_body TEXT NOT NULL,
            acknowledgement TEXT NOT NULL DEFAULT '', request_headers TEXT NOT NULL,
            response_headers TEXT NOT NULL
        );
        CREATE INDEX IF NOT EXISTS _fake_sg_webhook_deliveries_by_webhook
            ON _fake_sg_webhook_deliveries (webhook_id, event_time);",
    )
}

/// Return whether any webhook was ever stored in this database.
fn has_tables(connection: &Connection) -> rusqlite::Result<bool> {
    table_exists(connection, "_fake_sg_webhooks")
}

/// Open the database to change webhooks, creating their tables if needed.
fn open(database: &Database) -> rusqlite::Result<Connection> {
    let connection = database.open_read_write()?;
    connection.busy_timeout(Duration::from_secs(5))?;
    ensure_tables(&connection)?;
    Ok(connection)
}

/// Return the newest event's ID, so a webhook only sends what happens after it.
fn newest_event(connection: &Connection) -> rusqlite::Result<i64> {
    if !table_exists(connection, "EventLogEntry")? {
        return Ok(0);
    }
    connection.query_row(
        "SELECT COALESCE(MAX(id), 0) FROM \"EventLogEntry\"",
        [],
        |row| row.get(0),
    )
}

/// Columns of `_fake_sg_webhooks` in the order [`read_webhook`] expects.
const WEBHOOK_COLUMNS: &str = "id, url, entity_types, event_type, token, projects, name, description, \
     validate_ssl_cert, batch_deliveries, disabled, site_url, last_event, healthy_since";

/// Decode JSON text stored by this module.
fn json_column(row: &Row<'_>, index: usize) -> rusqlite::Result<Value> {
    let text: String = row.get(index)?;
    serde_json::from_str(&text).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(
            index,
            rusqlite::types::Type::Text,
            Box::new(error),
        )
    })
}

/// Build a webhook from a row of [`WEBHOOK_COLUMNS`].
fn read_webhook(row: &Row<'_>) -> rusqlite::Result<Webhook> {
    Ok(Webhook {
        id: row.get(0)?,
        settings: Settings {
            url: row.get(1)?,
            entity_types: json_column(row, 2)?,
            event_type: row.get(3)?,
            token: row.get(4)?,
            projects: json_column(row, 5)?
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_i64)
                .collect(),
            name: row.get(6)?,
            description: row.get(7)?,
            validate_ssl_cert: row.get(8)?,
            batch_deliveries: row.get(9)?,
            disabled: row.get(10)?,
        },
        site_url: row.get(11)?,
        last_event: row.get(12)?,
        healthy_since: row.get(13)?,
    })
}

/// Return every webhook, oldest first.
pub(crate) fn list(database: &Database) -> WebhookResult<Vec<Webhook>> {
    let connection = database.open_read_only()?;
    connection.busy_timeout(Duration::from_secs(5))?;
    read_all(&connection)
}

/// Read every webhook through an open connection, oldest first.
fn read_all(connection: &Connection) -> WebhookResult<Vec<Webhook>> {
    if !has_tables(connection)? {
        return Ok(Vec::new());
    }
    Ok(connection
        .prepare(&format!(
            "SELECT {WEBHOOK_COLUMNS} FROM _fake_sg_webhooks ORDER BY position"
        ))?
        .query_map([], read_webhook)?
        .collect::<Result<_, _>>()?)
}

/// Find one webhook by ID.
pub(crate) fn find(database: &Database, id: &str) -> WebhookResult<Option<Webhook>> {
    Ok(list(database)?.into_iter().find(|webhook| webhook.id == id))
}

/// Store a new webhook that sends events logged from now on.
pub(crate) fn create(
    database: &Database,
    id: String,
    settings: Settings,
    site_url: &str,
) -> WebhookResult<Webhook> {
    let connection = open(database)?;
    let webhook = Webhook {
        id,
        settings,
        site_url: site_url.to_owned(),
        last_event: newest_event(&connection)?,
        healthy_since: Utc::now().timestamp(),
    };
    connection.execute(
        "INSERT INTO _fake_sg_webhooks (id, site_url, last_event, healthy_since, url, entity_types, \
         projects, validate_ssl_cert, batch_deliveries, disabled) \
         VALUES (?1, ?2, ?3, ?4, '', '{}', '[]', 1, 0, 0)",
        params![webhook.id, webhook.site_url, webhook.last_event, webhook.healthy_since],
    )?;
    save(&connection, &webhook)?;
    Ok(webhook)
}

/// Write a webhook's settings over its stored row.
///
/// Its delivery position is left alone, since deliveries move it meanwhile.
fn save(connection: &Connection, webhook: &Webhook) -> rusqlite::Result<()> {
    let settings = &webhook.settings;
    connection.execute(
        "UPDATE _fake_sg_webhooks SET url = ?2, entity_types = ?3, event_type = ?4, token = ?5, \
         projects = ?6, name = ?7, description = ?8, validate_ssl_cert = ?9, \
         batch_deliveries = ?10, disabled = ?11 WHERE id = ?1",
        params![
            webhook.id,
            settings.url,
            settings.entity_types.to_string(),
            settings.event_type,
            settings.token,
            json!(settings.projects).to_string(),
            settings.name,
            settings.description,
            settings.validate_ssl_cert,
            settings.batch_deliveries,
            settings.disabled,
        ],
    )?;
    Ok(())
}

/// Change a webhook's settings.
///
/// With `restart`, as when a client activates it, old failures are forgotten
/// and events logged while it was stopped are skipped.
pub(crate) fn update(
    database: &Database,
    webhook: &mut Webhook,
    settings: Settings,
    restart: bool,
) -> WebhookResult<()> {
    let mut connection = open(database)?;
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    if restart {
        let stopped = health(&transaction, webhook)?;
        webhook.healthy_since = Utc::now().timestamp();
        if matches!(stopped, "disabled" | "failed") {
            webhook.last_event = newest_event(&transaction)?;
            transaction.execute(
                "UPDATE _fake_sg_webhooks SET last_event = MAX(last_event, ?2) WHERE id = ?1",
                params![webhook.id, webhook.last_event],
            )?;
        }
        transaction.execute(
            "UPDATE _fake_sg_webhooks SET healthy_since = ?2 WHERE id = ?1",
            params![webhook.id, webhook.healthy_since],
        )?;
    }
    webhook.settings = settings;
    save(&transaction, webhook)?;
    transaction.commit()?;
    Ok(())
}

/// Delete a webhook with its deliveries, returning whether it existed.
pub(crate) fn delete(database: &Database, id: &str) -> WebhookResult<bool> {
    let connection = open(database)?;
    connection.execute(
        "DELETE FROM _fake_sg_webhook_deliveries WHERE webhook_id = ?1",
        [id],
    )?;
    Ok(connection.execute("DELETE FROM _fake_sg_webhooks WHERE id = ?1", [id])? > 0)
}

/// Count a webhook's kept deliveries.
pub(crate) fn delivery_count(database: &Database, id: &str) -> WebhookResult<i64> {
    Ok(database.open_read_only()?.query_row(
        "SELECT COUNT(*) FROM _fake_sg_webhook_deliveries WHERE webhook_id = ?1",
        [id],
        |row| row.get(0),
    )?)
}

/// Name a webhook's health: `stable`, `unstable`, `failed`, or `disabled`.
///
/// One failure in the last day makes it unstable, and 100 stop it.
pub(crate) fn status(database: &Database, webhook: &Webhook) -> WebhookResult<&'static str> {
    health(&database.open_read_only()?, webhook)
}

/// Work out [`status`] through an open connection, as part of its transaction.
fn health(connection: &Connection, webhook: &Webhook) -> WebhookResult<&'static str> {
    if webhook.settings.disabled {
        return Ok("disabled");
    }
    let since = webhook.healthy_since.max(Utc::now().timestamp() - DAY);
    let failures: i64 = connection.query_row(
        "SELECT COUNT(*) FROM _fake_sg_webhook_deliveries \
         WHERE webhook_id = ?1 AND status = 'failed' AND event_time >= ?2",
        params![webhook.id, since],
        |row| row.get(0),
    )?;
    Ok(match failures {
        0 => "stable",
        count if count < FAILURE_LIMIT => "unstable",
        _ => "failed",
    })
}

/// Read stored deliveries as the REST API shows them, newest first.
///
/// `condition` is a fixed SQL expression over the table with one `?1`.
fn deliveries_where(
    database: &Database,
    condition: &str,
    value: &str,
) -> WebhookResult<Vec<Value>> {
    let connection = database.open_read_only()?;
    if !table_exists(&connection, "_fake_sg_webhook_deliveries")? {
        return Ok(Vec::new());
    }
    Ok(connection
        .prepare(&format!(
            "SELECT id, event_time, status, process_time, body, response_code, request_body, \
             acknowledgement, request_headers, response_headers \
             FROM _fake_sg_webhook_deliveries WHERE {condition} ORDER BY position DESC"
        ))?
        .query_map([value], |row| {
            Ok(json!({
                "id": row.get::<_, String>(0)?,
                "event_time": row.get::<_, i64>(1)?,
                "status": row.get::<_, String>(2)?,
                "process_time": row.get::<_, i64>(3)?,
                "body": row.get::<_, String>(4)?,
                "response_code": row.get::<_, Option<i64>>(5)?,
                "request_body": json_column(row, 6)?,
                "acknowledgement": row.get::<_, String>(7)?,
                "request_headers": json_column(row, 8)?,
                "response_headers": json_column(row, 9)?,
            }))
        })?
        .collect::<Result<_, _>>()?)
}

/// Return a webhook's kept deliveries, newest first.
pub(crate) fn deliveries(database: &Database, webhook_id: &str) -> WebhookResult<Vec<Value>> {
    deliveries_where(database, "webhook_id = ?1", webhook_id)
}

/// Find one delivery by ID.
pub(crate) fn delivery(database: &Database, id: &str) -> WebhookResult<Option<Value>> {
    Ok(deliveries_where(database, "id = ?1", id)?.pop())
}

/// Store a consumer's note on a delivery.
pub(crate) fn acknowledge(database: &Database, id: &str, text: &str) -> WebhookResult<()> {
    open(database)?.execute(
        "UPDATE _fake_sg_webhook_deliveries SET acknowledgement = ?2 WHERE id = ?1",
        [id, text],
    )?;
    Ok(())
}

/// Return a random version-four UUID.
pub(crate) fn random_uuid() -> WebhookResult<String> {
    let mut bytes = credentials::random_bytes::<16>()?;
    bytes[6] = bytes[6] & 0x0f | 0x40;
    bytes[8] = bytes[8] & 0x3f | 0x80;
    let hex: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
    Ok(format!(
        "{}-{}-{}-{}-{}",
        &hex[..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..]
    ))
}

/// Return whether a webhook subscribes to an event.
///
/// Values set while a record is created don't count as updates, nor do the
/// retirement dates behind deletes and revivals. Changes to scripts and
/// Connection records are never sent.
fn subscribes(settings: &Settings, event: &Value) -> bool {
    let text = |key: &str| event.get(key).and_then(Value::as_str);
    if !settings.projects.is_empty()
        && !event
            .pointer("/project/id")
            .and_then(Value::as_i64)
            .is_some_and(|project| settings.projects.contains(&project))
    {
        return false;
    }
    if settings.event_type.is_some() && settings.event_type.as_deref() == text("event_type") {
        return true;
    }
    let (Some(kind), Some(operation)) = (
        event.pointer("/entity/type").and_then(Value::as_str),
        text("operation"),
    ) else {
        return false;
    };
    if kind == "ApiUser" || kind == "EventLogEntry" || kind.ends_with("Connection") {
        return false;
    }
    let Some(fields) = settings
        .entity_types
        .pointer(&format!("/{kind}/{operation}"))
        .and_then(Value::as_array)
    else {
        return false;
    };
    if operation != "update" {
        return true;
    }
    let attribute = text("attribute_name").unwrap_or_default();
    attribute != "retirement_date"
        && event.pointer("/meta/in_create") != Some(&json!(true))
        && (fields.is_empty() || fields.iter().any(|field| field == attribute))
}

/// Name what an event did to its record, from the end of its type.
fn operation(event_type: &str) -> Option<&'static str> {
    let action = event_type.strip_prefix("Shotgun_")?.rsplit_once('_')?.1;
    Some(match action {
        "New" => "create",
        "Change" => "update",
        "Retirement" => "delete",
        "Revival" => "revive",
        _ => return None,
    })
}

/// Read events after a webhook's position, as payload `data`, with their IDs.
fn events_after(connection: &Connection, position: i64) -> WebhookResult<Vec<(i64, Value)>> {
    if !table_exists(connection, "EventLogEntry")? {
        return Ok(Vec::new());
    }
    let link = |row: &Row<'_>, index: usize| -> rusqlite::Result<Value> {
        let kind: Option<String> = row.get(index)?;
        let id: Option<i64> = row.get(index + 1)?;
        Ok(match (kind, id) {
            (Some(kind), Some(id)) => json!({"type": kind, "id": id}),
            _ => Value::Null,
        })
    };
    Ok(connection
        .prepare(
            "SELECT id, event_type, attribute_name, created_at, session_uuid, meta, \
             user__type, user__id, entity__type, entity__id, project__type, project__id \
             FROM \"EventLogEntry\" WHERE id > ?1 ORDER BY id LIMIT ?2",
        )?
        .query_map([position, SCAN_LIMIT], |row| {
            let id: i64 = row.get(0)?;
            let event_type: Option<String> = row.get(1)?;
            let created_at: Option<String> = row.get(3)?;
            let meta: Option<String> = row.get(5)?;
            Ok((
                id,
                json!({
                    "id": format!("{id}.{id}.0"),
                    "event_log_entry_id": id,
                    "operation": event_type.as_deref().and_then(operation),
                    "event_type": event_type,
                    "user": link(row, 6)?,
                    "entity": link(row, 8)?,
                    "project": link(row, 10)?,
                    "meta": meta.and_then(|meta| serde_json::from_str::<Value>(&meta).ok()),
                    "created_at": created_at.map(|time| event_time(&time)),
                    "attribute_name": row.get::<_, Option<String>>(2)?,
                    "session_uuid": row.get::<_, Option<String>>(4)?,
                }),
            ))
        })?
        .collect::<Result<_, _>>()?)
}

/// Write an event's stored UTC time the way payloads do: `2026-01-02 03:04:05.000000`.
fn event_time(stored: &str) -> String {
    DateTime::parse_from_rfc3339(stored).map_or_else(
        |_| stored.to_owned(),
        |time| time.naive_utc().format("%Y-%m-%d %H:%M:%S%.6f").to_string(),
    )
}

/// Drop old and new values from an event that is too large to send.
fn shorten(event: &mut Value) {
    if event.to_string().len() <= PAYLOAD_LIMIT {
        return;
    }
    if let Some(meta) = event.get_mut("meta").and_then(Value::as_object_mut) {
        for key in ["old_value", "new_value", "added", "removed"] {
            meta.shift_remove(key);
        }
    }
    event["warning"] = json!("Payload too large: the old and new values were removed.");
}

/// Wrap payload data with the time it is sent.
fn payload(data: Value) -> Value {
    json!({
        "data": data,
        "timestamp": Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true),
    })
}

/// Take the next delivery a webhook owes, moving its position past the events used.
///
/// Returns `None` once it has seen every event. A stopped webhook skips them. Its
/// state is read in the transaction that moves its position, so a client that
/// activates it meanwhile doesn't lose the events that follow.
fn take_next(database: &Database, id: &str) -> WebhookResult<Option<(Webhook, Pending)>> {
    loop {
        let mut connection = open(database)?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let Some(mut webhook) = read_all(&transaction)?
            .into_iter()
            .find(|webhook| webhook.id == id)
        else {
            return Ok(None);
        };
        let stopped = matches!(health(&transaction, &webhook)?, "disabled" | "failed");
        let events = events_after(&transaction, webhook.last_event)?;
        let Some(&(newest, _)) = events.last() else {
            return Ok(None);
        };
        let limit = if webhook.settings.batch_deliveries {
            BATCH_LIMIT
        } else {
            1
        };
        let mut used = newest;
        let mut taken: Vec<Value> = Vec::new();
        for (event_id, event) in events {
            if !stopped && subscribes(&webhook.settings, &event) {
                taken.push(event);
                if taken.len() == limit {
                    used = event_id;
                    break;
                }
            }
        }
        webhook.last_event = used;
        transaction.execute(
            "UPDATE _fake_sg_webhooks SET last_event = ?2 WHERE id = ?1",
            params![webhook.id, used],
        )?;
        transaction.commit()?;
        if taken.is_empty() {
            continue;
        }
        let delivery_id = random_uuid()?;
        let event_batch = taken[0]["event_log_entry_id"].to_string();
        let count = taken.len();
        for event in &mut taken {
            shorten(event);
            event["delivery_id"] = json!(delivery_id);
        }
        let data = if webhook.settings.batch_deliveries {
            json!({"deliveries": taken})
        } else {
            taken.remove(0)
        };
        let pending = Pending {
            headers: vec![
                ("x-sg-event-batch-id", event_batch),
                ("x-sg-event-batch-size", count.to_string()),
                ("x-sg-event-batch-index", "1".to_owned()),
            ],
            request_body: payload(data),
            delivery_id,
            resent: false,
            timeout: TIMEOUT.max(Duration::from_secs(count as u64)),
        };
        return Ok(Some((webhook, pending)));
    }
}

/// Sign a payload like the source: `sha1=` and the hexadecimal HMAC-SHA1 of its bytes.
fn signature(token: &str, body: &[u8]) -> WebhookResult<String> {
    let mut mac = Hmac::<Sha1>::new_from_slice(token.as_bytes())?;
    mac.update(body);
    let digest = mac.finalize().into_bytes();
    let hex: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    Ok(format!("sha1={hex}"))
}

/// Post one payload and describe the answer; any status below 400 is a success.
async fn send(
    webhook: &Webhook,
    pending: &Pending,
) -> WebhookResult<(Outcome, Map<String, Value>)> {
    let body = pending.request_body.to_string();
    let mut headers = vec![
        ("content-type", "application/json".to_owned()),
        ("x-sg-webhook-id", webhook.id.clone()),
        ("x-sg-delivery-id", pending.delivery_id.clone()),
        ("x-sg-webhook-site-url", webhook.site_url.clone()),
    ];
    headers.extend(pending.headers.iter().cloned());
    if let Some(token) = &webhook.settings.token {
        headers.push(("x-sg-signature", signature(token, body.as_bytes())?));
    }
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(pending.timeout)
        .tls_danger_accept_invalid_certs(!webhook.settings.validate_ssl_cert)
        .build()?;
    let mut request = client.post(&webhook.settings.url).body(body);
    for (name, value) in &headers {
        request = request.header(*name, value);
    }
    let started = Instant::now();
    let answer = async {
        let response = request.send().await?;
        let code = response.status().as_u16();
        let headers = response
            .headers()
            .iter()
            .map(|(name, value)| {
                let value = String::from_utf8_lossy(value.as_bytes());
                (name.to_string(), json!(value))
            })
            .collect();
        Ok::<_, reqwest::Error>((code, headers, response.text().await?))
    }
    .await;
    let process_time = i64::try_from(started.elapsed().as_millis())?;
    let sent = headers
        .into_iter()
        .map(|(name, value)| (name.to_owned(), json!(value)))
        .collect();
    let outcome = match answer {
        Ok((code, headers, body)) => Outcome {
            delivered: code < 400,
            response_code: Some(code),
            body: body.chars().take(KEPT_BODY).collect(),
            headers,
            process_time,
        },
        Err(error) => Outcome {
            delivered: false,
            response_code: None,
            body: error
                .without_url()
                .to_string()
                .chars()
                .take(KEPT_BODY)
                .collect(),
            headers: Map::new(),
            process_time,
        },
    };
    Ok((outcome, sent))
}

/// Store a delivery's result and drop deliveries older than the kept history.
fn record(
    database: &Database,
    webhook_id: &str,
    pending: &Pending,
    outcome: &Outcome,
    sent: Map<String, Value>,
) -> WebhookResult<()> {
    let connection = open(database)?;
    let now = Utc::now().timestamp();
    let status = if outcome.delivered {
        "delivered"
    } else {
        "failed"
    };
    if !pending.resent {
        // A webhook deleted while its request was running keeps no history.
        connection.execute(
            "INSERT INTO _fake_sg_webhook_deliveries (id, webhook_id, event_time, status, process_time, \
             body, request_body, request_headers, response_headers) \
             SELECT ?1, id, ?3, '', 0, '', ?4, '{}', '{}' FROM _fake_sg_webhooks WHERE id = ?2",
            params![
                pending.delivery_id,
                webhook_id,
                now,
                pending.request_body.to_string()
            ],
        )?;
    }
    connection.execute(
        "UPDATE _fake_sg_webhook_deliveries SET status = ?2, process_time = ?3, body = ?4, \
         response_code = ?5, request_headers = ?6, response_headers = ?7 WHERE id = ?1",
        params![
            pending.delivery_id,
            status,
            outcome.process_time,
            outcome.body,
            outcome.response_code,
            Value::Object(sent).to_string(),
            Value::Object(outcome.headers.clone()).to_string(),
        ],
    )?;
    connection.execute(
        "DELETE FROM _fake_sg_webhook_deliveries WHERE event_time < ?1",
        [now - HISTORY],
    )?;
    Ok(())
}

/// Find webhooks that haven't looked at the newest event yet.
fn behind(database: &Database) -> WebhookResult<Vec<(String, bool)>> {
    let connection = database.open_read_only()?;
    if !has_tables(&connection)? {
        return Ok(Vec::new());
    }
    let newest = newest_event(&connection)?;
    Ok(connection
        .prepare("SELECT id, batch_deliveries FROM _fake_sg_webhooks WHERE last_event < ?1")?
        .query_map([newest], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<Result<_, _>>()?)
}

/// Return whether one webhook hasn't looked at the newest event yet.
fn is_behind(database: &Database, id: &str) -> WebhookResult<bool> {
    let connection = database.open_read_only()?;
    let position: Option<i64> = connection
        .query_row(
            "SELECT last_event FROM _fake_sg_webhooks WHERE id = ?1",
            [id],
            |row| row.get(0),
        )
        .optional()?;
    Ok(match position {
        Some(position) => position < newest_event(&connection)?,
        None => false,
    })
}

/// Run storage work off the async threads, since SQLite calls block.
async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> WebhookResult<T> + Send + 'static,
) -> WebhookResult<T> {
    tokio::task::spawn_blocking(work).await?
}

/// Sends one server's webhook deliveries in the background.
///
/// Its tasks run on the server's runtime and end with it. Events not sent by
/// then go out after the next write on a server that uses the same database.
#[derive(Clone, Debug)]
pub(crate) struct Dispatcher {
    database: Database,
    /// Webhooks with a running delivery task, which keeps their events in order.
    busy: Arc<Mutex<HashSet<String>>>,
}

impl Dispatcher {
    /// Prepare to deliver events logged in one database.
    pub(crate) fn new(database: Database) -> Self {
        Self {
            database,
            busy: Arc::default(),
        }
    }

    /// Start delivering new events without waiting for them.
    pub(crate) fn notify(&self) {
        let dispatcher = self.clone();
        tokio::spawn(async move {
            let database = dispatcher.database.clone();
            match blocking(move || behind(&database)).await {
                Ok(webhooks) => {
                    for (id, batched) in webhooks {
                        if dispatcher.claim(&id) {
                            let dispatcher = dispatcher.clone();
                            tokio::spawn(async move { dispatcher.run(id, batched).await });
                        }
                    }
                }
                Err(error) => eprintln!("Webhook lookup failed: {error}"),
            }
        });
    }

    /// Reserve a webhook for one task, returning whether it was free.
    fn claim(&self, id: &str) -> bool {
        self.busy
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(id.to_owned())
    }

    /// Let another task deliver a webhook's events.
    fn release(&self, id: &str) {
        self.busy
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(id);
    }

    /// Deliver a claimed webhook's events until none are left, then release it.
    async fn run(&self, id: String, batched: bool) {
        loop {
            if batched {
                tokio::time::sleep(BATCH_WINDOW).await;
            }
            let result = self.drain(&id).await;
            self.release(&id);
            if let Err(error) = result {
                eprintln!("Webhook {id} delivery failed: {error}");
                return;
            }
            // Events logged between the last look and the release found the webhook busy.
            let (database, webhook_id) = (self.database.clone(), id.clone());
            match blocking(move || is_behind(&database, &webhook_id)).await {
                Ok(true) if self.claim(&id) => {}
                Ok(_) => return,
                Err(error) => {
                    eprintln!("Webhook {id} lookup failed: {error}");
                    return;
                }
            }
        }
    }

    /// Send every delivery a webhook owes, one after another.
    async fn drain(&self, id: &str) -> WebhookResult<()> {
        loop {
            let (database, webhook_id) = (self.database.clone(), id.to_owned());
            let Some((webhook, pending)) =
                blocking(move || take_next(&database, &webhook_id)).await?
            else {
                return Ok(());
            };
            self.deliver(webhook, pending).await?;
        }
    }

    /// Send one payload and store its result.
    async fn deliver(&self, webhook: Webhook, pending: Pending) -> WebhookResult<()> {
        let (outcome, sent) = send(&webhook, &pending).await?;
        let database = self.database.clone();
        blocking(move || record(&database, &webhook.id, &pending, &outcome, sent)).await
    }

    /// Send a payload in the background, outside the webhook's event order.
    fn deliver_later(&self, webhook: Webhook, pending: Pending) {
        let dispatcher = self.clone();
        tokio::spawn(async move {
            let id = webhook.id.clone();
            if let Err(error) = dispatcher.deliver(webhook, pending).await {
                eprintln!("Webhook {id} delivery failed: {error}");
            }
        });
    }

    /// Queue an empty payload that shows whether the consumer answers.
    pub(crate) fn test(&self, webhook: Webhook) -> WebhookResult<()> {
        let pending = Pending {
            delivery_id: random_uuid()?,
            request_body: payload(json!({})),
            headers: Vec::new(),
            resent: false,
            timeout: TIMEOUT,
        };
        self.deliver_later(webhook, pending);
        Ok(())
    }

    /// Queue a stored delivery again, returning whether it and its webhook exist.
    pub(crate) async fn redeliver(&self, id: String) -> WebhookResult<bool> {
        let database = self.database.clone();
        let found = blocking(move || {
            let Some(stored) = delivery(&database, &id)? else {
                return Ok(None);
            };
            let webhook_id: String = database.open_read_only()?.query_row(
                "SELECT webhook_id FROM _fake_sg_webhook_deliveries WHERE id = ?1",
                [&id],
                |row| row.get(0),
            )?;
            Ok(find(&database, &webhook_id)?.map(|webhook| {
                let pending = Pending {
                    delivery_id: id,
                    request_body: stored["request_body"].clone(),
                    headers: Vec::new(),
                    resent: true,
                    timeout: TIMEOUT,
                };
                (webhook, pending)
            }))
        })
        .await?;
        Ok(match found {
            Some((webhook, pending)) => {
                self.deliver_later(webhook, pending);
                true
            }
            None => false,
        })
    }
}

/// Look for new events after every request that may have written some.
pub(crate) async fn watch(
    State(dispatcher): State<Dispatcher>,
    request: Request,
    next: Next,
) -> Response {
    let writes = !matches!(*request.method(), Method::GET | Method::HEAD);
    let response = next.run(request).await;
    if writes {
        dispatcher.notify();
    }
    response
}

#[cfg(test)]
mod tests {
    //! Check subscriptions, signatures, and payload details without a network.

    use super::*;

    /// Build settings that subscribe to some entity actions.
    fn settings(entity_types: Value) -> Settings {
        Settings {
            url: "http://consumer.invalid".into(),
            entity_types,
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

    /// Build an event as payloads describe it.
    fn event(kind: &str, action: &str, attribute: Option<&str>) -> Value {
        let event_type = format!("Shotgun_{kind}_{action}");
        json!({
            "operation": operation(&event_type), "event_type": event_type,
            "entity": {"type": kind, "id": 1}, "project": {"type": "Project", "id": 7},
            "attribute_name": attribute, "meta": {},
        })
    }

    /// Match actions, fields, and projects, and leave out creation details.
    #[test]
    fn subscriptions_filter_events() {
        let mut hook = settings(json!({"Shot": {"create": [], "update": ["code"]}}));
        assert!(subscribes(&hook, &event("Shot", "New", None)));
        assert!(subscribes(&hook, &event("Shot", "Change", Some("code"))));
        assert!(!subscribes(
            &hook,
            &event("Shot", "Change", Some("description"))
        ));
        assert!(!subscribes(&hook, &event("Shot", "Retirement", None)));
        assert!(!subscribes(&hook, &event("Asset", "New", None)));
        let mut creating = event("Shot", "Change", Some("code"));
        creating["meta"] = json!({"in_create": true});
        assert!(!subscribes(&hook, &creating));
        hook.projects = vec![8];
        assert!(!subscribes(&hook, &event("Shot", "New", None)));
        hook.projects.push(7);
        assert!(subscribes(&hook, &event("Shot", "New", None)));
        let every = settings(json!({"Shot": {"update": []}, "ApiUser": {"create": []}}));
        assert!(subscribes(&every, &event("Shot", "Change", Some("tags"))));
        assert!(!subscribes(
            &every,
            &event("Shot", "Change", Some("retirement_date"))
        ));
        assert!(!subscribes(&every, &event("ApiUser", "New", None)));
    }

    /// Match a single event type whatever its entity.
    #[test]
    fn event_types_match_exactly() {
        let mut hook = settings(json!({}));
        hook.event_type = Some("Custom_Event".into());
        assert!(subscribes(&hook, &json!({"event_type": "Custom_Event"})));
        assert!(!subscribes(&hook, &json!({"event_type": "Custom_Other"})));
    }

    /// Match a known HMAC-SHA1 value.
    #[test]
    fn signatures_use_hmac_sha1() {
        assert_eq!(
            signature("key", b"The quick brown fox jumps over the lazy dog").unwrap(),
            "sha1=de7c9b85b8b78aa6bc8a7a36f70a90701c9db4d9"
        );
    }

    /// Keep small events whole and take the values out of large ones.
    #[test]
    fn large_events_lose_their_values() {
        let mut small = json!({"meta": {"new_value": "x"}});
        shorten(&mut small);
        assert_eq!(small, json!({"meta": {"new_value": "x"}}));
        let mut large =
            json!({"meta": {"type": "attribute_change", "new_value": "x".repeat(PAYLOAD_LIMIT)}});
        shorten(&mut large);
        assert_eq!(large["meta"], json!({"type": "attribute_change"}));
        assert!(large["warning"].is_string());
    }

    /// Deliver an event logged just after a webhook is active again.
    ///
    /// Another connection activates it while a delivery task waits to write, so
    /// the task must not act on having seen it disabled. The database is a file,
    /// because in-memory ones don't let the task read while another writes.
    #[test]
    fn activating_a_webhook_beats_a_waiting_task() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("site.sqlite");
        let source = Connection::open(&path).unwrap();
        source
            .execute_batch(
                "CREATE TABLE EventLogEntry (id INTEGER PRIMARY KEY, event_type TEXT, \
                 attribute_name TEXT, created_at TEXT, session_uuid TEXT, meta TEXT, \
                 user__type TEXT, user__id INTEGER, entity__type TEXT, entity__id INTEGER, \
                 project__type TEXT, project__id INTEGER);",
            )
            .unwrap();
        drop(source);
        let database = Database::file(path);
        let mut disabled = settings(json!({"Shot": {"create": []}}));
        disabled.disabled = true;
        create(&database, "hook".into(), disabled, "http://site.invalid").unwrap();
        let log = |connection: &Connection, id: i64| {
            connection
                .execute(
                    "INSERT INTO EventLogEntry (id, event_type, entity__type, entity__id) \
                     VALUES (?1, 'Shotgun_Shot_New', 'Shot', ?1)",
                    [id],
                )
                .unwrap();
        };
        let mut writer = open(&database).unwrap();
        log(&writer, 1);
        let transaction = writer
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .unwrap();
        let task = {
            let database = database.clone();
            std::thread::spawn(move || {
                take_next(&database, "hook")
                    .unwrap()
                    .map(|(_, pending)| pending.request_body)
            })
        };
        // Give the task time to reach the lock this transaction holds.
        std::thread::sleep(Duration::from_millis(300));
        transaction
            .execute(
                "UPDATE _fake_sg_webhooks SET disabled = 0, last_event = 1",
                [],
            )
            .unwrap();
        log(&transaction, 2);
        transaction.commit().unwrap();
        let sent = task.join().unwrap().expect("the new event is delivered");
        assert_eq!(sent["data"]["event_log_entry_id"], 2);
    }

    /// Write event times with microseconds and a space.
    #[test]
    fn event_times_have_microseconds() {
        assert_eq!(
            event_time("2026-01-02T03:04:05Z"),
            "2026-01-02 03:04:05.000000"
        );
    }
}
