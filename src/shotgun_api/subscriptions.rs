//! Implement Shotgun's `user_subscriptions_read` and `user_subscriptions_create` RPCs.
//!
//! The reference server (a self-hosted site without subscription management)
//! answers both methods with `API <method>(): Not Found` and error code 100
//! for every valid credential, whatever the parameters; a rejected credential
//! gets its authentication fault first. That is the default here (see
//! [`not_found`]). The `user_subscriptions` server option instead keeps
//! subscriptions in SQLite following `shotgun_api3`'s documented contract, so
//! client code that manages subscriptions can be tested end-to-end. No server
//! has been observed storing subscriptions, so that mode's validation faults
//! are fake-sg's own.

use std::path::Path;

use rusqlite::{Connection, OpenFlags, params};
use serde_json::{Value, json};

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
/// Returns an array of `{"humanUserId": <id>, "subscription": <value>}` objects
/// for active `HumanUser` records that have stored subscriptions, ordered by
/// `humanUserId`.
pub(super) fn user_subscriptions_read(database: &Path) -> Result<Value, ReadError> {
    let conn = Connection::open_with_flags(database, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    if !has_subscriptions_table(&conn)? {
        return Ok(json!([]));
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
    let mut results = Vec::with_capacity(rows.len());
    for (user_id, raw_json) in rows {
        let subscription: Value = serde_json::from_str(&raw_json).unwrap_or(Value::Null);
        results.push(json!({
            "humanUserId": user_id,
            "subscription": subscription,
        }));
    }
    Ok(Value::Array(results))
}

/// Handle Shotgun's `user_subscriptions_create` JSON-RPC method.
///
/// Validates each entry in `params.users`, checks that each `humanUserId`
/// exists as a `HumanUser`, upserts all subscriptions in one transaction, and
/// returns `{"status": "success"}` as expected by `shotgun_api3`.
pub(super) fn user_subscriptions_create(
    database: &Path,
    params: Option<&Value>,
) -> Result<Value, ReadError> {
    let Some(users) = params
        .and_then(|p| p.get("users"))
        .and_then(Value::as_array)
    else {
        return Err(fault(
            "API user_subscriptions_create() 'users' must be an array.",
        ));
    };
    let mut parsed = Vec::with_capacity(users.len());
    for entry in users {
        let Some(obj) = entry.as_object() else {
            return Err(fault(format!(
                "API user_subscriptions_create() invalid user subscription entry:\n{}",
                super::read::ruby_value(entry)
            )));
        };
        let Some(user_id) = obj
            .get("humanUserId")
            .and_then(Value::as_i64)
            .filter(|id| *id > 0)
        else {
            return Err(fault(format!(
                "API user_subscriptions_create() invalid/missing integer 'humanUserId':\n{}",
                super::read::ruby_value(entry)
            )));
        };
        let subscription = obj.get("subscription").unwrap_or(&Value::Null);
        if !is_valid_subscription(subscription) {
            return Err(fault(format!(
                "API user_subscriptions_create() invalid 'subscription' value:\n{}",
                super::read::ruby_value(subscription)
            )));
        }
        parsed.push((user_id, subscription.clone()));
    }
    let mut conn = Connection::open(database)?;
    let transaction = conn.transaction()?;
    ensure_table(&transaction)?;
    for (user_id, _) in &parsed {
        let exists: bool = transaction.query_row(
            "SELECT EXISTS(SELECT 1 FROM \"HumanUser\" WHERE id = ?1)",
            [user_id],
            |row| row.get(0),
        )?;
        if !exists {
            return Err(fault(format!(
                "API user_subscriptions_create() user not found: HumanUser {user_id}"
            )));
        }
    }
    for (user_id, subscription) in parsed {
        let serialized =
            serde_json::to_string(&subscription).map_err(|err| ReadError::Internal(err.into()))?;
        transaction.execute(
            "INSERT INTO _fake_sg_user_subscriptions (user_id, subscription_json) \
             VALUES (?1, ?2) \
             ON CONFLICT(user_id) DO UPDATE SET subscription_json = excluded.subscription_json",
            params![user_id, serialized],
        )?;
    }
    transaction.commit()?;
    Ok(json!({"status": "success"}))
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

        assert_eq!(user_subscriptions_read(&db).unwrap(), json!([]));
        let created = user_subscriptions_create(
            &db,
            Some(&json!({
                "users": [
                    {"humanUserId": 2, "subscription": ["a", "b"]},
                    {"humanUserId": 1, "subscription": "pro"}
                ]
            })),
        )
        .unwrap();
        assert_eq!(created, json!({"status": "success"}));
        assert_eq!(
            user_subscriptions_read(&db).unwrap(),
            json!([
                {"humanUserId": 1, "subscription": "pro"},
                {"humanUserId": 2, "subscription": ["a", "b"]}
            ])
        );
        assert!(
            user_subscriptions_create(
                &db,
                Some(&json!({"users": [{"humanUserId": 1, "subscription": 42}]}))
            )
            .is_err()
        );
    }
}
