//! REST entity record reads: mapping REST parameters onto the shared read engine.
//!
//! REST reads are answered by the same `read` operation JSON-RPC uses. This
//! module translates validated REST parameters into that operation's
//! parameters, so filters, sorting, paging, permissions, and faults behave
//! the same through both APIs.

use axum::{
    http::{StatusCode, header},
    response::{IntoResponse, Response},
};
use serde_json::{Value, json};

use super::{
    envelope,
    error::{self, RestError},
    inflect,
    params::{
        DEFAULT_PAGE_SIZE, FileAlt, ParamError, ReadKind, ReadParams, RecordParams, RecordRoute,
        parse_query, simple_filters, validate_read, validate_record,
    },
    search::{self, FilterMedia},
};
use crate::{
    file_storage::StoredFile,
    preferences::SitePreferences,
    schema::FieldType,
    schema::Schema,
    shotgun_api::{OpContext, fault::OpError},
};

/// What a REST entity read needs to know about the request beyond its parameters.
#[derive(Clone)]
pub(super) struct ReadRequest {
    /// The called version prefix (`/api/v1.1`), repeated in every link.
    pub prefix: &'static str,
    /// The entity path segment exactly as the client sent it.
    pub segment: String,
    /// The negotiated response content type.
    pub content_type: &'static str,
    /// Whether the request is `HEAD`, whose responses have no body.
    pub head: bool,
}

/// Why a REST read stopped before producing a response body.
pub(super) enum ReadFailure {
    /// A fault rendered in the REST error format.
    Rest(Box<RestError>),
    /// A fault response that is already rendered, such as the media-type 415.
    Rendered(Response),
    /// An unexpected failure, rendered as the reference's generic 500.
    Server,
}

impl From<Box<RestError>> for ReadFailure {
    /// Keep a REST fault for rendering.
    fn from(error: Box<RestError>) -> Self {
        Self::Rest(error)
    }
}

impl From<RestError> for ReadFailure {
    /// Keep a REST fault for rendering.
    fn from(error: RestError) -> Self {
        Self::Rest(Box::new(error))
    }
}

impl From<ParamError> for ReadFailure {
    /// Render parameter failures as the reference's `Request Parameters invalid.` fault.
    fn from(error: ParamError) -> Self {
        match error {
            ParamError::Invalid(failures) => failures.into_error().into(),
            ParamError::ServerError => Self::Server,
        }
    }
}

impl From<OpError> for ReadFailure {
    /// Render engine faults as REST errors and log internal failures.
    fn from(error: OpError) -> Self {
        match error {
            OpError::Fault(fault) => RestError::from(fault).into(),
            OpError::Internal(error) => {
                eprintln!("REST read internal error: {error}");
                Self::Server
            }
        }
    }
}

impl From<rusqlite::Error> for ReadFailure {
    /// Log SQLite failures and answer with the generic 500.
    fn from(error: rusqlite::Error) -> Self {
        eprintln!("REST read database error: {error}");
        Self::Server
    }
}

/// Resolve the request's entity segment to a routable entity type name.
///
/// Unknown and disabled types get the reference's `Entity type '...' does
/// not exist.` 404, echoing the segment as sent.
fn entity_type(context: &OpContext, segment: &str) -> Result<String, ReadFailure> {
    let conn = context.database.open_read_only()?;
    let preferences = SitePreferences::load(&conn)?;
    let schema = context.schema.read().unwrap_or_else(|e| e.into_inner());
    inflect::resolve_entity_type(&schema, &preferences, segment)
        .map(str::to_owned)
        .ok_or_else(|| error::unknown_entity_type(segment).into())
}

/// Records read for a REST response, wrapped in the REST envelope.
struct Records {
    /// The page's records.
    data: Vec<Value>,
    /// Dotted fields that could not follow their links, keyed by field with
    /// `[row index, reason]` pairs; empty when every link was followed.
    statuses: serde_json::Map<String, Value>,
}

impl Records {
    /// Build a response body from `data` and `links`, adding `statuses` when there are any.
    fn body(self, data: Value, links: Value) -> Value {
        let mut body = json!({"data": data, "links": links});
        if !self.statuses.is_empty() {
            body["statuses"] = Value::Object(self.statuses);
        }
        body
    }
}

/// Run the engine read and wrap each returned record in the REST envelope.
fn read_records(
    context: &OpContext,
    prefix: &str,
    entity_type: &str,
    read: &Value,
) -> Result<Records, ReadFailure> {
    let mut result = crate::shotgun_api::op_rest_read(context, Some(read))?;
    let entities = match result.get_mut("entities").map(Value::take) {
        Some(Value::Array(entities)) => entities,
        _ => return Err(ReadFailure::Server),
    };
    let statuses = match result.get_mut("statuses").map(Value::take) {
        Some(Value::Object(statuses)) => statuses,
        _ => serde_json::Map::new(),
    };
    let schema = context.schema.read().unwrap_or_else(|e| e.into_inner());
    let data = entities
        .into_iter()
        .map(|row| match row {
            Value::Object(row) => envelope::record(&schema, prefix, entity_type, row),
            other => other,
        })
        .collect();
    Ok(Records { data, statuses })
}

/// Answer `GET /entity/{entity}` with one page of records.
///
/// The entity path is resolved before parameters are checked, as the
/// reference does. Records carry only `type`, `id`, and links unless
/// `fields` asks for more, and the collection links repeat the entity
/// segment exactly as the client called it.
fn list_body(
    context: &OpContext,
    request: &ReadRequest,
    query: &str,
) -> Result<Value, ReadFailure> {
    let entity_type = entity_type(context, &request.segment)?;
    let params = validate_read(&parse_query(query), ReadKind::List)?;
    let filters = list_filters(&params)?;
    let read = {
        let schema = context.schema.read().unwrap_or_else(|e| e.into_inner());
        engine_read_params(&schema, &entity_type, &params, filters, DefaultFields::None)
    };
    let mut records = read_records(context, request.prefix, &entity_type, &read)?;
    let data = Value::Array(std::mem::take(&mut records.data));
    let path = format!("{}/entity/{}", request.prefix, request.segment);
    Ok(records.body(data, envelope::collection_links(&path, &params, &params)))
}

/// Answer `POST /entity/{entity}/_search` with one page of matching records.
///
/// Parameters come from the URL query, with each top-level key of the JSON
/// body replacing the query's value (a body `page` replaces the whole
/// `page` hash). The reference checks, in order: the entity path, the
/// parameters, the api3 media type, the filter shape, and then the engine
/// read. Collection links repeat only the parameters named in the URL
/// query, with their effective values, while `next` and `prev` follow the
/// effective page.
fn search_body(
    context: &OpContext,
    request: &ReadRequest,
    query: &str,
    body: &[u8],
    media: Result<FilterMedia, Response>,
) -> Result<Value, ReadFailure> {
    let entity_type = entity_type(context, &request.segment)?;
    let url_params = parse_query(query);
    let mut merged = url_params.clone();
    if let Ok(Value::Object(body)) = serde_json::from_slice::<Value>(body) {
        merged.extend(body);
    }
    let params = validate_read(&merged, ReadKind::Search)?;
    let media = media.map_err(ReadFailure::Rendered)?;
    let filters = search::engine_filters(params.filters.as_ref().unwrap_or(&Value::Null), media)?;
    let read = {
        let schema = context.schema.read().unwrap_or_else(|e| e.into_inner());
        engine_read_params(&schema, &entity_type, &params, filters, DefaultFields::None)
    };
    let mut records = read_records(context, request.prefix, &entity_type, &read)?;
    let data = Value::Array(std::mem::take(&mut records.data));
    let sent = |key: &str| url_params.contains_key(key);
    let shown = ReadParams {
        fields_param: params.fields_param.clone().filter(|_| sent("fields")),
        sort_param: params.sort_param.clone().filter(|_| sent("sort")),
        page_size: params.page_size.filter(|_| sent("page")),
        page_number: params.page_number.filter(|_| sent("page")),
        return_only: params.return_only.clone().filter(|_| sent("options")),
        include_archived_projects: params.include_archived_projects.filter(|_| sent("options")),
        local_timezone_offset: params.local_timezone_offset.filter(|_| sent("options")),
        ..ReadParams::default()
    };
    let path = format!("{}/entity/{}/_search", request.prefix, request.segment);
    Ok(records.body(data, envelope::collection_links(&path, &shown, &params)))
}

/// A successful REST read: a JSON document, or stored file bytes for `alt=original`.
pub(super) enum Reply {
    /// A JSON body sent with the negotiated content type.
    Json(Value),
    /// Stored bytes sent with their own content type.
    File(String, StoredFile),
    /// The answer for an image whose thumbnail is still pending.
    Pending(Response),
}

impl From<Value> for Reply {
    /// Treat a built JSON value as the response body.
    fn from(body: Value) -> Self {
        Self::Json(body)
    }
}

/// Run a blocking read body builder and render its result or failure.
///
/// `HEAD` requests get the same status and headers with an empty body.
async fn respond<F>(request: ReadRequest, build: F) -> Response
where
    F: FnOnce(&ReadRequest) -> Result<Reply, ReadFailure> + Send + 'static,
{
    let content_type = request.content_type;
    let head = request.head;
    let result = tokio::task::spawn_blocking(move || build(&request)).await;
    let mut response = match result {
        Ok(Ok(Reply::Json(body))) => (
            StatusCode::OK,
            [(header::CONTENT_TYPE, content_type)],
            body.to_string(),
        )
            .into_response(),
        Ok(Ok(Reply::File(file_type, file))) => {
            crate::shotgun_api::stored_file_response(&file_type, file).await
        }
        Ok(Ok(Reply::Pending(response))) => response,
        Ok(Err(ReadFailure::Rest(error))) => return error.render(content_type, head),
        Ok(Err(ReadFailure::Rendered(response))) => response,
        Ok(Err(ReadFailure::Server)) => error::server_error(content_type),
        Err(error) => {
            eprintln!("REST read task failed: {error}");
            error::server_error(content_type)
        }
    };
    if head {
        *response.body_mut() = axum::body::Body::empty();
    }
    response
}

/// The record route a request names: `/entity/{entity}/{id}[/...]`.
pub(super) struct RecordRequest {
    /// The entity path, response details, and called prefix.
    pub read: ReadRequest,
    /// The record ID digits exactly as sent, which links repeat.
    pub id: String,
    /// The URL query string.
    pub query: String,
}

impl RecordRequest {
    /// Return the record's path as called (`/api/v1.1/entity/assets/0012`).
    fn path(&self) -> String {
        format!(
            "{}/entity/{}/{}",
            self.read.prefix, self.read.segment, self.id
        )
    }
}

/// Return the 404 for a record that does not exist or that the options exclude.
///
/// Single-record and file-field reads use code 104; relationship reads use 103.
fn record_not_found(entity_type: &str, id: i64, code: i64) -> ReadFailure {
    RestError {
        status: StatusCode::NOT_FOUND,
        code,
        title: "Not Found".into(),
        source: Value::Null,
        detail: json!(format!("{entity_type}: {id} not found")),
        id: None,
        crud_error_uuid: false,
    }
    .into()
}

/// Return the 404 for a field the entity type does not have.
fn unknown_field(entity_type: &str, field: &str) -> ReadFailure {
    RestError {
        status: StatusCode::NOT_FOUND,
        code: 103,
        title: "Not Found".into(),
        source: Value::Null,
        detail: json!(format!("Field '{entity_type}.{field}' does not exist.")),
        id: None,
        crud_error_uuid: false,
    }
    .into()
}

/// Return an API-visible field's data type, or the unknown-field 404.
fn field_type(
    context: &OpContext,
    entity_type: &str,
    field: &str,
) -> Result<FieldType, ReadFailure> {
    let schema = context.schema.read().unwrap_or_else(|e| e.into_inner());
    schema
        .entities
        .get(entity_type)
        .and_then(|entity| entity.fields.get(field))
        .filter(|field| field.official_schema().is_some())
        .map(|field| field.data_type.clone())
        .ok_or_else(|| unknown_field(entity_type, field))
}

/// Return the engine read parameters for one record by ID.
fn record_read(
    context: &OpContext,
    entity_type: &str,
    params: &RecordParams,
    default_fields: DefaultFields,
) -> Value {
    let filters = json!({"logical_operator": "and", "conditions": [
        {"path": "id", "relation": "is", "values": [params.id]},
    ]});
    let schema = context.schema.read().unwrap_or_else(|e| e.into_inner());
    engine_read_params(&schema, entity_type, &params.read, filters, default_fields)
}

/// Read one record's returned fields with expanded file URLs, if it exists.
fn read_row(
    context: &OpContext,
    read: &Value,
) -> Result<Option<serde_json::Map<String, Value>>, ReadFailure> {
    let mut result = crate::shotgun_api::op_rest_read(context, Some(read))?;
    Ok(match result.get_mut("entities").map(Value::take) {
        Some(Value::Array(rows)) => rows.into_iter().find_map(|row| match row {
            Value::Object(row) => Some(row),
            _ => None,
        }),
        _ => return Err(ReadFailure::Server),
    })
}

/// Answer `GET /entity/{entity}/{id}` with one record.
///
/// All fields are returned unless `fields` names some; `options` choose
/// active or retired records. The `self` link repeats the path as called,
/// with `fields` and `options`.
fn single_body(context: &OpContext, request: &RecordRequest) -> Result<Reply, ReadFailure> {
    let entity_type = entity_type(context, &request.read.segment)?;
    let params = validate_record(
        &parse_query(&request.query),
        &request.id,
        RecordRoute::Single,
    )?;
    let read = record_read(context, &entity_type, &params, DefaultFields::All);
    let mut records = read_records(context, request.read.prefix, &entity_type, &read)?;
    let Some(record) = std::mem::take(&mut records.data).into_iter().next() else {
        return Err(record_not_found(&entity_type, params.id, 104));
    };
    let path = request.path();
    let links = json!({"self": envelope::self_link(&path, &params.read)});
    Ok(records.body(record, links).into())
}

/// Answer `GET /entity/{entity}/{id}/relationships/{field}` with one link field's value.
///
/// The field must exist and be an entity or multi-entity field, checked
/// before the record. `fields` and `page` are ignored, while `options`
/// choose active or retired records and appear in the `self` link.
fn relationship_body(
    context: &OpContext,
    request: &RecordRequest,
    field: &str,
) -> Result<Reply, ReadFailure> {
    let entity_type = entity_type(context, &request.read.segment)?;
    let mut params = validate_record(
        &parse_query(&request.query),
        &request.id,
        RecordRoute::Relationship,
    )?;
    if !matches!(
        field_type(context, &entity_type, field)?,
        FieldType::Entity(_) | FieldType::MultiEntity(_)
    ) {
        return Err(RestError {
            status: StatusCode::BAD_REQUEST,
            code: 103,
            title: format!("Field '{field}' is not a relationship field"),
            source: json!({"related_field": [" is not an Entity or Multi Entity field."]}),
            detail: Value::Null,
            id: None,
            crud_error_uuid: false,
        }
        .into());
    }
    params.read.fields = Some(vec![field.to_owned()]);
    let read = record_read(context, &entity_type, &params, DefaultFields::None);
    params.read.fields = None;
    let Some(mut row) = read_row(context, &read)? else {
        return Err(record_not_found(&entity_type, params.id, 103));
    };
    let data = row.remove(field).unwrap_or(Value::Null);
    let path = format!("{}/relationships/{field}", request.path());
    Ok(json!({"data": data, "links": {"self": envelope::self_link(&path, &params.read)}}).into())
}

/// Answer `GET /entity/{entity}/{id}/{field}` for an image or url field.
///
/// Without `alt` the body is the field's value: an image URL, an attachment
/// hash, or null. `alt=original` and `alt=thumbnail` both stream the stored
/// bytes: images as `image/jpeg`, attachments with their stored content type.
/// The reference also serves an attachment's own bytes as its thumbnail;
/// for images it serves the uploaded original for `alt=original`, but
/// fake-sg keeps only the rendered JPEG, so both return that. A file without
/// stored bytes is `File not found`. An image whose thumbnail is pending has
/// only the placeholder picture, served as its thumbnail. Image downloads serve the record's own
/// upload even while a thumbnail query shows another record's image (a Task
/// without one serves its entity's upload), as the reference does. `options`
/// are ignored, so retired records are not found.
fn file_body(
    context: &OpContext,
    request: &RecordRequest,
    field: &str,
) -> Result<Reply, ReadFailure> {
    let entity_type = entity_type(context, &request.read.segment)?;
    let mut params = validate_record(&parse_query(&request.query), &request.id, RecordRoute::File)?;
    if !matches!(
        field_type(context, &entity_type, field)?,
        FieldType::Image(_) | FieldType::Url(_)
    ) {
        return Err(RestError {
            status: StatusCode::BAD_REQUEST,
            code: 103,
            title: format!("Field {entity_type}.{field} is not an image or attachment."),
            source: Value::Null,
            detail: Value::Null,
            id: None,
            crud_error_uuid: false,
        }
        .into());
    }
    params.read.fields = Some(vec![field.to_owned()]);
    let read = record_read(context, &entity_type, &params, DefaultFields::None);
    let file_not_found = || -> ReadFailure {
        RestError {
            status: StatusCode::NOT_FOUND,
            code: 104,
            title: "Not Found".into(),
            source: Value::Null,
            detail: json!("File not found"),
            id: None,
            crud_error_uuid: false,
        }
        .into()
    };
    match params.alt {
        None => {
            let Some(mut row) = read_row(context, &read)? else {
                return Err(record_not_found(&entity_type, params.id, 104));
            };
            let data = row.remove(field).unwrap_or(Value::Null);
            let path = format!("{}/{field}", request.path());
            Ok(json!({"data": data, "links": {"self": path}}).into())
        }
        Some(alt) => {
            // The unexpanded value names the stored file. Downloads serve the
            // record's own upload, not an image its thumbnail query shows.
            let mut read = read;
            if let Some(read) = read.as_object_mut() {
                read.insert("_fake_sg_image_view".into(), json!("download"));
            }
            let mut result = crate::shotgun_api::op_read(context, Some(&read))?;
            let Some(mut row) = result
                .get_mut("entities")
                .and_then(|rows| rows.as_array_mut())
                .and_then(|rows| rows.pop())
            else {
                return Err(record_not_found(&entity_type, params.id, 104));
            };
            let value = row.get_mut(field).map(Value::take).unwrap_or(Value::Null);
            let reference = match &value {
                Value::String(url) => Some(url.as_str()),
                Value::Object(link) => link.get("url").and_then(Value::as_str),
                _ => None,
            };
            if let Some(response) = reference.and_then(|reference| {
                crate::shotgun_api::pending_download(reference, alt == FileAlt::Original)
            }) {
                return Ok(Reply::Pending(response));
            }
            match reference {
                Some(reference) => match crate::shotgun_api::op_stored_file(context, reference)? {
                    Some((content_type, file)) => Ok(Reply::File(content_type, file)),
                    None => Err(file_not_found()),
                },
                None => Err(file_not_found()),
            }
        }
    }
}

/// Handle `GET` and `HEAD` on `/entity/{entity}/{id}`.
pub(super) async fn single(context: OpContext, request: RecordRequest) -> Response {
    let read = request.read.clone();
    respond(read, move |_| single_body(&context, &request)).await
}

/// Handle `GET` and `HEAD` on `/entity/{entity}/{id}/relationships/{field}`.
pub(super) async fn relationship(
    context: OpContext,
    request: RecordRequest,
    field: String,
) -> Response {
    let read = request.read.clone();
    respond(read, move |_| relationship_body(&context, &request, &field)).await
}

/// Handle `GET` and `HEAD` on `/entity/{entity}/{id}/{field}` for image and url fields.
pub(super) async fn file_field(
    context: OpContext,
    request: RecordRequest,
    field: String,
) -> Response {
    let read = request.read.clone();
    respond(read, move |_| file_body(&context, &request, &field)).await
}

/// Handle `POST /entity/{entity}/_search`.
///
/// `media` is the filter shape the Content-Type selects, or the reference's
/// 415 for other types, which is reported only after the entity path and
/// parameters pass their checks.
pub(super) async fn search(
    context: OpContext,
    request: ReadRequest,
    query: String,
    body: axum::body::Bytes,
    media: Result<FilterMedia, Response>,
) -> Response {
    respond(request, move |request| {
        search_body(&context, request, &query, &body, media).map(Reply::from)
    })
    .await
}

/// Handle `GET` and `HEAD` on `/entity/{entity}`.
pub(super) async fn list(context: OpContext, request: ReadRequest, query: String) -> Response {
    respond(request, move |request| {
        list_body(&context, request, &query).map(Reply::from)
    })
    .await
}

/// Which fields a read returns when the client sends no `fields` parameter.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum DefaultFields {
    /// List and `_search` reads return only `type`, `id`, and links.
    None,
    /// A single-record read returns every field.
    All,
}

/// Return every API-visible field of an entity type, as `fields=*` requests.
///
/// Fields come in the source's schema order. Only fields with official
/// metadata are listed, which leaves out the internal Connection fields
/// fake-sg infers for hidden relationships.
pub(super) fn all_fields<'a>(schema: &'a Schema, entity_type: &str) -> Vec<&'a str> {
    let Some(entity) = schema.entities.get(entity_type) else {
        return Vec::new();
    };
    schema
        .ordered_fields(entity_type)
        .into_iter()
        .filter(|name| entity.fields[*name].official_schema().is_some())
        .collect()
}

/// Return the engine filters for a list read's simple `filter[...]` parameters.
///
/// Values are passed as the strings the client sent, never pre-converted, so
/// the engine coerces them exactly as the reference does and reports the
/// same faults for values it cannot use: `abc` for a number field gives
/// `Invalid data for 'number' data type`, an empty value gives `'is'
/// 'relation' expects a 1-element array`, and a link field gets the
/// reference's `expected [Hash, ...] but got String` text. Reads without
/// filters match every record.
pub(super) fn list_filters(params: &ReadParams) -> Result<Value, Box<RestError>> {
    match &params.filter {
        Some(filter) => simple_filters(filter),
        None => Ok(json!([])),
    }
}

/// Build the shared engine's `read` parameters for a REST read.
///
/// `fields` becomes `return_fields`, with each `*` expanded to every field;
/// without `fields`, `default_fields` decides between no fields and all of
/// them. `sort` becomes `sorts` (`-` for descending), `page` becomes
/// `paging` (500 records on page 1 by default), and `options` become
/// `return_only`, `include_archived_projects`, and `local_timezone_offset`. `filters` is already in
/// the engine's filter format.
pub(super) fn engine_read_params(
    schema: &Schema,
    entity_type: &str,
    params: &ReadParams,
    filters: Value,
    default_fields: DefaultFields,
) -> Value {
    let return_fields: Vec<&str> = match (&params.fields, default_fields) {
        (Some(fields), _) => fields
            .iter()
            .flat_map(|field| {
                if field == "*" {
                    all_fields(schema, entity_type)
                } else {
                    vec![field.as_str()]
                }
            })
            .collect(),
        (None, DefaultFields::None) => Vec::new(),
        (None, DefaultFields::All) => all_fields(schema, entity_type),
    };
    let sorts: Vec<Value> = params
        .sort
        .iter()
        .flatten()
        .map(|key| {
            json!({
                "field_name": key.field,
                "direction": if key.descending { "desc" } else { "asc" },
            })
        })
        .collect();
    let mut read = json!({
        "type": entity_type,
        "filters": filters,
        "return_fields": return_fields,
        "sorts": sorts,
        "paging": {
            "entities_per_page": params.page_size.unwrap_or(DEFAULT_PAGE_SIZE),
            "current_page": params.page_number.unwrap_or(1),
        },
        "return_only": params.return_only.as_deref().unwrap_or("active"),
    });
    if let Some(include) = params.include_archived_projects {
        read["include_archived_projects"] = json!(include);
    }
    if let Some(offset) = params.local_timezone_offset {
        read["local_timezone_offset"] = json!(offset);
    }
    read
}

#[cfg(test)]
mod tests {
    //! Check the translation of REST read parameters into engine parameters.

    use super::*;
    use crate::{
        rest_api::params::SortKey,
        schema::{Entity, Field, FieldStorage, FieldType, Metadata},
    };

    /// Build a schema with official fields and one internal inferred field.
    fn schema() -> Schema {
        let field = |official: bool| Field {
            display_column_id: None,
            data_type: FieldType::new(
                "text",
                Metadata {
                    official: official.then(|| json!({})),
                    ..Metadata::default()
                },
            )
            .unwrap(),
            display_name: None,
            description: None,
            storage: FieldStorage::None,
        };
        let mut entity = Entity::default();
        entity.fields.insert("code".into(), field(true));
        entity.fields.insert("description".into(), field(true));
        entity
            .fields
            .insert("_fake_sg_links_connections".into(), field(false));
        let mut schema = Schema::default();
        schema.entities.insert("Asset".into(), entity);
        schema
    }

    /// Default to no fields for lists, all fields for single records, and expand `*`.
    #[test]
    fn fields_follow_read_defaults() {
        let schema = schema();
        let params = ReadParams::default();
        let filters = json!([]);
        assert_eq!(
            engine_read_params(
                &schema,
                "Asset",
                &params,
                filters.clone(),
                DefaultFields::None
            )["return_fields"],
            json!([])
        );
        assert_eq!(
            engine_read_params(
                &schema,
                "Asset",
                &params,
                filters.clone(),
                DefaultFields::All
            )["return_fields"],
            json!(["code", "description"])
        );
        let params = ReadParams {
            fields: Some(vec!["id".into(), "*".into(), "project.Project.name".into()]),
            ..ReadParams::default()
        };
        assert_eq!(
            engine_read_params(&schema, "Asset", &params, filters, DefaultFields::All)["return_fields"],
            json!(["id", "code", "description", "project.Project.name"])
        );
    }

    /// Keep simple filter values as strings for engine coercion.
    #[test]
    fn list_filters_keep_strings() {
        assert_eq!(list_filters(&ReadParams::default()).unwrap(), json!([]));
        let Value::Object(filter) = json!({"sg_fake_sg_number": "abc", "project": "1238"}) else {
            unreachable!();
        };
        let params = ReadParams {
            filter: Some(filter),
            ..ReadParams::default()
        };
        assert_eq!(
            list_filters(&params).unwrap(),
            json!({"logical_operator": "and", "conditions": [
                {"path": "sg_fake_sg_number", "relation": "is", "values": ["abc"]},
                {"path": "project", "relation": "is", "values": ["1238"]},
            ]})
        );
    }

    /// Map sorting, paging, and options with the reference defaults.
    #[test]
    fn sort_page_and_options_map_to_engine_names() {
        let schema = schema();
        let defaults = engine_read_params(
            &schema,
            "Asset",
            &ReadParams::default(),
            json!([]),
            DefaultFields::None,
        );
        assert_eq!(
            defaults,
            json!({
                "type": "Asset",
                "filters": [],
                "return_fields": [],
                "sorts": [],
                "paging": {"entities_per_page": 500, "current_page": 1},
                "return_only": "active",
            })
        );
        let params = ReadParams {
            sort: Some(vec![
                SortKey {
                    field: "code".into(),
                    descending: true,
                },
                SortKey {
                    field: "id".into(),
                    descending: false,
                },
            ]),
            page_size: Some(5),
            page_number: Some(3),
            return_only: Some("retired".into()),
            include_archived_projects: Some(false),
            ..ReadParams::default()
        };
        let read = engine_read_params(&schema, "Asset", &params, json!([]), DefaultFields::None);
        assert_eq!(
            read["sorts"],
            json!([
                {"field_name": "code", "direction": "desc"},
                {"field_name": "id", "direction": "asc"},
            ])
        );
        assert_eq!(
            read["paging"],
            json!({"entities_per_page": 5, "current_page": 3})
        );
        assert_eq!(read["return_only"], "retired");
        assert_eq!(read["include_archived_projects"], false);
    }
}
