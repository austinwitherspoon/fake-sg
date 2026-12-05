//! Implement Shotgun's `follow`, `unfollow`, `followers`, and `following` RPCs.
//!
//! Follow relationships are stored in `_fake_sg_follows` so they persist across
//! requests without modifying any Shotgun entity table. Retirement and revival
//! hooks keep follow visibility in sync with retired users and entities, and
//! CRUD hooks in `write.rs` maintain Shotgun's automatic follows for Task
//! assignees, Notes, and Replies.

use std::{collections::BTreeSet, time::Duration};

use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use serde_json::{Map, Value, json};

use crate::{
    database::{Database, DatabaseConnection},
    schema::{self, Schema},
};

use super::read::ReadError;

/// Build a Shotgun API fault message.
fn fault(message: impl Into<String>) -> ReadError {
    ReadError::Fault(message.into())
}

/// Create the follow storage table if it does not already exist.
pub(crate) fn create_table(connection: &Connection) -> rusqlite::Result<()> {
    connection.execute_batch(
        "CREATE TABLE IF NOT EXISTS _fake_sg_follows (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            user_id INTEGER NOT NULL,
            entity_type TEXT NOT NULL,
            entity_id INTEGER NOT NULL,
            retired INTEGER NOT NULL DEFAULT 0,
            order_seq INTEGER NOT NULL DEFAULT 0,
            UNIQUE (user_id, entity_type, entity_id)
        )",
    )
}

/// Create the follow storage table if it does not already exist.
pub(super) fn ensure_table(connection: &Connection) -> Result<(), ReadError> {
    create_table(connection)?;
    Ok(())
}

/// Check whether `_fake_sg_follows` has been created in this database.
fn has_follows_table(connection: &Connection) -> Result<bool, ReadError> {
    Ok(connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='_fake_sg_follows')",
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

/// Return whether a record row exists in its entity table (active or retired).
fn record_exists(
    connection: &Connection,
    entity_type: &str,
    entity_id: i64,
) -> Result<bool, ReadError> {
    Ok(connection.query_row(
        &format!(
            "SELECT EXISTS(SELECT 1 FROM {} WHERE id = ?1)",
            schema::quote(entity_type)
        ),
        [entity_id],
        |row| row.get(0),
    )?)
}

/// Return whether a record is currently marked retired.
fn is_retired(
    connection: &Connection,
    has_retired: bool,
    entity_type: &str,
    entity_id: i64,
) -> Result<bool, ReadError> {
    if !has_retired {
        return Ok(false);
    }
    Ok(connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM _fake_sg_retired_entities WHERE entity_type = ?1 AND entity_id = ?2)",
        params![entity_type, entity_id],
        |row| row.get(0),
    )?)
}

/// Return the next monotonic ordering sequence number for follow rows.
fn next_order_seq(connection: &Connection) -> Result<i64, ReadError> {
    let max_seq: i64 = connection.query_row(
        "SELECT COALESCE(MAX(order_seq), 0) FROM _fake_sg_follows",
        [],
        |row| row.get(0),
    )?;
    Ok(max_seq + 1)
}

/// Record that `user_id` follows `(entity_type, entity_id)`, reactivating any retired row.
pub(super) fn add_follow(
    transaction: &Transaction<'_>,
    user_id: i64,
    entity_type: &str,
    entity_id: i64,
) -> Result<(), ReadError> {
    ensure_table(transaction)?;
    let existing: Option<(i64, i64)> = transaction
        .query_row(
            "SELECT id, retired FROM _fake_sg_follows WHERE user_id = ?1 AND entity_type = ?2 AND entity_id = ?3",
            params![user_id, entity_type, entity_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    match existing {
        Some((_, 0)) => Ok(()),
        Some((row_id, _)) => {
            let seq = next_order_seq(transaction)?;
            transaction.execute(
                "UPDATE _fake_sg_follows SET retired = 0, order_seq = ?1 WHERE id = ?2",
                params![seq, row_id],
            )?;
            Ok(())
        }
        None => {
            let seq = next_order_seq(transaction)?;
            transaction.execute(
                "INSERT INTO _fake_sg_follows (user_id, entity_type, entity_id, retired, order_seq) VALUES (?1, ?2, ?3, 0, ?4)",
                params![user_id, entity_type, entity_id, seq],
            )?;
            Ok(())
        }
    }
}

/// Remove any follow row for `user_id` and `(entity_type, entity_id)`.
pub(super) fn remove_follow(
    transaction: &Transaction<'_>,
    user_id: i64,
    entity_type: &str,
    entity_id: i64,
) -> Result<(), ReadError> {
    if !has_follows_table(transaction)? {
        return Ok(());
    }
    transaction.execute(
        "DELETE FROM _fake_sg_follows WHERE user_id = ?1 AND entity_type = ?2 AND entity_id = ?3",
        params![user_id, entity_type, entity_id],
    )?;
    Ok(())
}

/// Mark or restore follow rows when a user or entity is retired or revived.
pub(super) fn on_retire_or_revive(
    transaction: &Transaction<'_>,
    entity_type: &str,
    entity_id: i64,
    retiring: bool,
) -> Result<(), ReadError> {
    if !has_follows_table(transaction)? {
        return Ok(());
    }
    if retiring {
        if entity_type == "HumanUser" {
            transaction.execute(
                "UPDATE _fake_sg_follows SET retired = 1 WHERE user_id = ?1",
                [entity_id],
            )?;
        }
        transaction.execute(
            "UPDATE _fake_sg_follows SET retired = 1 WHERE entity_type = ?1 AND entity_id = ?2",
            params![entity_type, entity_id],
        )?;
    } else {
        if entity_type == "HumanUser" {
            let mut stmt = transaction.prepare(
                "SELECT id FROM _fake_sg_follows WHERE user_id = ?1 AND retired = 1 ORDER BY order_seq ASC, id ASC",
            )?;
            let ids: Vec<i64> = stmt
                .query_map([entity_id], |row| row.get(0))?
                .collect::<Result<_, _>>()?;
            for row_id in ids {
                let seq = next_order_seq(transaction)?;
                transaction.execute(
                    "UPDATE _fake_sg_follows SET retired = 0, order_seq = ?1 WHERE id = ?2",
                    params![seq, row_id],
                )?;
            }
        }
        let mut stmt = transaction.prepare(
            "SELECT id FROM _fake_sg_follows WHERE entity_type = ?1 AND entity_id = ?2 AND retired = 1 ORDER BY order_seq ASC, id ASC",
        )?;
        let ids: Vec<i64> = stmt
            .query_map(params![entity_type, entity_id], |row| row.get(0))?
            .collect::<Result<_, _>>()?;
        for row_id in ids {
            let seq = next_order_seq(transaction)?;
            transaction.execute(
                "UPDATE _fake_sg_follows SET retired = 0, order_seq = ?1 WHERE id = ?2",
                params![seq, row_id],
            )?;
        }
    }
    Ok(())
}

/// Open a read-write connection for `follow` or `unfollow`.
///
/// Like ordinary mutations, the connection waits up to five seconds for a
/// competing writer instead of failing at once, so callers can then start an
/// immediate transaction that takes the write lock before reading records.
fn open_write_connection(database: &Database) -> Result<DatabaseConnection<'_>, ReadError> {
    let connection = database.open_read_write()?;
    connection.busy_timeout(Duration::from_secs(5))?;
    Ok(connection)
}

/// Validate a `HumanUser` hash parameter for `follow`, `unfollow`, or `following`.
fn parse_user_hash(
    schema: &Schema,
    method: &str,
    params: Option<&Value>,
) -> Result<i64, ReadError> {
    let raw = params.and_then(|p| p.get("user")).unwrap_or(&Value::Null);
    let (kind, id) = super::write::entity_hash(schema, method, raw)?;
    if kind != "HumanUser" {
        return Err(fault(format!(
            "API {method}() invalid user type. Must be HumanUser. Found: {kind}"
        )));
    }
    Ok(id)
}

/// Validate an entity hash parameter for `follow`, `unfollow`, or `followers`.
fn parse_entity_hash<'a>(
    schema: &Schema,
    method: &str,
    params: Option<&'a Value>,
) -> Result<(&'a str, i64), ReadError> {
    let raw = params.and_then(|p| p.get("entity")).unwrap_or(&Value::Null);
    super::write::entity_hash(schema, method, raw)
}

/// Handle Shotgun's `follow` JSON-RPC method.
pub(super) fn follow(
    schema: &Schema,
    database: &Database,
    params: Option<&Value>,
) -> Result<Value, ReadError> {
    let user_id = parse_user_hash(schema, "follow", params)?;
    let (entity_type, entity_id) = parse_entity_hash(schema, "follow", params)?;
    let mut conn = open_write_connection(database)?;
    let transaction = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    if !record_exists(&transaction, "HumanUser", user_id)? {
        return Err(fault(format!(
            "API follow() user not found: HumanUser {user_id}"
        )));
    }
    if !record_exists(&transaction, entity_type, entity_id)? {
        return Err(fault(format!(
            "API follow() entity not found: {entity_type} {user_id}"
        )));
    }
    // The source checks that the follower, not the caller, can see the entity.
    if let Some(permissions) =
        super::permissions::ReadPermissions::for_actor(schema, &transaction, "HumanUser", user_id)?
        && !permissions.can_view(schema, &transaction, entity_type, entity_id)?
    {
        return Err(fault(format!(
            "API follow() HumanUser {user_id} doesn't have permission to see  "
        )));
    }
    add_follow(&transaction, user_id, entity_type, entity_id)?;
    transaction.commit()?;
    Ok(json!({
        "followed": true,
        "user": {"type": "HumanUser", "id": user_id},
        "entity": {"type": entity_type, "id": entity_id},
    }))
}

/// Handle Shotgun's `unfollow` JSON-RPC method.
pub(super) fn unfollow(
    schema: &Schema,
    database: &Database,
    params: Option<&Value>,
) -> Result<Value, ReadError> {
    let user_id = parse_user_hash(schema, "unfollow", params)?;
    let (entity_type, entity_id) = parse_entity_hash(schema, "unfollow", params)?;
    let mut conn = open_write_connection(database)?;
    let transaction = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    if !record_exists(&transaction, "HumanUser", user_id)? {
        return Err(fault(format!(
            "API unfollow() user not found: HumanUser {user_id}"
        )));
    }
    if !record_exists(&transaction, entity_type, entity_id)? {
        return Err(fault(format!(
            "API unfollow() entity not found: {entity_type} {user_id}"
        )));
    }
    remove_follow(&transaction, user_id, entity_type, entity_id)?;
    transaction.commit()?;
    Ok(json!({
        "unfollowed": true,
        "user": {"type": "HumanUser", "id": user_id},
        "entity": {"type": entity_type, "id": entity_id},
    }))
}

/// Handle Shotgun's `followers` JSON-RPC method.
pub(super) fn followers(
    schema: &Schema,
    database: &Database,
    params: Option<&Value>,
) -> Result<Value, ReadError> {
    let (entity_type, entity_id) = parse_entity_hash(schema, "followers", params)?;
    let conn = database.open_read_only()?;
    if !record_exists(&conn, entity_type, entity_id)? {
        return Err(fault(format!(
            "API followers() entity not found: {entity_type}"
        )));
    }
    let has_retired = has_retired_table(&conn)?;
    if is_retired(&conn, has_retired, entity_type, entity_id)? || !has_follows_table(&conn)? {
        return Ok(json!([]));
    }
    let mut stmt = conn.prepare(
        "SELECT user_id FROM _fake_sg_follows \
         WHERE entity_type = ?1 AND entity_id = ?2 AND retired = 0 \
         ORDER BY order_seq ASC, id ASC",
    )?;
    let user_ids: Vec<i64> = stmt
        .query_map(params![entity_type, entity_id], |row| row.get(0))?
        .collect::<Result<_, _>>()?;
    let user_entity = schema.entities.get("HumanUser");
    let name_col = user_entity
        .and_then(|e| e.fields.get("name"))
        .and_then(|f| f.storage.scalar_column());
    let status_col = user_entity
        .and_then(|e| e.fields.get("sg_status_list"))
        .and_then(|f| f.storage.scalar_column());
    let uuid_col = user_entity
        .and_then(|e| e.fields.get("uuid"))
        .and_then(|f| f.storage.scalar_column());
    let mut results = Vec::new();
    for user_id in user_ids {
        if is_retired(&conn, has_retired, "HumanUser", user_id)? {
            continue;
        }
        let select_name = name_col
            .map(schema::quote)
            .unwrap_or_else(|| "NULL".to_owned());
        let select_status = status_col
            .map(schema::quote)
            .unwrap_or_else(|| "NULL".to_owned());
        let select_uuid = uuid_col
            .map(schema::quote)
            .unwrap_or_else(|| "NULL".to_owned());
        let row: Option<(Option<String>, Option<String>, Option<String>)> = conn
            .query_row(
                &format!(
                    "SELECT {select_name}, {select_status}, {select_uuid} FROM \"HumanUser\" WHERE id = ?1"
                ),
                [user_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?;
        let Some((name, status, uuid)) = row else {
            continue;
        };
        let mut entry = Map::new();
        entry.insert("name".to_owned(), Value::String(name.unwrap_or_default()));
        entry.insert("type".to_owned(), Value::String("HumanUser".to_owned()));
        entry.insert("id".to_owned(), json!(user_id));
        entry.insert("valid".to_owned(), Value::String("valid".to_owned()));
        entry.insert(
            "status".to_owned(),
            status.map(Value::String).unwrap_or(Value::Null),
        );
        if uuid_col.is_some() {
            entry.insert(
                "uuid".to_owned(),
                uuid.map(Value::String).unwrap_or(Value::Null),
            );
        }
        results.push(Value::Object(entry));
    }
    Ok(Value::Array(results))
}

/// Handle Shotgun's `following` JSON-RPC method.
pub(super) fn following(
    schema: &Schema,
    database: &Database,
    params: Option<&Value>,
) -> Result<Value, ReadError> {
    let user_id = parse_user_hash(schema, "following", params)?;
    let filter_entity_type = match params.and_then(|p| p.get("entity_type")) {
        None | Some(Value::Null) => None,
        Some(raw) => {
            let Some(kind) = raw
                .as_str()
                .filter(|kind| super::write::is_api_entity(schema, kind))
            else {
                return Err(fault(format!(
                    "API following() invalid/missing 'type' string:\n{}\nValid types:\n{}",
                    super::read::ruby_value(raw),
                    super::write::valid_entity_types(schema)
                )));
            };
            Some(kind)
        }
    };
    let filter_project_id = match params.and_then(|p| p.get("project")) {
        None | Some(Value::Null) => None,
        Some(raw) => {
            let (kind, id) = super::write::entity_hash(schema, "following", raw)?;
            if kind != "Project" {
                return Err(fault(format!(
                    "API following() invalid project type. Must be Project. Found: {kind}"
                )));
            }
            Some(id)
        }
    };
    let conn = database.open_read_only()?;
    if !record_exists(&conn, "HumanUser", user_id)? {
        return Err(fault(format!(
            "API following() user not found: HumanUser {user_id}"
        )));
    }
    let has_retired = has_retired_table(&conn)?;
    if let Some(project_id) = filter_project_id {
        if !record_exists(&conn, "Project", project_id)? {
            return Err(fault(format!(
                "API following() project not found: Project {project_id}"
            )));
        }
        if is_retired(&conn, has_retired, "Project", project_id)? {
            return Ok(json!([]));
        }
    }
    if !has_follows_table(&conn)? {
        return Ok(json!([]));
    }
    let rows: Vec<(String, i64)> = if let Some(et) = filter_entity_type {
        let mut stmt = conn.prepare(
            "SELECT entity_type, entity_id FROM _fake_sg_follows \
             WHERE user_id = ?1 AND entity_type = ?2 AND retired = 0 \
             ORDER BY entity_type ASC, entity_id ASC",
        )?;
        stmt.query_map(params![user_id, et], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<Result<_, _>>()?
    } else {
        let mut stmt = conn.prepare(
            "SELECT entity_type, entity_id FROM _fake_sg_follows \
             WHERE user_id = ?1 AND retired = 0 \
             ORDER BY entity_type ASC, entity_id ASC",
        )?;
        stmt.query_map([user_id], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<Result<_, _>>()?
    };
    let mut results = Vec::new();
    for (entity_type, entity_id) in rows {
        let Some(entity) = schema.entities.get(&entity_type) else {
            continue;
        };
        if !record_exists(&conn, &entity_type, entity_id)?
            || is_retired(&conn, has_retired, &entity_type, entity_id)?
        {
            continue;
        }
        if let Some(project_id) = filter_project_id {
            let Some((proj_type_col, proj_id_col)) = entity
                .fields
                .get("project")
                .and_then(|field| field.storage.entity_columns())
            else {
                continue;
            };
            let matches_project: bool = conn.query_row(
                &format!(
                    "SELECT EXISTS(SELECT 1 FROM {} WHERE id = ?1 AND {} = 'Project' AND {} = ?2)",
                    schema::quote(&entity_type),
                    schema::quote(proj_type_col),
                    schema::quote(proj_id_col)
                ),
                params![entity_id, project_id],
                |row| row.get(0),
            )?;
            if !matches_project {
                continue;
            }
        }
        results.push(json!({"type": entity_type, "id": entity_id}));
    }
    Ok(Value::Array(results))
}

/// Resolve all active `HumanUser` IDs linked directly or through `Group`s in a multi-entity field.
pub(super) fn linked_human_users(
    schema: &Schema,
    transaction: &Transaction<'_>,
    owner_type: &str,
    owner_id: i64,
    field_name: &str,
) -> Result<BTreeSet<i64>, ReadError> {
    let mut users = BTreeSet::new();
    let Some(links) =
        super::write::read_multi_links(schema, transaction, owner_type, owner_id, field_name)?
    else {
        return Ok(users);
    };
    let mut group_ids = Vec::new();
    for (target_type, target_id) in links {
        if target_type == "HumanUser" {
            users.insert(target_id);
        } else if target_type == "Group" {
            group_ids.push(target_id);
        }
    }
    for group_id in group_ids {
        if let Some(members) =
            super::write::read_multi_links(schema, transaction, "Group", group_id, "users")?
        {
            for (member_type, member_id) in members {
                if member_type == "HumanUser" {
                    users.insert(member_id);
                }
            }
        }
    }
    Ok(users)
}

#[cfg(test)]
mod tests {
    //! Verify follow storage, follower metadata fields including `uuid`, and filtering.

    use std::collections::BTreeMap;

    use crate::schema::{Entity, Field, FieldStorage, FieldType, Metadata};

    use super::*;

    /// Build a minimal scalar field descriptor for unit test schemas.
    fn scalar_field(name: &str, data_type: &str) -> Field {
        Field {
            display_column_id: None,
            data_type: FieldType::new(data_type, Metadata::new(Some(json!({})), None, None))
                .unwrap(),
            display_name: None,
            description: None,
            storage: FieldStorage::Scalar(name.into()),
        }
    }

    /// Return `uuid` in `followers()` entries when `HumanUser` stores a `uuid` column.
    #[test]
    fn followers_includes_uuid_when_present_in_schema() {
        let mut schema = Schema::default();
        schema.entities.insert(
            "HumanUser".into(),
            Entity {
                official_schema: Some(json!({})),
                fields: BTreeMap::from([
                    ("id".into(), scalar_field("id", "number")),
                    ("name".into(), scalar_field("name", "text")),
                    (
                        "sg_status_list".into(),
                        scalar_field("sg_status_list", "status_list"),
                    ),
                    ("uuid".into(), scalar_field("uuid", "uuid")),
                ]),
                ..Entity::default()
            },
        );
        schema.entities.insert(
            "Shot".into(),
            Entity {
                official_schema: Some(json!({})),
                fields: BTreeMap::from([("id".into(), scalar_field("id", "number"))]),
                ..Entity::default()
            },
        );
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("follow_uuid.sqlite");
        let conn = Connection::open(&db).unwrap();
        conn.execute_batch(
            "CREATE TABLE \"HumanUser\" (id INTEGER PRIMARY KEY, name TEXT, sg_status_list TEXT, uuid TEXT);
             CREATE TABLE \"Shot\" (id INTEGER PRIMARY KEY);
             INSERT INTO \"HumanUser\" VALUES (1, 'Ada', 'act', '11111111-2222-3333-4444-555555555555');
             INSERT INTO \"Shot\" VALUES (10);",
        )
        .unwrap();
        drop(conn);
        let db = Database::file(db);

        let res = follow(
            &schema,
            &db,
            Some(&json!({"user": {"type": "HumanUser", "id": 1}, "entity": {"type": "Shot", "id": 10}})),
        )
        .unwrap();
        assert_eq!(res["followed"], json!(true));

        let list = followers(
            &schema,
            &db,
            Some(&json!({"entity": {"type": "Shot", "id": 10}})),
        )
        .unwrap();
        assert_eq!(
            list,
            json!([{
                "name": "Ada",
                "type": "HumanUser",
                "id": 1,
                "valid": "valid",
                "status": "act",
                "uuid": "11111111-2222-3333-4444-555555555555"
            }])
        );
    }
}
