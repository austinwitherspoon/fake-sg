//! Apply Shotgun mutations atomically to the cloned SQLite database.

use std::{path::Path, time::Duration};

use rusqlite::{
    Connection, OpenFlags, OptionalExtension, Transaction, TransactionBehavior, params_from_iter,
    types::Value as SqlValue,
};
use serde_json::{Value, json};

use super::read::ReadError;
use crate::schema::{self, FieldType, Schema};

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
        "update" => update(schema, transaction, params),
        "create" => create(schema, transaction, params),
        "batch" => batch(schema, transaction, params),
        _ => Err(fault(format!("Mutation {method:?} is not implemented"))),
    }
}

/// Execute ordered batch requests in the shared transaction or roll them all back.
fn batch(
    schema: &Schema,
    transaction: &Transaction<'_>,
    params: &Value,
) -> Result<Value, ReadError> {
    let calls = params
        .as_array()
        .ok_or_else(|| fault("Batch requests must be a list"))?;
    let mut results = Vec::with_capacity(calls.len());
    for call in calls {
        let method = call
            .get("request_type")
            .and_then(Value::as_str)
            .filter(|method| matches!(*method, "create" | "update" | "delete"))
            .ok_or_else(|| fault("Invalid batch request type"))?;
        results.push(mutate(schema, transaction, method, call)?);
    }
    Ok(Value::Array(results))
}

/// Create a record and project the requested fields before committing its transaction.
fn create(
    schema: &Schema,
    transaction: &Transaction<'_>,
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
    let fields = params
        .get("fields")
        .and_then(Value::as_array)
        .ok_or_else(|| fault("Mutation fields must be a list"))?;
    let requested = params
        .get("return_fields")
        .and_then(Value::as_array)
        .ok_or_else(|| fault("return_fields must be a list"))?;
    let mut return_fields = Vec::new();
    for value in requested {
        return_fields.push(
            value
                .as_str()
                .ok_or_else(|| fault("Invalid return field"))?
                .to_owned(),
        );
    }
    let mut supplied = std::collections::BTreeSet::new();
    for entry in fields {
        let field = entry
            .get("field_name")
            .and_then(Value::as_str)
            .ok_or_else(|| fault("Mutation field name must be a string"))?;
        if !supplied.insert(field) {
            return Err(fault("Duplicate mutation field"));
        }
        if !return_fields.iter().any(|existing| existing == field) {
            return_fields.push(field.to_owned());
        }
    }
    let mut defaults = Vec::new();
    for (field_name, field) in &entity.fields {
        let Some(official) = field.official_schema() else {
            continue;
        };
        let editable = official
            .get("editable")
            .and_then(|value| value.get("value"))
            .and_then(Value::as_bool)
            == Some(true);
        let default = official
            .get("properties")
            .and_then(|value| value.get("default_value"))
            .and_then(|value| value.get("value"))
            .filter(|value| !value.is_null());
        let mandatory = official
            .get("mandatory")
            .and_then(|value| value.get("value"))
            .and_then(Value::as_bool)
            == Some(true);
        if editable && mandatory && default.is_none() && !supplied.contains(field_name.as_str()) {
            return Err(fault(format!(
                "Required field {name}.{field_name} is missing"
            )));
        }
        if editable
            && !supplied.contains(field_name.as_str())
            && let (Some(value), Some(column)) = (default, field.storage.scalar_column())
        {
            defaults.push((column, scalar_value(&field.data_type, value)?));
        }
    }
    let table = schema::quote(name);
    let previous: i64 = transaction.query_row(
        &format!("SELECT COALESCE(MAX(id), 0) FROM {table}"),
        [],
        |row| row.get(0),
    )?;
    let id = previous
        .max(0)
        .checked_add(1)
        .ok_or_else(|| fault("Entity ID space exhausted"))?;
    let mut columns = vec!["id".to_owned()];
    let mut values = vec![SqlValue::Integer(id)];
    for (column, value) in defaults {
        columns.push(schema::quote(column));
        values.push(value);
    }
    transaction.execute(
        &format!(
            "INSERT INTO {table} ({}) VALUES ({})",
            columns.join(", "),
            vec!["?"; columns.len()].join(", ")
        ),
        params_from_iter(&values),
    )?;
    update(
        schema,
        transaction,
        &json!({"type":name, "id":id, "fields":fields}),
    )?;
    project(schema, transaction, name, id, return_fields, false)
}

/// Update supported scalar and single-entity fields and return their stored values.
fn update(
    schema: &Schema,
    transaction: &Transaction<'_>,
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
    let exists: bool = transaction.query_row(
        &format!(
            "SELECT EXISTS(SELECT 1 FROM {} WHERE id = ?1)",
            schema::quote(name)
        ),
        [id],
        |row| row.get(0),
    )?;
    if !exists {
        return Err(fault(format!(
            "API update() CRUD ERROR #3: Entity of type [{name}] with id={id} does not exist."
        )));
    }
    let fields = params
        .get("fields")
        .and_then(Value::as_array)
        .ok_or_else(|| fault("Mutation fields must be a list"))?;
    let mut assignments = Vec::new();
    let mut values = Vec::new();
    let mut return_fields = Vec::new();
    for entry in fields {
        let field_name = entry
            .get("field_name")
            .and_then(Value::as_str)
            .ok_or_else(|| fault("Mutation field name must be a string"))?;
        let value = entry
            .get("value")
            .ok_or_else(|| fault("Mutation field value is missing"))?;
        let field = entity.fields.get(field_name).ok_or_else(|| {
            fault(format!(
                "API update() {name}.{field_name} doesn't exist:\n{}",
                super::read::ruby_value(entry)
            ))
        })?;
        if field
            .official_schema()
            .and_then(|schema| schema.get("editable"))
            .and_then(|editable| editable.get("value"))
            .and_then(Value::as_bool)
            == Some(false)
        {
            return Err(fault(format!("Field {name}.{field_name} is not editable")));
        }
        if let FieldType::Entity(metadata) = &field.data_type {
            let (kind_column, id_column) = field
                .storage
                .entity_columns()
                .ok_or_else(|| fault("Entity field has no stored reference"))?;
            let (kind, target_id) = if value.is_null() {
                (SqlValue::Null, SqlValue::Null)
            } else {
                let kind = value
                    .get("type")
                    .and_then(Value::as_str)
                    .ok_or_else(|| fault("Entity reference requires a type"))?;
                let target_id = value
                    .get("id")
                    .and_then(Value::as_i64)
                    .filter(|id| *id > 0)
                    .ok_or_else(|| fault("Entity reference requires a valid ID"))?;
                if metadata
                    .allowed_types()?
                    .is_some_and(|types| !types.contains(&kind))
                {
                    return Err(fault(format!(
                        "Invalid entity type {kind:?} for {name}.{field_name}"
                    )));
                }
                if !schema.entities.contains_key(kind) {
                    return Err(fault(format!("Unknown entity type {kind:?}")));
                }
                let exists: bool = transaction.query_row(
                    &format!(
                        "SELECT EXISTS(SELECT 1 FROM {} WHERE id = ?1)",
                        schema::quote(kind)
                    ),
                    [target_id],
                    |row| row.get(0),
                )?;
                if !exists {
                    return Err(fault(format!("Linked {kind} {target_id} does not exist")));
                }
                (
                    SqlValue::Text(kind.to_owned()),
                    SqlValue::Integer(target_id),
                )
            };
            assignments.extend([
                format!("{} = ?", schema::quote(kind_column)),
                format!("{} = ?", schema::quote(id_column)),
            ]);
            values.extend([kind, target_id]);
        } else {
            let column = field
                .storage
                .scalar_column()
                .ok_or_else(|| fault(format!("Updating {name}.{field_name} is not implemented")))?;
            if let (FieldType::List(metadata), Some(text)) = (&field.data_type, value.as_str())
                && let Some(choices) = metadata.valid_values()?
                && !choices.contains(&text)
            {
                let choices = choices
                    .iter()
                    .map(|choice| format!("'{choice}'"))
                    .collect::<Vec<_>>()
                    .join(", ");
                return Err(fault(format!(
                    "API update() CRUD ERROR #5: Update failed for [{name}.{field_name}]: '{text}' is not a valid list value. Valid list values: {choices}."
                )));
            }
            if let (FieldType::StatusList(metadata), Some(text)) =
                (&field.data_type, value.as_str())
                && let Some(choices) = metadata.valid_values()?
            {
                let hidden = metadata.hidden_values()?.unwrap_or_default();
                if !choices.contains(&text) && !hidden.contains(&text) {
                    return Err(fault(format!(
                        "Invalid status value {text:?} for {name}.{field_name}"
                    )));
                }
            }
            let sql_value = scalar_value(&field.data_type, value)?;
            assignments.push(format!("{} = ?", schema::quote(column)));
            values.push(sql_value);
            let display_source = match name {
                "Asset" | "Shot" => Some("code"),
                "Project" => Some("name"),
                "Task" => Some("content"),
                "Note" => Some("subject"),
                _ => None,
            };
            if display_source == Some(field_name)
                && let Some(display) = entity
                    .fields
                    .get("cached_display_name")
                    .and_then(|field| field.storage.scalar_column())
            {
                assignments.push(format!("{} = ?", schema::quote(display)));
                values.push(scalar_value(&field.data_type, value)?);
            }
        }
        return_fields.push(field_name.to_owned());
    }
    if !assignments.is_empty() {
        values.push(SqlValue::Integer(id));
        transaction.execute(
            &format!(
                "UPDATE {} SET {} WHERE id = ?",
                schema::quote(name),
                assignments.join(", ")
            ),
            params_from_iter(&values),
        )?;
    }
    let has_retirement: bool = transaction.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='_fake_sg_retired_entities')",
        [], |row| row.get(0),
    )?;
    let retired = has_retirement && transaction.query_row(
        "SELECT EXISTS(SELECT 1 FROM _fake_sg_retired_entities WHERE entity_type = ?1 AND entity_id = ?2)",
        (name, id), |row| row.get::<_, bool>(0),
    )?;
    project(schema, transaction, name, id, return_fields, retired)
}

/// Read a mutation result on the same connection before publishing its transaction.
fn project(
    schema: &Schema,
    transaction: &Transaction<'_>,
    name: &str,
    id: i64,
    return_fields: Vec<String>,
    retired: bool,
) -> Result<Value, ReadError> {
    let read = json!({
        "type": name, "return_fields": return_fields,
        "filters": {"path":"id", "relation":"is", "values":[id]},
        "return_only": if retired { "retired" } else { "active" },
        "include_archived_projects": true,
        "paging":{"entities_per_page":1,"current_page":1}
    });
    let result = super::read::read_in_transaction(schema, transaction, Some(&read))?;
    result
        .get("entities")
        .and_then(Value::as_array)
        .and_then(|rows| rows.first())
        .cloned()
        .ok_or_else(|| fault("Mutated entity could not be read"))
}

/// Validate a supported scalar value before storing it in SQLite.
fn scalar_value(kind: &FieldType, value: &Value) -> Result<SqlValue, ReadError> {
    if value.is_null() {
        return Ok(SqlValue::Null);
    }
    match kind {
        FieldType::Checkbox(_) => value
            .as_bool()
            .map(|value| SqlValue::Integer(i64::from(value))),
        FieldType::Number(_) | FieldType::Duration(_) => value.as_i64().map(SqlValue::Integer),
        FieldType::Float(_) | FieldType::Currency(_) | FieldType::Percent(_) => value
            .as_f64()
            .filter(|value| value.is_finite())
            .map(SqlValue::Real),
        FieldType::Text(_) | FieldType::List(_) | FieldType::StatusList(_) => {
            value.as_str().map(|value| SqlValue::Text(value.to_owned()))
        }
        FieldType::Date(_) => value
            .as_str()
            .filter(|value| super::read::valid_date(value))
            .map(|value| SqlValue::Text(value.to_owned())),
        FieldType::DateTime(_) => value
            .as_str()
            .filter(|value| super::read::valid_datetime(value))
            .map(|value| SqlValue::Text(value.to_owned())),
        FieldType::Timecode(_) => value
            .as_i64()
            .map(|value| SqlValue::Text(value.to_string())),
        _ => {
            return Err(fault(format!(
                "Updating {} fields is not implemented",
                kind.as_str()
            )));
        }
    }
    .ok_or_else(|| fault(format!("Invalid value for {} field", kind.as_str())))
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
