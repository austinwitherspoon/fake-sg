//! Apply Shotgun mutations atomically to the cloned SQLite database.

use std::{path::Path, time::Duration};

use rusqlite::{Connection, OpenFlags, OptionalExtension, Transaction, TransactionBehavior};
use serde_json::{Value, json};

use super::read::ReadError;
use crate::schema::{self, Schema};

/// Return a client-facing fault rather than an internal SQLite failure.
fn fault(message: impl Into<String>) -> ReadError {
    ReadError::Fault(message.into())
}

/// Execute a mutation in an immediate transaction so concurrent writes serialize.
pub(super) fn write(
    schema: &Schema,
    path: &Path,
    method: &str,
    params: Option<&Value>,
) -> Result<Value, ReadError> {
    let mut database = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    database.busy_timeout(Duration::from_secs(5))?;
    let transaction = database.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let params = params.ok_or_else(|| fault("Missing mutation parameters"))?;
    let result = mutate(schema, &transaction, method, params)?;
    transaction.commit()?;
    Ok(result)
}

/// Apply a single mutation within its caller's transaction.
fn mutate(
    schema: &Schema,
    transaction: &Transaction<'_>,
    method: &str,
    params: &Value,
) -> Result<Value, ReadError> {
    match method {
        "delete" | "revive" => retire(schema, transaction, method, params),
        _ => Err(fault(format!("Mutation {method:?} is not implemented"))),
    }
}

/// Retire or revive an existing record without destroying its stored values.
fn retire(
    schema: &Schema,
    transaction: &Transaction<'_>,
    method: &str,
    params: &Value,
) -> Result<Value, ReadError> {
    let name = params
        .get("type")
        .and_then(Value::as_str)
        .ok_or_else(|| fault("Missing entity type"))?;
    let entity = schema
        .entities
        .get(name)
        .filter(|entity| entity.official_schema.is_some())
        .ok_or_else(|| fault(format!("Unknown entity type {name:?}")))?;
    let id = params
        .get("id")
        .and_then(Value::as_i64)
        .ok_or_else(|| fault("Invalid entity ID"))?;
    let exists: Option<i64> = transaction
        .query_row(
            &format!("SELECT id FROM {} WHERE id = ?1", schema::quote(name)),
            [id],
            |row| row.get(0),
        )
        .optional()?;
    if exists.is_none() {
        return Err(fault(format!(
            "API {method}() CRUD ERROR #3: Entity of type [{name}] with id={id} does not exist."
        )));
    }
    if entity
        .javascript_schema
        .as_ref()
        .and_then(|value| value.get("retireable"))
        .and_then(Value::as_bool)
        == Some(false)
    {
        return Err(fault(format!("Retirement of {name} is not implemented")));
    }
    transaction.execute_batch(
        "CREATE TABLE IF NOT EXISTS _fake_sg_retired_entities (
            entity_type TEXT NOT NULL, entity_id INTEGER NOT NULL,
            PRIMARY KEY (entity_type, entity_id)
        )",
    )?;
    let changed = if method == "delete" {
        transaction.execute(
            "INSERT OR IGNORE INTO _fake_sg_retired_entities (entity_type, entity_id) VALUES (?1, ?2)",
            (name, id),
        )?
    } else {
        transaction.execute(
            "DELETE FROM _fake_sg_retired_entities WHERE entity_type = ?1 AND entity_id = ?2",
            (name, id),
        )?
    };
    Ok(json!(changed != 0))
}
