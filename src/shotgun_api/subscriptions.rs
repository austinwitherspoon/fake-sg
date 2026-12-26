//! Implement Shotgun's `user_subscriptions_read` and `user_subscriptions_create` RPCs.
//!
//! The reference server (a self-hosted site without subscription management)
//! answers both methods with `API <method>(): Not Found` and error code 100
//! for every valid credential, whatever the parameters; a rejected credential
//! gets its authentication fault first. That is the default here (see
//! [`not_found`]). The `user_subscriptions` server option instead keeps
//! subscriptions in SQLite and answers like a hosted 8.91 site, whose request
//! and result shapes and faults were reported in python-api issue 463. The
//! per-user error text is fake-sg's own.

use rusqlite::{Connection, params};
use serde_json::{Map, Value, json};

use crate::database::Database;

use super::read::ReadError;

/// Build the reference server's response to a subscription method it does not serve.
///
/// `method` is the JSON-RPC method name, which the fault message repeats.
pub(super) fn not_found(method: &str) -> Value {
    json!({
        "exception": true,
        "message": format!("API {method}(): Not Found"),
        "error_code": 100,
    })
}

/// Build a Shotgun API fault message.
fn fault(message: impl Into<String>) -> ReadError {
    ReadError::Fault(message.into())
}

/// Create the user subscriptions storage table if it does not already exist.
fn ensure_table(connection: &Connection) -> Result<(), ReadError> {
    connection.execute_batch(
        "CREATE TABLE IF NOT EXISTS _fake_sg_user_subscriptions (
            user_id INTEGER PRIMARY KEY,
            subscription_json TEXT NOT NULL
        )",
    )?;
    Ok(())
}

/// Check whether `_fake_sg_user_subscriptions` has been created in this database.
fn has_subscriptions_table(connection: &Connection) -> Result<bool, ReadError> {
    Ok(connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='_fake_sg_user_subscriptions')",
        [],
        |row| row.get(0),
    )?)
}

/// Check whether `_fake_sg_retired_entities` has been created in this database.
fn has_retired_table(connection: &Connection) -> Result<bool, ReadError> {
    Ok(connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='_fake_sg_retired_entities')",
        [],
        |row| row.get(0),
    )?)
}

/// Validate a subscription payload value (`None`, a single string, or an array of strings).
fn is_valid_subscription(value: &Value) -> bool {
    match value {
        Value::Null | Value::String(_) => true,
        Value::Array(items) => items.iter().all(Value::is_string),
        _ => false,
    }
}

/// Handle Shotgun's `user_subscriptions_read` JSON-RPC method.
///
/// Returns the subscriptions of active `HumanUser` records keyed by user ID,
/// in ID order. `shotgun_api3` documents a list, but servers send this hash.
pub(super) fn user_subscriptions_read(database: &Database) -> Result<Value, ReadError> {
    let conn = database.open_read_only()?;
    if !has_subscriptions_table(&conn)? {
        return Ok(json!({}));
    }
    let has_retired = has_retired_table(&conn)?;
    let query = if has_retired {
        "SELECT s.user_id, s.subscription_json \
         FROM _fake_sg_user_subscriptions s \
         JOIN \"HumanUser\" u ON u.id = s.user_id \
         WHERE NOT EXISTS ( \
             SELECT 1 FROM _fake_sg_retired_entities r \
             WHERE r.entity_type = 'HumanUser' AND r.entity_id = s.user_id \
         ) \
         ORDER BY s.user_id ASC"
    } else {
        "SELECT s.user_id, s.subscription_json \
         FROM _fake_sg_user_subscriptions s \
         JOIN \"HumanUser\" u ON u.id = s.user_id \
         ORDER BY s.user_id ASC"
    };
    let mut stmt = conn.prepare(query)?;
    let rows: Vec<(i64, String)> = stmt
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<Result<_, _>>()?;
    let mut results = Map::new();
    for (user_id, raw_json) in rows {
        let subscription: Value = serde_json::from_str(&raw_json).unwrap_or(Value::Null);
        results.insert(user_id.to_string(), subscription);
    }
    Ok(Value::Object(results))
}

/// Handle Shotgun's `user_subscriptions_create` JSON-RPC method.
///
/// Takes a hash of user IDs to subscriptions and returns a hash of the same
/// IDs to an error message, or null for users whose subscription was stored.
/// As observed on an 8.91 site, `shotgun_api3`'s own `{"users": [...]}`
/// request faults because `users` is not a user ID (python-api issue 463).
pub(super) fn user_subscriptions_create(
    database: &Database,
    params: Option<&Value>,
) -> Result<Value, ReadError> {
    let assignments = match params {
        Some(Value::Object(assignments)) => assignments,
        value => {
            let class = super::write::ruby_class(value.unwrap_or(&Value::Null));
            return Err(fault(format!(
                "Uncaught exception! no implicit conversion of {class} into Hash"
            )));
        }
    };
    let mut parsed = Vec::with_capacity(assignments.len());
    for (key, subscription) in assignments {
        let user_id = key.parse::<i64>().ok().filter(|id| *id > 0);
        let Some(user_id) = user_id else {
            return Err(fault(format!(
                "Uncaught exception! Invalid humanUserId {key}"
            )));
        };
        parsed.push((key, user_id, subscription));
    }
    let mut conn = database.open_read_write()?;
    let transaction = conn.transaction()?;
    ensure_table(&transaction)?;
    let mut results = Map::new();
    for (key, user_id, subscription) in parsed {
        let exists: bool = transaction.query_row(
            "SELECT EXISTS(SELECT 1 FROM \"HumanUser\" WHERE id = ?1)",
            [user_id],
            |row| row.get(0),
        )?;
        let error = if !exists {
            json!(format!("HumanUser {user_id} not found"))
        } else if !is_valid_subscription(subscription) {
            json!(format!(
                "Invalid subscription: {}",
                super::read::ruby_value(subscription)
            ))
        } else {
            transaction.execute(
                "INSERT INTO _fake_sg_user_subscriptions (user_id, subscription_json) \
                 VALUES (?1, ?2) \
                 ON CONFLICT(user_id) DO UPDATE SET subscription_json = excluded.subscription_json",
                params![user_id, subscription.to_string()],
            )?;
            Value::Null
        };
        results.insert(key.clone(), error);
    }
    transaction.commit()?;
    Ok(Value::Object(results))
}

#[cfg(test)]
mod tests {
    //! Verify user subscription storage, updates, and input validation.

    use super::*;

    /// Match the reference server's fault body, including its key order.
    #[test]
    fn not_found_matches_reference_body() {
        assert_eq!(
            serde_json::to_string(&not_found("user_subscriptions_read")).unwrap(),
            r#"{"exception":true,"message":"API user_subscriptions_read(): Not Found","error_code":100}"#
        );
    }

    /// Round-trip single, list, and null user subscriptions through SQLite.
    #[test]
    fn subscriptions_round_trip_and_validate() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("subs.sqlite");
        let conn = Connection::open(&db).unwrap();
        conn.execute_batch(
            "CREATE TABLE \"HumanUser\" (id INTEGER PRIMARY KEY);
             INSERT INTO \"HumanUser\" VALUES (1), (2);",
        )
        .unwrap();
        drop(conn);
        let db = Database::file(db);

        assert_eq!(user_subscriptions_read(&db).unwrap(), json!({}));
        let created =
            user_subscriptions_create(&db, Some(&json!({"2": ["a", "b"], "1": "pro", "9": "pro"})))
                .unwrap();
        assert_eq!(
            created,
            json!({"2": null, "1": null, "9": "HumanUser 9 not found"})
        );
        assert_eq!(
            user_subscriptions_read(&db).unwrap(),
            json!({"1": "pro", "2": ["a", "b"]})
        );
        for (request, expected) in [
            (
                json!({"users": [{"humanUserId": 1, "subscription": "pro"}]}),
                "Uncaught exception! Invalid humanUserId users",
            ),
            (
                json!([{"humanUserId": 1, "subscription": "pro"}]),
                "Uncaught exception! no implicit conversion of Array into Hash",
            ),
        ] {
            let error = user_subscriptions_create(&db, Some(&request)).unwrap_err();
            assert_eq!(error.to_string(), expected);
        }
    }
}
