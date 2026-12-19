//! Thumbnails that Shotgun shows from other records, and `image_source_entity`.
//!
//! Every `image` field stores the record's own upload, but the field's
//! renderer decides what reads return:
//!
//! - `use_uploaded_image` shows the record's own upload.
//! - `use_image_query` (Shot and Asset by default) shows the image of the
//!   first record its saved JavaScript `query` finds, ordered by
//!   `image_sorts` (newest Version linked through `entity` when no query is
//!   saved). That record's image is shown even when it is null; the own upload
//!   shows only when the query finds no record.
//! - `use_latest_version_or_note` (Tasks) shows the newest Version (by
//!   `sg_task`) or Note (by `tasks`) that has an image, else the Task's own
//!   upload, else the own upload of the Task's `entity`.
//!
//! `image_source_entity` names the record the shown image came from (the
//! record itself for its own upload, and a `Linked <Type>` name for a Task's
//! entity), or null when no image shows. Filters on `image` still test the
//! record's own upload, filters on `image_source_entity` match every record,
//! write results return the own upload, and REST file downloads serve the own
//! upload (a Task without one serves its entity's). Records created in the
//! same second are ordered by ID, and a Version beats a Note created in the
//! same second; the reference's order within one second is not verified.

use rusqlite::{Connection, OptionalExtension, types::Value as SqlValue};
use serde_json::{Map, Value, json};

use crate::schema::{self, Entity, Field, FieldType, Schema};

use super::computed::substitute_parent_entity_token;
use super::read::{ReadResult, SqlExpr, compile_filter_value, lookup_display_name, scalar_column};

/// The request parameter that chooses which image value a read returns.
pub(super) const VIEW_PARAMETER: &str = "_fake_sg_image_view";

/// Which value an `image` field read returns.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum View {
    /// The image Shotgun shows, following the field's renderer.
    Shown,
    /// The record's own upload, as write results return it.
    Stored,
    /// The file the REST download route serves.
    Download,
}

impl View {
    /// Read the view a request asks for through [`VIEW_PARAMETER`].
    ///
    /// Internal callers set it; requests without it read the shown image.
    pub(super) fn from_params(params: Option<&Value>) -> Self {
        match params
            .and_then(|params| params.get(VIEW_PARAMETER))
            .and_then(Value::as_str)
        {
            Some("stored") => Self::Stored,
            Some("download") => Self::Download,
            _ => Self::Shown,
        }
    }
}

/// How an `image` field picks the image it shows.
enum Mode<'a> {
    /// The record's own upload.
    Uploaded,
    /// The first record a query finds, or the own upload when it finds none.
    Query {
        query: Option<&'a Map<String, Value>>,
        sorts: Option<Vec<Value>>,
    },
    /// A Task's newest Version or Note with an image, its own upload, or its entity's.
    LatestVersionOrNote,
}

/// Where a shown image came from.
struct Source {
    kind: String,
    id: i64,
    /// A name the reference reports instead of the record's display name.
    name: Option<String>,
}

/// The image a read shows and the record it came from.
struct Shown {
    url: Option<String>,
    source: Option<Source>,
}

impl Shown {
    /// Show a record's image, naming it as the source only when there is one.
    fn from(kind: &str, id: i64, url: Option<String>, name: Option<String>) -> Self {
        let source = url.is_some().then(|| Source {
            kind: kind.to_owned(),
            id,
            name,
        });
        Self { url, source }
    }
}

/// Read an `image` field's renderer.
fn mode(field: &Field) -> ReadResult<Mode<'_>> {
    let FieldType::Image(metadata) = &field.data_type else {
        return Ok(Mode::Uploaded);
    };
    Ok(match metadata.render_method()? {
        Some("use_image_query") => Mode::Query {
            query: metadata.query()?,
            sorts: metadata.image_sorts()?,
        },
        Some("use_latest_version_or_note") => Mode::LatestVersionOrNote,
        _ => Mode::Uploaded,
    })
}

/// Return whether reading `field_name` on `entity` goes through this module.
///
/// That is `image_source_entity`, and `image` when it does not simply show
/// the record's own upload.
pub(super) fn computed(entity: &Entity, field_name: &str) -> ReadResult<bool> {
    let Some(field) = entity.fields.get(field_name) else {
        return Ok(false);
    };
    Ok(match field_name {
        "image_source_entity" => matches!(field.data_type, FieldType::Entity(_)),
        "image" => !matches!(mode(field)?, Mode::Uploaded),
        _ => false,
    })
}

/// Read `image` or `image_source_entity` for one record.
///
/// `image` returns the stored internal URL (expanded later like any image),
/// and `image_source_entity` a link with its display name, or null.
#[allow(
    clippy::too_many_arguments,
    reason = "Image evaluation needs schema, connection, record identity, view, clock, and retirement flag"
)]
pub(super) fn evaluate(
    schema: &Schema,
    database: &Connection,
    entity_type: &str,
    id: i64,
    field_name: &str,
    view: View,
    clock: &str,
    has_retired_table: bool,
) -> ReadResult<Value> {
    if field_name == "image" {
        let url = match view {
            View::Stored => own_image(schema, database, entity_type, id)?,
            View::Download => download(schema, database, entity_type, id)?,
            View::Shown => shown(schema, database, entity_type, id, clock, has_retired_table)?.url,
        };
        return Ok(url.map_or(Value::Null, Value::String));
    }
    let Some(source) = shown(schema, database, entity_type, id, clock, has_retired_table)?.source
    else {
        return Ok(Value::Null);
    };
    let name = match source.name {
        Some(name) => Some(name),
        None => lookup_display_name(schema, database, &source.kind, source.id)?,
    };
    Ok(json!({"id": source.id, "name": name, "type": source.kind}))
}

/// Read a record's own stored `image` value, if the type stores one.
fn own_image(
    schema: &Schema,
    database: &Connection,
    entity_type: &str,
    id: i64,
) -> ReadResult<Option<String>> {
    let Some(column) = schema
        .entities
        .get(entity_type)
        .and_then(|entity| entity.fields.get("image"))
        .filter(|field| matches!(field.data_type, FieldType::Image(_)))
        .and_then(|field| field.storage.scalar_column())
    else {
        return Ok(None);
    };
    Ok(database
        .query_row(
            &format!(
                "SELECT {} FROM {} WHERE id = ?1",
                schema::quote(column),
                schema::quote(entity_type)
            ),
            [id],
            |row| row.get::<_, Option<String>>(0),
        )
        .optional()?
        .flatten())
}

/// Find the record a Task's thumbnail falls back to: its `entity` link.
fn linked_entity(
    schema: &Schema,
    database: &Connection,
    entity_type: &str,
    id: i64,
) -> ReadResult<Option<(String, i64)>> {
    let Some((type_column, id_column)) = schema
        .entities
        .get(entity_type)
        .and_then(|entity| entity.fields.get("entity"))
        .and_then(|field| field.storage.entity_columns())
    else {
        return Ok(None);
    };
    let link: Option<(Option<String>, Option<i64>)> = database
        .query_row(
            &format!(
                "SELECT {}, {} FROM {} WHERE id = ?1",
                schema::quote(type_column),
                schema::quote(id_column),
                schema::quote(entity_type)
            ),
            [id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    Ok(match link {
        Some((Some(kind), Some(id))) => Some((kind, id)),
        _ => None,
    })
}

/// Return the file the REST download route serves: the own upload, or for a
/// Task without one, its entity's own upload.
fn download(
    schema: &Schema,
    database: &Connection,
    entity_type: &str,
    id: i64,
) -> ReadResult<Option<String>> {
    if let Some(url) = own_image(schema, database, entity_type, id)? {
        return Ok(Some(url));
    }
    let Some(field) = schema
        .entities
        .get(entity_type)
        .and_then(|entity| entity.fields.get("image"))
    else {
        return Ok(None);
    };
    if !matches!(mode(field)?, Mode::LatestVersionOrNote) {
        return Ok(None);
    }
    match linked_entity(schema, database, entity_type, id)? {
        Some((kind, linked)) => own_image(schema, database, &kind, linked),
        None => Ok(None),
    }
}

/// Work out the image a record shows and where it came from.
fn shown(
    schema: &Schema,
    database: &Connection,
    entity_type: &str,
    id: i64,
    clock: &str,
    has_retired_table: bool,
) -> ReadResult<Shown> {
    let Some(field) = schema
        .entities
        .get(entity_type)
        .and_then(|entity| entity.fields.get("image"))
        .filter(|field| matches!(field.data_type, FieldType::Image(_)))
    else {
        return Ok(Shown {
            url: None,
            source: None,
        });
    };
    let own = || -> ReadResult<Shown> {
        Ok(Shown::from(
            entity_type,
            id,
            own_image(schema, database, entity_type, id)?,
            None,
        ))
    };
    match mode(field)? {
        Mode::Uploaded => own(),
        Mode::Query { query, sorts } => {
            let default;
            let query = match query {
                Some(query) => query,
                None => {
                    default = default_query(entity_type, id);
                    &default
                }
            };
            match first_match(
                schema,
                database,
                entity_type,
                id,
                query,
                sorts.as_deref(),
                clock,
                has_retired_table,
            )? {
                Some((kind, found, url)) => Ok(Shown::from(&kind, found, url, None)),
                None => own(),
            }
        }
        Mode::LatestVersionOrNote => {
            if let Some((kind, found, url)) =
                latest_version_or_note(schema, database, entity_type, id, clock, has_retired_table)?
            {
                return Ok(Shown::from(&kind, found, Some(url), None));
            }
            let shown = own()?;
            if shown.url.is_some() {
                return Ok(shown);
            }
            match linked_entity(schema, database, entity_type, id)? {
                Some((kind, linked)) => Ok(Shown::from(
                    &kind,
                    linked,
                    own_image(schema, database, &kind, linked)?,
                    Some(format!("Linked {kind}")),
                )),
                None => Ok(shown),
            }
        }
    }
}

/// The query a query-mode image field uses when none is saved.
fn default_query(entity_type: &str, id: i64) -> Map<String, Value> {
    let Value::Object(query) = json!({
        "entity_type": "Version",
        "filters": {"logical_operator": "and", "conditions": [
            {"path": "entity", "relation": "is", "values": [{"type": entity_type, "id": id}]},
        ]},
    }) else {
        unreachable!("the default query is an object")
    };
    query
}

/// Drop conditions the web app saved as switched off (`"active": "false"`).
fn active_conditions(filter: &Value) -> Value {
    match filter {
        Value::Object(map) => {
            let mut out = map.clone();
            if let Some(Value::Array(conditions)) = map.get("conditions") {
                out.insert(
                    "conditions".to_owned(),
                    Value::Array(
                        conditions
                            .iter()
                            .filter(|condition| {
                                !matches!(condition.get("active"), Some(Value::Bool(false)))
                                    && condition.get("active").and_then(Value::as_str)
                                        != Some("false")
                            })
                            .map(active_conditions)
                            .collect(),
                    ),
                );
            }
            Value::Object(out)
        }
        Value::Array(items) => Value::Array(items.iter().map(active_conditions).collect()),
        other => other.clone(),
    }
}

/// Run an image query and return the first active record it finds with its image.
///
/// Records follow `image_sorts` (newest `created_at` first by default), with
/// later IDs first among ties, and retired and draft records are skipped.
#[allow(
    clippy::too_many_arguments,
    reason = "Query evaluation needs schema, connection, owner identity, query, sorts, clock, and retirement flag"
)]
fn first_match(
    schema: &Schema,
    database: &Connection,
    owner_type: &str,
    owner_id: i64,
    query: &Map<String, Value>,
    sorts: Option<&[Value]>,
    clock: &str,
    has_retired_table: bool,
) -> ReadResult<Option<(String, i64, Option<String>)>> {
    let Some(target_name) = query.get("entity_type").and_then(Value::as_str) else {
        return Ok(None);
    };
    let Some(target) = schema.entities.get(target_name) else {
        return Ok(None);
    };
    let filters = query
        .get("filters")
        .map(|filters| {
            substitute_parent_entity_token(&active_conditions(filters), owner_type, owner_id)
        })
        .unwrap_or_else(|| json!([]));
    let mut predicate = compile_filter_value(
        schema,
        target_name,
        target,
        &filters,
        clock,
        has_retired_table,
    )?;
    push_visibility(&mut predicate, target_name, target, has_retired_table);
    let image = target
        .fields
        .get("image")
        .filter(|field| matches!(field.data_type, FieldType::Image(_)))
        .and_then(|field| field.storage.scalar_column())
        .map_or_else(
            || "NULL".to_owned(),
            |column| format!("t.{}", schema::quote(column)),
        );
    let default_sorts = [json!({"column": "created_at", "direction": "desc"})];
    let mut order = Vec::new();
    for sort in sorts.unwrap_or(&default_sorts) {
        let Some(name) = sort.get("column").and_then(Value::as_str) else {
            continue;
        };
        let Ok(column) = scalar_column(target, name) else {
            continue;
        };
        let direction = if sort.get("direction").and_then(Value::as_str) == Some("asc") {
            "ASC"
        } else {
            "DESC"
        };
        let column = format!("t.{}", schema::quote(column));
        order.push(format!("{column} IS NULL, {column} {direction}"));
    }
    order.push("t.id DESC".to_owned());
    let mut sql = SqlExpr::raw(format!(
        "SELECT t.id, {image} FROM {} t WHERE ",
        schema::quote(target_name)
    ));
    sql.push_expr(predicate);
    sql.push_sql(&format!(" ORDER BY {} LIMIT 1", order.join(", ")));
    Ok(database
        .query_row(&sql.sql, rusqlite::params_from_iter(&sql.params), |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, Option<String>>(1)?))
        })
        .optional()?
        .map(|(id, url)| (target_name.to_owned(), id, url)))
}

/// Restrict a query to active records, and to published Notes.
fn push_visibility(
    predicate: &mut SqlExpr,
    target_name: &str,
    target: &Entity,
    has_retired_table: bool,
) {
    let mut wrapped = SqlExpr::raw("(");
    wrapped.push_expr(std::mem::replace(predicate, SqlExpr::raw("")));
    wrapped.push_sql(")");
    if has_retired_table {
        wrapped.push_sql(
            " AND NOT EXISTS (SELECT 1 FROM _fake_sg_retired_entities r WHERE r.entity_type = ",
        );
        wrapped.push_param(SqlValue::Text(target_name.to_owned()));
        wrapped.push_sql(" AND r.entity_id = t.id)");
    }
    if target_name == "Note"
        && let Some(column) = target
            .fields
            .get("publish_status")
            .and_then(|field| field.storage.scalar_column())
    {
        wrapped.push_sql(&format!(" AND t.{} IS NOT 'draft'", schema::quote(column)));
    }
    *predicate = wrapped;
}

/// Find a Task's newest linked Version (`sg_task`) or Note (`tasks`) with an image.
///
/// Returns the record's type, ID, and stored image. The newer `created_at`
/// wins; a Version wins a tie with a Note.
fn latest_version_or_note(
    schema: &Schema,
    database: &Connection,
    owner_type: &str,
    owner_id: i64,
    clock: &str,
    has_retired_table: bool,
) -> ReadResult<Option<(String, i64, String)>> {
    let mut best: Option<(Option<String>, String, i64, String)> = None;
    for (target_name, link) in [("Version", "sg_task"), ("Note", "tasks")] {
        let Some(target) = schema.entities.get(target_name) else {
            continue;
        };
        if !target.fields.contains_key(link) {
            continue;
        }
        let Some(image) = target
            .fields
            .get("image")
            .filter(|field| matches!(field.data_type, FieldType::Image(_)))
            .and_then(|field| field.storage.scalar_column())
        else {
            continue;
        };
        let created = scalar_column(target, "created_at").ok();
        let filters = json!({"logical_operator": "and", "conditions": [
            {"path": link, "relation": "is", "values": [{"type": owner_type, "id": owner_id}]},
        ]});
        let mut predicate = compile_filter_value(
            schema,
            target_name,
            target,
            &filters,
            clock,
            has_retired_table,
        )?;
        push_visibility(&mut predicate, target_name, target, has_retired_table);
        let image = format!("t.{}", schema::quote(image));
        let created =
            created.map_or_else(|| "NULL".to_owned(), |c| format!("t.{}", schema::quote(c)));
        let mut sql = SqlExpr::raw(format!(
            "SELECT {created}, t.id, {image} FROM {} t WHERE {image} IS NOT NULL AND ",
            schema::quote(target_name)
        ));
        sql.push_expr(predicate);
        sql.push_sql(&format!(
            " ORDER BY {created} IS NULL, {created} DESC, t.id DESC LIMIT 1"
        ));
        let found: Option<(Option<String>, i64, String)> = database
            .query_row(&sql.sql, rusqlite::params_from_iter(&sql.params), |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?))
            })
            .optional()?;
        if let Some((created, id, url)) = found
            && best
                .as_ref()
                .is_none_or(|(best_created, ..)| created > *best_created)
        {
            best = Some((created, target_name.to_owned(), id, url));
        }
    }
    Ok(best.map(|(_, kind, id, url)| (kind, id, url)))
}
