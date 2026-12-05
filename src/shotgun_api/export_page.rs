//! Export configured Shotgun Pages as CSV.
//!
//! The web page stores each Page's export layouts. JSON-RPC reads the selected
//! layout, applies its read filters and sort order, and formats the result as
//! Shotgun's BOM-prefixed CSV response.

use std::path::Path;

use chrono::{DateTime, NaiveDate, NaiveDateTime, Utc};
use rusqlite::{Connection, OpenFlags};
use serde_json::{Map, Value, json};

use crate::{
    preferences::SitePreferences,
    schema::{self, Field, FieldType, Schema},
};

use super::{
    identity::Claim,
    read::{self, ReadResult, VisibilityMode},
};

/// One requested CSV column resolved against the cloned schema.
struct CsvColumn {
    path: String,
    header: String,
    data_type: String,
}

/// Build a JSON-RPC fault body with an optional Shotgun error code.
fn fault_body(message: impl Into<String>, code: Option<u8>) -> Value {
    let mut body = json!({"exception": true, "message": message.into()});
    if let Some(code) = code {
        body["error_code"] = json!(code);
    }
    body
}

/// Handle `export_page` and return its complete response body.
pub(super) fn export_page(
    schema: &Schema,
    path: &Path,
    params: Option<&Value>,
    claim: Option<&Claim>,
) -> ReadResult<Value> {
    let empty = Value::Object(Map::new());
    let params = params.unwrap_or(&empty);
    let Some(object) = params.as_object() else {
        return Ok(fault_body(
            format!(
                "API export_page() invalid/missing hash method argument:\n{}",
                read::ruby_value(params)
            ),
            Some(103),
        ));
    };
    let Some(format_value) = object.get("format").and_then(Value::as_str) else {
        return Ok(fault_body(
            format!(
                "API export_page() 'format' missing:\n{}",
                read::ruby_value(params)
            ),
            Some(103),
        ));
    };
    let Some(page_id) = object.get("page_id").and_then(Value::as_i64) else {
        let message = if object.get("page_id").is_none_or(Value::is_null) {
            format!(
                "API export_page() 'page_id' missing:\n{}",
                read::ruby_value(params)
            )
        } else {
            format!(
                "API export_page() invalid 'page_id':\n{}",
                read::ruby_value(params)
            )
        };
        return Ok(fault_body(message, Some(103)));
    };
    if page_id <= 0 {
        return Ok(fault_body(
            format!(
                "API export_page() invalid 'page_id':\n{}",
                read::ruby_value(params)
            ),
            Some(103),
        ));
    }

    let mut database = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let transaction = database.transaction()?;
    super::write::initialize_actor(schema, &transaction, claim)?;
    if !SitePreferences::load(&transaction)?.bool_pref("enable_export_csv_api", false) {
        return Ok(fault_body(
            "This functionality is currently not available",
            Some(103),
        ));
    }
    if !page_exists(&transaction, page_id)? {
        return Ok(fault_body(
            format!("Trying to perform export for retired Page id={page_id}"),
            Some(103),
        ));
    }
    let layout_name = object.get("layout_name").and_then(Value::as_str);
    let Some(csv_spec) = load_export_spec(&transaction, page_id, layout_name)? else {
        return Ok(fault_body(
            format!("Export for Page id={page_id} not available"),
            Some(103),
        ));
    };
    if format_value != "csv" {
        return Ok(fault_body(
            format!("Invalid format: {format_value} for page export, expected one of csv"),
            Some(103),
        ));
    }
    let response = build_csv(schema, &transaction, &csv_spec)?;
    transaction.commit()?;
    Ok(response)
}

/// Check whether the Page exists and is not retired.
fn page_exists(connection: &Connection, page_id: i64) -> ReadResult<bool> {
    let table_exists = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='Page')",
        [],
        |row| row.get::<_, bool>(0),
    )?;
    if !table_exists {
        return Ok(false);
    }
    let active: bool = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM Page WHERE id = ?1)",
        [page_id],
        |row| row.get(0),
    )?;
    if !active {
        return Ok(false);
    }
    let has_retired_table = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='_fake_sg_retired_entities')",
        [],
        |row| row.get::<_, bool>(0),
    )?;
    if !has_retired_table {
        return Ok(true);
    }
    Ok(!connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM _fake_sg_retired_entities WHERE entity_type='Page' AND entity_id=?1)",
        [page_id],
        |row| row.get::<_, bool>(0),
    )?)
}

/// Load the export specification matching a Page and requested display layout.
fn load_export_spec(
    connection: &Connection,
    page_id: i64,
    requested_layout: Option<&str>,
) -> ReadResult<Option<Value>> {
    let exists = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='_fake_sg_page_exports')",
        [],
        |row| row.get::<_, bool>(0),
    )?;
    if !exists {
        return Ok(None);
    }
    let mut statement = connection.prepare(
        "SELECT layout_name, layout_display_name, exportable, csv_spec \
         FROM _fake_sg_page_exports WHERE page_id = ?1",
    )?;
    let rows = statement.query_map([page_id.to_string()], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, bool>(2)?,
            row.get::<_, Option<String>>(3)?,
        ))
    })?;
    for row in rows {
        let (layout_name, display_name, exportable, spec) = row?;
        let matches_layout = match requested_layout {
            None => layout_name == "body",
            Some(name) => display_name == name,
        };
        if matches_layout && exportable {
            let Some(spec) = spec else {
                return Ok(None);
            };
            return Ok(Some(
                serde_json::from_str(&spec).unwrap_or(Value::String(spec)),
            ));
        }
    }
    Ok(None)
}

/// Build the BOM-prefixed CSV response from a stored Page specification.
fn build_csv(schema: &Schema, connection: &Connection, spec: &Value) -> ReadResult<Value> {
    let Some(object) = spec.as_object() else {
        return Err(read::fault("Invalid export specification"));
    };
    let Some(entity_type) = object.get("type").and_then(Value::as_str) else {
        return Err(read::fault("Invalid export specification"));
    };
    let columns = object
        .get("columns")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let names = object
        .get("column_display_names")
        .and_then(Value::as_object);
    let mut resolved = Vec::new();
    for value in columns {
        let Some(path) = value.as_str() else {
            continue;
        };
        if column_has_multi_entity_hop(schema, entity_type, path) {
            return Ok(fault_body(
                "Uncaught exception! undefined method 'display_column' for an instance of String",
                None,
            ));
        }
        if let Some(column) = resolve_column(schema, entity_type, path, names)? {
            resolved.push(column);
        }
    }
    if !resolved.iter().any(|column| column.path == "id") {
        resolved.insert(
            0,
            CsvColumn {
                path: "id".to_owned(),
                header: "Id".to_owned(),
                data_type: "number".to_owned(),
            },
        );
    }

    let mut read_fields: Vec<String> = resolved
        .iter()
        .filter(|column| {
            column.path != "id" && column.path != "time_logs_sum" && column.data_type != "image"
        })
        .map(|column| column.path.clone())
        .collect();
    read_fields.sort();
    read_fields.dedup();
    let read_params = make_read_params(object, entity_type, &read_fields);
    let rows = read::read_all(schema, connection, read_params, VisibilityMode::Read)?;

    let mut csv = String::from("\u{feff}");
    for column in &resolved {
        csv.push_str(&quote_cell(&column.header));
        csv.push(',');
    }
    csv.push('\n');
    for row in rows {
        for column in &resolved {
            let value = if column.path == "time_logs_sum" {
                let Some(id) = row.get("id").and_then(Value::as_i64) else {
                    return Err(read::fault("Exported record is missing its id"));
                };
                json!(time_logs_sum(schema, connection, entity_type, id)?)
            } else {
                column_value(&row, &column.path).clone()
            };
            if let Some(value) = format_cell(&value, &column.data_type, &column.path) {
                csv.push_str(&quote_cell(&value));
            }
            csv.push(',');
        }
        csv.push('\n');
    }
    Ok(json!({"results": csv}))
}

/// Sum the TimeLog durations linked to one entity for its virtual CSV column.
fn time_logs_sum(
    schema: &Schema,
    connection: &Connection,
    entity_type: &str,
    entity_id: i64,
) -> ReadResult<f64> {
    let time_log = schema
        .entities
        .get("TimeLog")
        .ok_or_else(|| read::fault("TimeLog schema is missing for time_logs_sum"))?;
    let (type_column, id_column) = time_log
        .fields
        .get("entity")
        .and_then(|field| field.storage.entity_columns())
        .ok_or_else(|| read::fault("TimeLog.entity storage is missing for time_logs_sum"))?;
    let duration_column = time_log
        .fields
        .get("duration")
        .and_then(|field| field.storage.scalar_column())
        .ok_or_else(|| read::fault("TimeLog.duration storage is missing for time_logs_sum"))?;
    let sql = format!(
        "SELECT COALESCE(SUM({}), 0.0) FROM {} WHERE {} = ?1 AND {} = ?2",
        schema::quote(duration_column),
        schema::quote("TimeLog"),
        schema::quote(type_column),
        schema::quote(id_column),
    );
    Ok(
        connection.query_row(&sql, [entity_type, &entity_id.to_string()], |row| {
            row.get(0)
        })?,
    )
}

/// Check whether a dotted export path traverses a multi-entity field.
fn column_has_multi_entity_hop(schema: &Schema, owner: &str, path: &str) -> bool {
    let parts: Vec<&str> = path.split('.').collect();
    let mut entity_type = owner;
    let mut index = 0;
    while index + 1 < parts.len() {
        let Some(field) = schema
            .entities
            .get(entity_type)
            .and_then(|entity| entity.fields.get(parts[index]))
        else {
            return false;
        };
        match &field.data_type {
            FieldType::MultiEntity(_) | FieldType::Addressing(_) => return true,
            FieldType::Entity(metadata) => {
                let target = parts[index + 1];
                if let Ok(Some(allowed)) = metadata.allowed_types()
                    && !allowed.contains(&target)
                {
                    return false;
                }
                entity_type = target;
                index += 2;
            }
            _ => return false,
        }
    }
    false
}

/// Build the client-style read request used to select and order export rows.
fn make_read_params(
    spec: &Map<String, Value>,
    entity_type: &str,
    return_fields: &[String],
) -> Value {
    let mut sorts = Vec::new();
    if let Some(items) = spec.get("sorts").and_then(Value::as_array) {
        for item in items {
            let Some(column) = item.get("column").and_then(Value::as_str) else {
                continue;
            };
            sorts.push(json!({
                "field_name": column,
                "direction": item.get("direction").cloned().unwrap_or_else(|| json!("asc"))
            }));
        }
    }
    json!({
        "type": entity_type,
        "return_fields": return_fields,
        "filters": spec.get("filters").cloned().unwrap_or_else(|| json!([])),
        "sorts": sorts,
        "return_only": "active",
        "include_archived_projects": spec.get("include_archived_projects")
            .cloned().unwrap_or_else(|| json!(false))
    })
}

/// Resolve one schema field or dotted path to its display header and value type.
fn resolve_column(
    schema: &Schema,
    owner: &str,
    path: &str,
    overrides: Option<&Map<String, Value>>,
) -> ReadResult<Option<CsvColumn>> {
    if path == "id" {
        return Ok(Some(CsvColumn {
            path: path.to_owned(),
            header: column_override(overrides, path).unwrap_or_else(|| "Id".to_owned()),
            data_type: "number".to_owned(),
        }));
    }
    let parts: Vec<&str> = path.split('.').collect();
    let mut current_type = owner;
    let mut headers = Vec::new();
    let mut index = 0;
    let mut final_field: Option<&Field> = None;
    while index < parts.len() {
        let Some(field) = schema
            .entities
            .get(current_type)
            .and_then(|entity| entity.fields.get(parts[index]))
        else {
            return Ok(None);
        };
        match &field.data_type {
            FieldType::Entity(metadata) if index + 2 < parts.len() => {
                let target = parts[index + 1];
                let allowed = metadata
                    .allowed_types()
                    .map_err(|error| read::fault(error.to_string()))?;
                if allowed
                    .as_ref()
                    .is_some_and(|types| !types.contains(&target))
                    || !schema.entities.contains_key(target)
                {
                    return Ok(None);
                }
                let field_label = field
                    .official_schema()
                    .and_then(|official| official.get("name"))
                    .and_then(|name| name.get("value"))
                    .and_then(Value::as_str)
                    .unwrap_or(parts[index])
                    .to_owned();
                let target_label = schema
                    .entities
                    .get(target)
                    .and_then(|entity| {
                        entity
                            .official_schema
                            .as_ref()
                            .and_then(|value| value.get("name"))
                            .and_then(|value| value.get("value"))
                            .and_then(Value::as_str)
                    })
                    .unwrap_or(target);
                headers.push(field_label);
                if headers.last().is_some_and(|label| label != target_label) {
                    headers.push(target_label.to_owned());
                }
                current_type = target;
                index += 2;
                final_field = None;
            }
            FieldType::MultiEntity(_) | FieldType::Addressing(_) if index + 2 < parts.len() => {
                return Ok(None);
            }
            _ => {
                if index + 1 != parts.len() {
                    return Ok(None);
                }
                final_field = Some(field);
                index += 1;
            }
        }
    }
    let Some(final_field) = final_field else {
        return Ok(None);
    };
    headers.push(
        final_field
            .official_schema()
            .and_then(|official| official.get("name"))
            .and_then(|name| name.get("value"))
            .and_then(Value::as_str)
            .unwrap_or_else(|| parts.last().unwrap_or(&path))
            .to_owned(),
    );
    let header = column_override(overrides, path).unwrap_or_else(|| headers.join(" > "));
    Ok(Some(CsvColumn {
        path: path.to_owned(),
        header,
        data_type: final_field.data_type.as_str().to_owned(),
    }))
}

/// Read a custom CSV header override for one column.
fn column_override(overrides: Option<&Map<String, Value>>, path: &str) -> Option<String> {
    overrides?.get(path)?.as_str().map(str::to_owned)
}

/// Find the value for a requested field in a record's flat dotted-field map.
fn column_value<'a>(record: &'a Map<String, Value>, path: &str) -> &'a Value {
    record.get(path).unwrap_or(&Value::Null)
}

/// Format a CSV value, using `None` for source-specific bare empty cells.
fn format_cell(value: &Value, data_type: &str, path: &str) -> Option<String> {
    if value.is_null() {
        return if data_type == "duration" || path == "est_in_mins" {
            None
        } else {
            Some(String::new())
        };
    }
    if data_type == "image" {
        return Some(String::new());
    }
    if path == "est_in_mins" {
        return format_day_count(value);
    }
    match data_type {
        "checkbox" => Some(if value.as_bool() == Some(true) {
            "x".to_owned()
        } else {
            " ".to_owned()
        }),
        "date" => Some(format_date(value)),
        "date_time" => Some(format_datetime(value)),
        "duration" => format_day_count(value),
        _ => Some(format_general(value)),
    }
}

/// Format a numeric duration as a workday count at eight hours per day.
fn format_day_count(value: &Value) -> Option<String> {
    let minutes = value.as_f64()?;
    let days = minutes / 480.0;
    Some(format_float(days))
}

/// Format a date value as `YYYY-MM-DD`.
fn format_date(value: &Value) -> String {
    let Some(value) = value.as_str() else {
        return format_general(value);
    };
    NaiveDate::parse_from_str(value.get(..10).unwrap_or(value), "%Y-%m-%d")
        .map(|date| date.format("%Y-%m-%d").to_string())
        .unwrap_or_else(|_| value.to_owned())
}

/// Format a date-time as a 12-hour UTC timestamp.
fn format_datetime(value: &Value) -> String {
    let Some(text) = value.as_str() else {
        return format_general(value);
    };
    let parsed = DateTime::parse_from_rfc3339(text)
        .map(|value| value.with_timezone(&Utc).naive_utc())
        .or_else(|_| NaiveDateTime::parse_from_str(text, "%Y-%m-%d %H:%M:%S"));
    parsed
        .map(|value| value.format("%Y/%m/%d %I:%M:%S %p").to_string())
        .unwrap_or_else(|_| text.to_owned())
}

/// Format scalar values, links, and multi-entity values for CSV.
fn format_general(value: &Value) -> String {
    match value {
        Value::Null => String::new(),
        Value::Bool(true) => "x".to_owned(),
        Value::Bool(false) => " ".to_owned(),
        Value::Number(number) => number.to_string(),
        Value::String(text) => text.to_owned(),
        Value::Array(values) => values
            .iter()
            .filter_map(entity_name)
            .collect::<Vec<_>>()
            .join(", "),
        Value::Object(object) => object
            .get("name")
            .and_then(Value::as_str)
            .or_else(|| object.get("url").and_then(Value::as_str))
            .unwrap_or_default()
            .to_owned(),
    }
}

/// Read the display name from a link object.
fn entity_name(value: &Value) -> Option<String> {
    value.get("name").and_then(Value::as_str).map(str::to_owned)
}

/// Format a floating-point result like Ruby's compact CSV number rendering.
fn format_float(value: f64) -> String {
    if value.fract() == 0.0 {
        format!("{value:.1}")
    } else {
        value.to_string()
    }
}

/// Quote one CSV cell and escape embedded double quotes.
fn quote_cell(value: &str) -> String {
    format!("\"{}\"", value.replace('"', "\"\""))
}
