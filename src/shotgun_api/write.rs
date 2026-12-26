//! Apply Shotgun mutations atomically to the cloned SQLite database.

use std::{borrow::Cow, collections::BTreeSet, time::Duration};

use rusqlite::{
    Connection, OptionalExtension, Transaction, TransactionBehavior, params_from_iter,
    types::Value as SqlValue,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::event_log::{Change, HeldEvent, Stage};
use super::{
    identity::{Claim, SignedIn},
    read::ReadError,
};
use crate::{
    database::Database,
    preferences::SitePreferences,
    schema::{self, FieldType, Schema},
};

mod booking;
mod links;
mod page;
mod phase;
mod reading;
mod rest_values;
mod retire;
mod stamps;
mod task_schedule;
mod task_template;
mod upload;
mod values;

use booking::{
    apply_booking_date_updates, booking_date_values, booking_user_project, contract_values,
    sync_booking_user_project, validate_booking_create, validate_contract_write,
};
use links::update_multi;
pub(super) use links::{is_reverse_link, read_multi_links};
pub(super) use retire::mark_retired;
use retire::retire;
pub(super) use stamps::numbered_name;
use upload::reject_uploaded_urls;
pub(super) use upload::{THUMBNAIL_PENDING, share_thumbnail};
pub(crate) use upload::{upload, upload_thumbnail};

/// Which transport's value rules a mutation follows.
///
/// REST converts values that JSON-RPC refuses; see [`rest_values`]. It also sets
/// a Task's schedule fields in the order the request lists them, where JSON-RPC
/// sets them last and in an order of its own.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ValueRules {
    /// A JSON-RPC request.
    Rpc,
    /// A REST request that writes one record.
    Rest,
    /// A request in a REST batch.
    RestBatch,
}
use values::{
    color_value, datetime_value, entity_type_value, footage_value, invalid_choice, jsonb_value,
    normalized_text, password_value, rest_create_class, scalar_class, scalar_value,
    script_key_value, serializable_value, validate_integer_storage_range, validate_no_null_byte,
    validate_scalar_input, validate_status_code, validate_text_length_limit, varchar_length_fault,
    web_url_value,
};
pub(super) use values::{json_integer, ruby_class};

/// Return a client-facing fault rather than an internal SQLite failure.
fn fault(message: impl Into<String>) -> ReadError {
    ReadError::Fault(message.into())
}

/// Render the reference CRUD error for an empty identifier on create or update.
///
/// A Step's `short_name` is checked the same way but named in the message.
fn empty_identifier_fault(creating: bool, name: &str, field: &str) -> ReadError {
    let (method, code, target) = if creating {
        ("create", 6, name.to_owned())
    } else {
        ("update", 5, format!("{name}.{field}"))
    };
    let described = if field == "short_name" {
        field
    } else {
        "identifier"
    };
    let title = format!(
        "{} failed for [{target}]: Cannot set {described} field to empty. ({name})",
        if creating { "Create" } else { "Update" }
    );
    if creating && name == "Department" {
        super::fault::crud_failure_with_uuid(method, code, title)
    } else {
        super::fault::crud_failure(method, code, title)
    }
}

/// Match dynamic decimal storage overflow faults on create and update.
fn decimal_overflow_fault(creating: bool, name: &str, field: &str) -> ReadError {
    if creating {
        let title = format!(
            "Create failed for [{name}]: PG::NumericValueOutOfRange: ERROR:  numeric field overflow\n"
        );
        if name == "Asset" {
            super::fault::crud_failure_with_uuid("create", 6, title)
        } else {
            super::fault::crud_failure("create", 6, title)
        }
    } else {
        super::fault::crud_failure(
            "update",
            5,
            format!("Update failed for [{name}.{field}]: Invalid statement."),
        )
    }
}

/// Report whether a field can only be set when its record is created.
///
/// `Note.meta` is create-only on the source even though its metadata only
/// says it isn't editable.
fn is_create_only(entity: &str, field_name: &str, field: &schema::Field) -> bool {
    field
        .javascript_schema()
        .and_then(|schema| schema.get("create_only"))
        .and_then(Value::as_bool)
        == Some(true)
        || (entity, field_name) == ("Note", "meta")
}

/// Report whether Shotgun refuses an API write to a field as read only.
///
/// Fields whose stored official schema says `editable: false` are read only,
/// except create-only fields while creating. Clones store whether anyone could
/// edit a field (see `schema::inherently_editable`), so a field only the
/// caller's role keeps them from editing faults through permission checks.
pub(crate) fn rejects_as_read_only(
    entity: &str,
    field_name: &str,
    field: &schema::Field,
    creating: bool,
) -> bool {
    !(creating && is_create_only(entity, field_name, field))
        && field
            .official_schema()
            .and_then(|schema| schema.get("editable"))
            .and_then(|editable| editable.get("value"))
            .and_then(Value::as_bool)
            == Some(false)
}

/// Report a project-scoped record whose project is being cleared.
fn missing_update_project_fault(name: &str) -> ReadError {
    super::fault::crud_failure(
        "update",
        31,
        format!("Update failed for [{name}.project]. Project entities must belong to a project."),
    )
}

/// Report an unknown mutation field in both observed transport formats.
fn unknown_field_fault(method: &str, name: &str, field_name: &str, entry: &Value) -> ReadError {
    ReadError::Structured(Box::new(super::fault::Fault {
        code: 104,
        omit_rpc_code: false,
        message: format!(
            "API {method}() {name}.{field_name} doesn't exist:\n{}",
            super::read::ruby_value(entry)
        ),
        summary: Some(format!("API {method}() {name}.{field_name} doesn't exist.")),
        field: None,
        detail: None,
        kind: super::fault::FaultKind::Validation,
    }))
}

/// Preserve field editability faults in both RPC and REST formats.
fn readonly_field_fault(
    method: &str,
    name: &str,
    field_name: &str,
    reason: &str,
    entry: &Value,
) -> ReadError {
    let title = format!("API {method}() {name}.{field_name} {reason}");
    ReadError::Structured(Box::new(super::fault::Fault {
        code: 104,
        omit_rpc_code: false,
        message: format!("{title}:\n{}", super::read::ruby_value(entry)),
        summary: Some(format!("{title}.")),
        field: None,
        detail: None,
        kind: super::fault::FaultKind::Validation,
    }))
}

/// Keep the RPC field list and REST data hash in missing-project faults.
fn missing_project_fault(rendered: &str, fields: &[Value]) -> ReadError {
    let data = fields
        .iter()
        .map(|entry| {
            (
                entry["field_name"]
                    .as_str()
                    .expect("validated mutation field name")
                    .to_owned(),
                entry["value"].clone(),
            )
        })
        .collect::<serde_json::Map<_, _>>();
    let prefix = "API create() missing 'project' attribute:";
    ReadError::Structured(Box::new(super::fault::Fault {
        code: 104,
        omit_rpc_code: false,
        message: format!("{prefix}\n{rendered}"),
        summary: Some(format!(
            "{prefix} {}",
            super::ruby::inspect(&Value::Object(data))
        )),
        field: None,
        detail: None,
        kind: super::fault::FaultKind::Validation,
    }))
}

/// Report a missing mutation target with its RPC message and REST detail.
fn missing_record_fault(method: &str, name: &str, id: i64) -> ReadError {
    let detail = format!("Entity of type [{name}] with id={id} does not exist.");
    ReadError::Structured(Box::new(super::fault::Fault {
        code: 104,
        omit_rpc_code: false,
        message: format!("API {method}() CRUD ERROR #3: {detail}"),
        summary: Some("Not Found".into()),
        field: None,
        detail: Some(detail),
        kind: super::fault::FaultKind::NotFound,
    }))
}

/// Match the source fault for an entity reference that is not a legal live target.
fn illegal_link(owner: &str, field_name: &str) -> ReadError {
    super::fault::crud_failure(
        "update",
        5,
        format!("Update failed for [{owner}.{field_name}]: Value is not legal."),
    )
}

/// Ruby classes the source accepts for single-entity field values.
pub(super) const ENTITY_VALUE_CLASSES: [&str; 5] = [
    "Hash",
    "ActiveSupport::HashWithIndifferentAccess",
    "ActionDispatch::Http::Parameters",
    "ActionDispatch::Http::ParamsHashWithIndifferentAccess",
    "NilClass",
];

/// Check whether a request names an API-visible entity type.
pub(super) fn is_api_entity(schema: &Schema, name: &str) -> bool {
    schema
        .entities
        .get(name)
        .is_some_and(|entity| entity.official_schema.is_some())
}

/// Render the source's sorted list of valid entity types for type faults.
pub(super) fn valid_entity_types(schema: &Schema) -> String {
    let mut names = schema
        .entities
        .iter()
        .filter(|(_, entity)| entity.official_schema.is_some())
        .map(|(name, _)| name.as_str())
        .collect::<Vec<_>>();
    names.sort_unstable();
    super::ruby::pretty_strings(names)
}

/// Resolve the entity type named by a mutation request, or return the source fault.
fn request_entity<'a>(
    schema: &'a Schema,
    prefs: &SitePreferences,
    method: &str,
    params: &Value,
) -> Result<(&'a str, &'a schema::Entity), ReadError> {
    params
        .get("type")
        .and_then(Value::as_str)
        .filter(|name| prefs.is_entity_enabled(name))
        .and_then(|name| schema.entities.get_key_value(name))
        .filter(|(_, entity)| entity.official_schema.is_some())
        .map(|(name, entity)| (name.as_str(), entity))
        .ok_or_else(|| {
            let valid: Vec<Value> = schema
                .entities
                .iter()
                .filter(|(etype, entity)| {
                    entity.official_schema.is_some() && prefs.is_entity_enabled(etype)
                })
                .map(|(etype, _)| Value::String(etype.clone()))
                .collect();
            fault(format!(
                "API {method}() invalid/missing string entity 'type':\n{}\nValid entity types:\n{}",
                super::read::ruby_value(params),
                super::read::ruby_value(&Value::Array(valid))
            ))
        })
}

/// Read the integer record ID of a mutation request, or return the source fault.
fn request_id(method: &str, params: &Value) -> Result<i64, ReadError> {
    params
        .get("id")
        .filter(|id| json_integer(id))
        .and_then(Value::as_i64)
        .ok_or_else(|| {
            fault(format!(
                "API {method}() invalid/missing integer entity 'id':\n{}",
                super::read::ruby_value(params)
            ))
        })
}

/// Validate the shape of one entity hash and return its type and ID.
pub(super) fn entity_hash<'a>(
    schema: &Schema,
    method: &str,
    value: &'a Value,
) -> Result<(&'a str, i64), ReadError> {
    let Value::Object(object) = value else {
        return Err(super::fault::invalid_entity_hash(method, "", value));
    };
    let kind = object
        .get("type")
        .and_then(Value::as_str)
        .filter(|kind| is_api_entity(schema, kind))
        .ok_or_else(|| {
            super::fault::invalid_entity_hash_type(method, value, &valid_entity_types(schema))
        })?;
    let id = object
        .get("id")
        .filter(|id| json_integer(id))
        .and_then(Value::as_i64)
        .ok_or_else(|| super::fault::invalid_entity_hash(method, " integer 'id'", value))?;
    Ok((kind, id))
}

/// Run the source's request validation pass over every field before any CRUD checks.
///
/// The source reports unknown fields, read-only fields, update-mode keys, value
/// classes, and malformed entity hashes in field order before it looks up the
/// record or validates values against stored data. `rules` adds the REST
/// value checks in the same order.
fn validate_fields(
    schema: &Schema,
    method: &str,
    name: &str,
    entity: &schema::Entity,
    fields: &[Value],
    rules: ValueRules,
) -> Result<(), ReadError> {
    let creating = method == "create";
    for entry in fields {
        let field_name = entry
            .get("field_name")
            .and_then(Value::as_str)
            .ok_or_else(|| fault("Mutation field name must be a string"))?;
        let value = entry
            .get("value")
            .ok_or_else(|| fault("Mutation field value is missing"))?;
        let field = entity
            .fields
            .get(field_name)
            .ok_or_else(|| unknown_field_fault(method, name, field_name, entry))?;
        if is_create_only(name, field_name, field) && !creating {
            return Err(readonly_field_fault(
                "update",
                name,
                field_name,
                "is editable on create only",
                entry,
            ));
        }
        if rejects_as_read_only(name, field_name, field, creating) {
            return Err(readonly_field_fault(
                method,
                name,
                field_name,
                "is read only",
                entry,
            ));
        }
        if let Some(mode) = entry.get("multi_entity_update_mode") {
            if !matches!(field.data_type, FieldType::MultiEntity(_)) {
                return Err(fault(format!(
                    "API {method}() unrecognized 'multi_entity_update_mode' key:\n{}",
                    super::read::ruby_value(entry)
                )));
            }
            if !mode
                .as_str()
                .is_some_and(|mode| matches!(mode, "set" | "add" | "remove"))
            {
                return Err(fault(format!(
                    "API {method}() invalid/missing string 'multi_entity_update_mode':\n{}",
                    super::read::ruby_value(entry)
                )));
            }
        }
        if rules == ValueRules::Rest {
            rest_values::check(method, field_name, &field.data_type, value)?;
        }
        match &field.data_type {
            FieldType::MultiEntity(_) => {
                let links = value.as_array().ok_or_else(|| {
                    super::fault::invalid_field_type(
                        method,
                        name,
                        field_name,
                        "[Array]",
                        if method == "update" {
                            "[Array, Hash]"
                        } else {
                            "[Array]"
                        },
                        value,
                    )
                })?;
                for link in links {
                    entity_hash(schema, method, link)?;
                }
            }
            FieldType::Entity(_) if !value.is_null() => {
                if !value.is_object() {
                    let classes = super::ruby::pretty_names(&ENTITY_VALUE_CLASSES);
                    return Err(super::fault::invalid_field_type(
                        method, name, field_name, &classes, &classes, value,
                    ));
                }
                entity_hash(schema, method, value)?;
            }
            FieldType::Image(_) if !value.is_null() => {
                if !value.is_object() {
                    let classes = super::ruby::pretty_names(&ENTITY_VALUE_CLASSES);
                    return Err(super::fault::invalid_field_type(
                        method, name, field_name, &classes, &classes, value,
                    ));
                }
                entity_hash(schema, method, value)?;
                return Err(fault(format!(
                    "API {method}(): Write access of the 'image' data type ({name}.{field_name}) not yet supported in API"
                )));
            }
            FieldType::Checkbox(_) if !value.is_boolean() => {
                return Err(super::fault::invalid_field_type(
                    method,
                    name,
                    field_name,
                    "[FalseClass, TrueClass]",
                    "[String, FalseClass, TrueClass]",
                    value,
                ));
            }
            kind => {
                scalar_class(method, name, field_name, kind, value)?;
                if creating && rules == ValueRules::Rest {
                    rest_create_class(name, field_name, kind, value)?;
                }
            }
        }
    }
    Ok(())
}

/// Describe why a well-formed link target has the wrong entity type for its field.
///
/// Polymorphic fields accept any existing entity. Single-type fields report the
/// expected type unless the source skips the check for that field, and
/// Connection-backed multi-entity fields report the rejected type instead.
fn link_type_error(
    method: &str,
    owner: &str,
    field_name: &str,
    field: &schema::Field,
    kind: &str,
    enforce_polymorphic: bool,
) -> Result<Option<String>, ReadError> {
    // Only updates check that Note recipients are users or groups.
    if method == "update"
        && owner == "Note"
        && matches!(field_name, "addressings_to" | "addressings_cc")
        && !matches!(kind, "HumanUser" | "Group" | "ClientUser" | "ApiUser")
    {
        return Ok(Some(format!(
            "undefined method 'can_see_all?' for an instance of {kind}"
        )));
    }
    let (allowed, inverse, single) = match &field.data_type {
        FieldType::Entity(metadata) => (
            metadata.allowed_types()?,
            metadata.javascript_inverse_associations()?,
            true,
        ),
        FieldType::MultiEntity(metadata) => (
            metadata.allowed_types()?,
            metadata.javascript_inverse_associations()?,
            false,
        ),
        _ => return Ok(None),
    };
    let Some(allowed) = allowed else {
        return Ok(None);
    };
    let [expected] = allowed.as_slice() else {
        if !single && enforce_polymorphic && !allowed.contains(&kind) {
            return Ok(Some(format!("Invalid entity type: {kind}")));
        }
        return Ok(None);
    };
    if *expected == kind {
        return Ok(None);
    }
    let javascript = field.javascript_schema();
    let has_inverse = inverse.is_some_and(|inverse| !inverse.is_empty());
    if single {
        if *expected == "LocalStorage" {
            return Ok(Some("Value is not legal.".to_owned()));
        }
        let system_owned = javascript
            .and_then(|schema| schema.get("field_type"))
            .and_then(Value::as_str)
            == Some("system_owned");
        if system_owned && has_inverse {
            return Ok(None);
        }
        return Ok(Some(format!("{expected} expected, got {kind}")));
    }
    let through_join = javascript
        .and_then(|schema| schema.get("through_join_entity_type"))
        .is_some();
    Ok(Some(if has_inverse && !through_join {
        format!("{expected} expected, got {kind}")
    } else {
        format!("Invalid entity type: {kind}")
    }))
}

/// Give an unnamed Attachment the name of its file.
///
/// After every write the source fills an empty `display_name` from the stored
/// `original_fname`, or else from the name of the stored `this_file` value (an
/// unnamed local file's path within its storage),
/// and displays the Attachment by that name.
fn fill_attachment_display_name(
    entity: &schema::Entity,
    transaction: &Transaction<'_>,
    id: i64,
) -> Result<(), ReadError> {
    let column = |name| {
        entity
            .fields
            .get(name)
            .and_then(|field| field.storage.scalar_column())
    };
    let (Some(display_name), Some(display)) =
        (column("display_name"), column("cached_display_name"))
    else {
        return Ok(());
    };
    let stored = |name| -> Result<Option<String>, ReadError> {
        let Some(column) = column(name) else {
            return Ok(None);
        };
        Ok(transaction.query_row(
            &format!(
                "SELECT {} FROM \"Attachment\" WHERE id = ?1",
                schema::quote(column)
            ),
            [id],
            |row| row.get(0),
        )?)
    };
    if stored("display_name")?.is_some() {
        return Ok(());
    }
    let file_name = stored("this_file")?
        .and_then(|file| serde_json::from_str::<Value>(&file).ok())
        .and_then(|file| super::url::link_name(&file).map(str::to_owned));
    let candidate = stored("original_fname")?
        .or(file_name)
        .filter(|name| normalized_text(name).is_some());
    let Some(candidate) = candidate else {
        return Ok(());
    };
    transaction.execute(
        &format!(
            "UPDATE \"Attachment\" SET {0} = ?1, {1} = ?1 WHERE id = ?2 AND {0} IS NULL",
            schema::quote(display_name),
            schema::quote(display)
        ),
        (candidate, id),
    )?;
    Ok(())
}

/// Check whether a record is currently retired.
pub(super) fn is_retired(
    transaction: &Transaction<'_>,
    name: &str,
    id: i64,
) -> Result<bool, ReadError> {
    let table: bool = transaction.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='_fake_sg_retired_entities')",
        [],
        |row| row.get(0),
    )?;
    Ok(table
        && transaction.query_row(
            "SELECT EXISTS(SELECT 1 FROM _fake_sg_retired_entities WHERE entity_type = ?1 AND entity_id = ?2)",
            (name, id),
            |row| row.get(0),
        )?)
}

/// Require both endpoints of a directly created Connection entity, like the source.
///
/// An entity is a Connection when some multi-entity field stores its links
/// through it. Its two endpoint columns come from that field's route.
fn validate_connection_links(
    schema: &Schema,
    transaction: &Transaction<'_>,
    name: &str,
    id: i64,
) -> Result<(), ReadError> {
    for (owner, entity) in &schema.entities {
        for (field_name, field) in &entity.fields {
            if !matches!(field.data_type, FieldType::MultiEntity(_)) {
                continue;
            }
            let joins_here = [field.javascript_schema(), field.inferred_schema()]
                .into_iter()
                .flatten()
                .any(|metadata| {
                    metadata
                        .get("through_join_entity_type")
                        .and_then(Value::as_str)
                        == Some(name)
                });
            if !joins_here {
                continue;
            }
            let Ok(route) = super::read::multi_route(schema, owner, field_name, field) else {
                continue;
            };
            if route.join != name || route.reverse_columns.is_some() {
                continue;
            }
            let complete: bool = transaction.query_row(
                &format!(
                    "SELECT {} IS NOT NULL AND {} IS NOT NULL FROM {} WHERE id = ?1",
                    schema::quote(route.source_id),
                    schema::quote(route.target_id),
                    schema::quote(name)
                ),
                [id],
                |row| row.get(0),
            )?;
            if !complete {
                let title = format!(
                    "Create failed for entity type [{name}]: Connection entity must have valid entities on both links."
                );
                return Err(if name == "TaskDependency" {
                    super::fault::crud_failure_with_uuid("create", 10, title)
                } else {
                    super::fault::crud_failure("create", 10, title)
                });
            }
            return Ok(());
        }
    }
    Ok(())
}

/// Enforce the source's publish status values and one-way transitions.
///
/// A status may stay the same or move from `pending_publication` to
/// `published`. New records start as `published` but may be created as
/// `draft` or `pending_publication`.
fn validate_publish_status(
    transaction: &Transaction<'_>,
    creating: bool,
    name: &str,
    column: &str,
    id: i64,
    value: &Value,
) -> Result<(), ReadError> {
    const STATUSES: [&str; 3] = ["draft", "pending_publication", "published"];
    let requested = value.as_str().and_then(normalized_text).unwrap_or_default();
    let invalid = !requested.is_empty() && !STATUSES.contains(&requested);
    let invalid_message = format!(
        "Publish status publish_status '{requested}' is invalid, accepted values are: draft, pending_publication, published."
    );
    if creating {
        let failure = if invalid {
            Some((
                2,
                format!("Create failed for [{name}]: Validation failed: {invalid_message}"),
            ))
        } else if requested.is_empty() {
            Some((
                6,
                format!(
                    "Create failed for [{name}]: Validation failed: Publish status can't go from published to "
                ),
            ))
        } else {
            None
        };
        return match failure {
            Some((number, title)) if name == "Note" => Err(super::fault::crud_failure_with_uuid(
                "create", number, title,
            )),
            Some((number, title)) => Err(super::fault::crud_failure("create", number, title)),
            None => Ok(()),
        };
    }
    let current: Option<String> = transaction.query_row(
        &format!(
            "SELECT {} FROM {} WHERE id = ?1",
            schema::quote(column),
            schema::quote(name)
        ),
        [id],
        |row| row.get(0),
    )?;
    let current = current.unwrap_or_default();
    let allowed =
        requested == current || current == "pending_publication" && requested == "published";
    if allowed && !invalid {
        return Ok(());
    }
    let mut message = String::new();
    if invalid {
        message.push_str(&invalid_message);
        message.push('\n');
    }
    message.push_str(&format!(
        "Publish status can't go from {current} to {requested}"
    ));
    Err(super::fault::crud_failure(
        "update",
        5,
        format!("Update failed for [{name}.publish_status]: {message}"),
    ))
}

/// Read whether a Playlist is locked and the code used in lock faults.
fn playlist_lock_state(
    entity: &schema::Entity,
    transaction: &Transaction<'_>,
    id: i64,
) -> Result<Option<(bool, String)>, ReadError> {
    let column = |name| {
        entity
            .fields
            .get(name)
            .and_then(|field| field.storage.scalar_column())
    };
    let (Some(locked), Some(code)) = (column("locked"), column("code")) else {
        return Ok(None);
    };
    let (locked, code): (Option<bool>, Option<String>) = transaction.query_row(
        &format!(
            "SELECT {}, {} FROM \"Playlist\" WHERE id = ?1",
            schema::quote(locked),
            schema::quote(code)
        ),
        [id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    Ok(Some((locked == Some(true), code.unwrap_or_default())))
}

/// Quote list choices like the source, which renders an empty list as `''`.
fn quoted_choices(choices: &[&str]) -> String {
    format!("'{}'", choices.join("', '"))
}

/// The fixed text the source returns for the `reply_content` of Notes, Tickets, and Deliveries.
const NOTE_REPLY_CONTENT: &str = "Warning: If you see this displayed in the UI, it means the widget is not respecting grid_column = false.";

/// Name a Note by its non-empty subject and content, joined with ` - `.
pub(super) fn note_name<'a>(parts: impl Iterator<Item = &'a str>) -> String {
    parts
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" - ")
}

/// Recompute a Note's display name from its subject and content like the source.
fn update_note_display_name(
    entity: &schema::Entity,
    transaction: &Transaction<'_>,
    id: i64,
) -> Result<(), ReadError> {
    let column = |name| {
        entity
            .fields
            .get(name)
            .and_then(|field| field.storage.scalar_column())
    };
    let Some(display) = column("cached_display_name") else {
        return Ok(());
    };
    let source = |name| column(name).map_or_else(|| "NULL".to_owned(), schema::quote);
    let (subject, content): (Option<String>, Option<String>) = transaction.query_row(
        &format!(
            "SELECT {}, {} FROM \"Note\" WHERE id = ?1",
            source("subject"),
            source("content")
        ),
        [id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    let name = note_name(
        [subject.as_deref(), content.as_deref()]
            .into_iter()
            .flatten(),
    );
    transaction.execute(
        &format!(
            "UPDATE \"Note\" SET {0} = ?1 WHERE id = ?2 AND {0} IS NOT ?1",
            schema::quote(display)
        ),
        (name, id),
    )?;
    Ok(())
}

/// All of a record's links in one field.
type Links = Vec<(String, i64)>;

/// Add the parent entities of newly linked Tasks to a Note's `note_links`.
///
/// The source keeps a Note attached to the Shot, Asset, or other entity of every
/// Task it is linked to. Removing Tasks leaves existing links in place, and so
/// does a Task that was already linked. Returns the links before and after
/// with the events of the new connections, or `None` when nothing was added.
fn link_note_task_parents(
    schema: &Schema,
    transaction: &Transaction<'_>,
    note_id: i64,
    tasks: &[(String, i64)],
    method: &str,
) -> Result<Option<(Links, Links, Vec<HeldEvent>)>, ReadError> {
    let (Some(note), Some(task)) = (schema.entities.get("Note"), schema.entities.get("Task"))
    else {
        return Ok(None);
    };
    let (Some(links), Some((kind_column, id_column))) = (
        note.fields.get("note_links"),
        task.fields
            .get("entity")
            .and_then(|field| field.storage.entity_columns()),
    ) else {
        return Ok(None);
    };
    let mut parents = Vec::new();
    for (_, task_id) in tasks {
        let parent: Option<(Option<String>, Option<i64>)> = transaction
            .query_row(
                &format!(
                    "SELECT {}, {} FROM \"Task\" WHERE id = ?1",
                    schema::quote(kind_column),
                    schema::quote(id_column)
                ),
                [task_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        let Some((Some(kind), Some(parent_id))) = parent else {
            continue;
        };
        let retired: bool = transaction.query_row(
            "SELECT EXISTS(SELECT 1 FROM _fake_sg_retired_entities WHERE entity_type = ?1 AND entity_id = ?2)",
            (&kind, parent_id),
            |row| row.get(0),
        )?;
        if !retired {
            parents.push(json!({"type": kind, "id": parent_id}));
        }
    }
    if parents.is_empty() {
        return Ok(None);
    }
    let entry = json!({
        "field_name": "note_links", "value": parents, "multi_entity_update_mode": "add",
    });
    let prefs = SitePreferences::default();
    let stored = || -> Result<Links, ReadError> {
        Ok(
            read_multi_links(schema, transaction, "Note", note_id, "note_links")?
                .unwrap_or_default(),
        )
    };
    let before = stored()?;
    let (added, events) = super::event_log::hold(|| {
        update_multi(
            schema,
            transaction,
            "Note",
            note_id,
            links,
            &entry,
            method,
            &prefs,
            None,
            None,
        )
    })?;
    Ok(if added {
        Some((before, stored()?, events))
    } else {
        None
    })
}

/// Rewrite returned entity links in the `name`, `type`, `id` layout of update results.
///
/// Update responses list link keys in a different order than reads and omit the
/// extra `template_task_id` key that reads include for connected Tasks.
fn reorder_update_links(value: &mut Value) {
    match value {
        Value::Array(values) => values.iter_mut().for_each(reorder_update_links),
        Value::Object(object)
            if object.len() >= 3
                && object.contains_key("type")
                && object.contains_key("id")
                && object.contains_key("name") =>
        {
            let mut link = serde_json::Map::new();
            for key in ["name", "type", "id"] {
                if let Some(item) = object.remove(key) {
                    link.insert(key.to_owned(), item);
                }
            }
            object.remove("template_task_id");
            link.append(object);
            *object = link;
        }
        _ => {}
    }
}

/// Replace empty text written to a date field with null, as the source does.
fn clear_empty_dates(schema: &Schema, mut params: Value) -> Value {
    let entity = params
        .get("type")
        .and_then(Value::as_str)
        .and_then(|name| schema.entities.get(name));
    let fields = params.get("fields").and_then(Value::as_array);
    let (Some(entity), Some(fields)) = (entity, fields) else {
        return params;
    };
    let empty: Vec<usize> = fields
        .iter()
        .enumerate()
        .filter(|(_, entry)| {
            entry.get("value").and_then(Value::as_str) == Some("")
                && entry
                    .get("field_name")
                    .and_then(Value::as_str)
                    .and_then(|field| entity.fields.get(field))
                    .is_some_and(|field| matches!(field.data_type, FieldType::Date(_)))
        })
        .map(|(index, _)| index)
        .collect();
    for index in empty {
        params["fields"][index]["value"] = Value::Null;
    }
    params
}

/// Return the identifier field the source fills with `New <label> <id>` when a create omits it.
///
/// Updates also refuse to set this field empty, and most of these types copy
/// it into `cached_display_name` (see [`caches_identifier`]).
pub(super) fn generated_identifier(entity_type: &str) -> Option<&'static str> {
    match entity_type {
        "Asset"
        | "Shot"
        | "Version"
        | "Sequence"
        | "Episode"
        | "Playlist"
        | "Level"
        | "Cut"
        | "Performer"
        | "Composition"
        | "Group"
        | "TaskTemplate"
        | "Step"
        | "Department"
        | "FilesystemLocation"
        | "Contract"
        | "PublishedFile"
        | "PipelineConfiguration"
        | "CutItem"
        | "MocapPass"
        | "MocapSetup"
        | "MocapTake"
        | "MocapTakeRange"
        | "Routine"
        | "SavedFilter"
        | "RvLicense"
        | "PublishedFileType"
        | "Phase"
        | "Scene" => Some("code"),
        "Project" | "Tag" => Some("name"),
        "Task" => Some("content"),
        _ if custom_category(entity_type).is_some() => Some("code"),
        _ => None,
    }
}

/// Return the type label the source uses in generated `New <label> <id>` identifiers.
///
/// Custom types use their display name (`Custom Entity75`), as the reference does.
fn generated_label<'a>(entity_type: &'a str, entity: &'a schema::Entity) -> Cow<'a, str> {
    let label = match entity_type {
        "PublishedFile" => "Published File",
        "PipelineConfiguration" => "Pipeline Configuration",
        "CutItem" => "Cut Item",
        "MocapPass" => "Mocap Pass",
        "MocapSetup" => "Mocap Setup",
        "MocapTake" => "Mocap Take",
        "MocapTakeRange" => "Mocap Take Range",
        "Routine" => "Mocap Routine",
        "RvLicense" => "Rv License",
        "PublishedFileType" => "Published File Type",
        _ if custom_category(entity_type).is_some() => {
            let official = entity
                .official_schema
                .as_ref()
                .and_then(|official| official.pointer("/name/value"));
            let javascript = entity
                .javascript_schema
                .as_ref()
                .and_then(|javascript| javascript.get("display_name"));
            return official
                .or(javascript)
                .and_then(Value::as_str)
                .map_or(Cow::Borrowed(entity_type), |name| {
                    Cow::Owned(name.to_owned())
                });
        }
        _ => entity_type,
    };
    Cow::Borrowed(label)
}

/// Return the category prefix of a numbered custom entity type such as `CustomEntity07`.
fn custom_category(entity_type: &str) -> Option<&'static str> {
    [
        "CustomNonProjectEntity",
        "CustomThreadedEntity",
        "CustomEntity",
    ]
    .into_iter()
    .find(|prefix| {
        entity_type.strip_prefix(prefix).is_some_and(|number| {
            !number.is_empty() && number.bytes().all(|byte| byte.is_ascii_digit())
        })
    })
}

/// Report whether a type copies its generated identifier into `cached_display_name`.
///
/// Departments and custom non-project types keep their cached display name
/// empty on the reference, so links to them have no name.
fn caches_identifier(entity_type: &str) -> bool {
    entity_type != "Department" && custom_category(entity_type) != Some("CustomNonProjectEntity")
}

/// Identify entity types that require a Project field when they are created.
fn requires_project(entity_type: &str) -> bool {
    matches!(
        entity_type,
        "Asset"
            | "Shot"
            | "Version"
            | "Sequence"
            | "Episode"
            | "Playlist"
            | "PublishedFile"
            | "Composition"
            | "Level"
            | "Cut"
            | "CutItem"
            | "Performer"
            | "MocapPass"
            | "MocapSetup"
            | "MocapTake"
            | "MocapTakeRange"
            | "Routine"
            | "Task"
            | "Note"
            | "TimeLog"
            | "FilesystemLocation"
            | "Phase"
            | "Ticket"
            | "Delivery"
    )
}

/// Record the current maximum before a connection can be removed or an ID allocated.
fn initialize_id_sequence(transaction: &Transaction<'_>, name: &str) -> Result<(), ReadError> {
    transaction.execute_batch(
        "CREATE TABLE IF NOT EXISTS _fake_sg_id_sequences (
            entity_type TEXT PRIMARY KEY, last_id INTEGER NOT NULL
        )",
    )?;
    let maximum: i64 = transaction.query_row(
        &format!("SELECT COALESCE(MAX(id), 0) FROM {}", schema::quote(name)),
        [],
        |row| row.get(0),
    )?;
    transaction.execute(
        "INSERT INTO _fake_sg_id_sequences (entity_type, last_id) VALUES (?1, ?2)
         ON CONFLICT(entity_type) DO UPDATE SET last_id = MAX(last_id, excluded.last_id)",
        (name, maximum.max(0)),
    )?;
    Ok(())
}

/// Allocate an ID without reusing IDs of physically removed connection rows.
pub(super) fn next_id(transaction: &Transaction<'_>, name: &str) -> Result<i64, ReadError> {
    initialize_id_sequence(transaction, name)?;
    let previous: i64 = transaction.query_row(
        "SELECT last_id FROM _fake_sg_id_sequences WHERE entity_type = ?1",
        [name],
        |row| row.get(0),
    )?;
    let id = previous
        .checked_add(1)
        .ok_or_else(|| fault("Entity ID space exhausted"))?;
    transaction.execute(
        "UPDATE _fake_sg_id_sequences SET last_id = ?1 WHERE entity_type = ?2",
        (id, name),
    )?;
    Ok(id)
}

/// Split a create's `id` field from the rest so the request can choose its record ID.
///
/// Returns the requested ID, if any, and the remaining fields. The ID must be
/// a positive 32-bit integer, the range of the source's ID columns.
fn take_requested_id(name: &str, fields: &[Value]) -> Result<(Option<i64>, Vec<Value>), ReadError> {
    let mut requested = None;
    let mut rest = Vec::with_capacity(fields.len());
    for entry in fields {
        if entry.get("field_name").and_then(Value::as_str) != Some("id") {
            rest.push(entry.clone());
            continue;
        }
        let id = entry
            .get("value")
            .and_then(Value::as_i64)
            .filter(|id| (1..=i64::from(i32::MAX)).contains(id))
            .ok_or_else(|| {
                fault(format!(
                    "API create() {name}.id must be a positive integer no greater than {}:\n{}",
                    i32::MAX,
                    super::read::ruby_value(entry)
                ))
            })?;
        if requested.replace(id).is_some() {
            return Err(fault("Duplicate mutation field"));
        }
    }
    Ok((requested, rest))
}

/// Reserve a create's requested ID, faulting when a record of the type already has it.
///
/// Retired records keep their IDs, so they block reuse too. Later generated
/// IDs continue after the highest ID in use.
fn claim_requested_id(
    transaction: &Transaction<'_>,
    name: &str,
    id: i64,
) -> Result<i64, ReadError> {
    initialize_id_sequence(transaction, name)?;
    let taken: bool = transaction.query_row(
        &format!(
            "SELECT EXISTS(SELECT 1 FROM {} WHERE id = ?1)",
            schema::quote(name)
        ),
        [id],
        |row| row.get(0),
    )?;
    if taken {
        return Err(super::fault::crud_failure(
            "create",
            6,
            format!("Create failed for [{name}]: id {id} is already in use."),
        ));
    }
    transaction.execute(
        "UPDATE _fake_sg_id_sequences SET last_id = MAX(last_id, ?1) WHERE entity_type = ?2",
        (id, name),
    )?;
    Ok(id)
}

/// Resolve the caller's identity into connection-local context for reads and writes.
///
/// A known caller is recorded in `temp._fake_sg_actor`. A caller taken on
/// trust with authentication off (see [`Claim::checked_if`]) that matches no
/// active user instead creates `temp._fake_sg_unchecked_caller`, which tells
/// permission checks to allow everything rather than fault.
pub(super) fn initialize_actor(
    schema: &Schema,
    transaction: &Connection,
    claim: Option<&Claim>,
) -> Result<(), ReadError> {
    transaction.execute_batch(
        "CREATE TEMP TABLE _fake_sg_actor (entity_type TEXT NOT NULL, entity_id INTEGER NOT NULL)",
    )?;
    let Some(claim) = claim else {
        return Ok(());
    };
    match claimed_user(schema, transaction, claim)? {
        Some((kind, id)) => {
            transaction.execute("INSERT INTO _fake_sg_actor VALUES (?1, ?2)", (kind, id))?;
        }
        None if claim.is_unchecked() => {
            transaction
                .execute_batch("CREATE TEMP TABLE _fake_sg_unchecked_caller (unused INTEGER)")?;
        }
        None => {}
    }
    let signed_in = match claim.signed_in() {
        None => None,
        Some(SignedIn::Claim(claim)) => claimed_user(schema, transaction, claim)?,
        Some(SignedIn::Record(kind, id)) => Some((*kind, *id)),
    };
    if let Some((kind, id)) = signed_in {
        transaction.execute_batch(
            "CREATE TEMP TABLE _fake_sg_sudo_actor (entity_type TEXT NOT NULL, entity_id INTEGER NOT NULL)",
        )?;
        transaction.execute(
            "INSERT INTO _fake_sg_sudo_actor VALUES (?1, ?2)",
            (kind, id),
        )?;
    }
    Ok(())
}

/// Find the one active user record a claim names, as `(entity_type, id)`.
///
/// Returns `None` when no active user matches, and fails when several do.
fn claimed_user(
    schema: &Schema,
    transaction: &Connection,
    claim: &Claim,
) -> Result<Option<(&'static str, i64)>, ReadError> {
    let (kind, field, name) = claim.parts();
    let Some(column) = schema
        .entities
        .get(kind)
        .and_then(|entity| entity.fields.get(field))
        .and_then(|field| field.storage.scalar_column())
    else {
        return Ok(None);
    };
    let collation = if kind == "HumanUser" {
        " COLLATE NOCASE"
    } else {
        ""
    };
    let has_retirement: bool = transaction.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='_fake_sg_retired_entities')",
        [],
        |row| row.get(0),
    )?;
    let active = if has_retirement {
        " AND NOT EXISTS \
         (SELECT 1 FROM _fake_sg_retired_entities r WHERE r.entity_type = ?2 AND r.entity_id = u.id)"
    } else {
        " AND ?2 IS NOT NULL"
    };
    let mut statement = transaction.prepare(&format!(
        "SELECT id FROM {} u WHERE {} = ?1{collation}{active} ORDER BY id LIMIT 2",
        schema::quote(kind),
        schema::quote(column),
    ))?;
    let ids = statement
        .query_map((name, kind), |row| row.get::<_, i64>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    if ids.len() > 1 {
        return Err(fault("Caller identity matches more than one active user"));
    }
    Ok(ids.first().map(|id| (kind, *id)))
}

/// Log the read states that new text on an existing Note causes for the caller.
///
/// A script has no read state, so its text only makes the Note unread for the
/// people who had read it.
fn log_note_reread(
    schema: &Schema,
    transaction: &Transaction<'_>,
    note: i64,
) -> Result<(), ReadError> {
    let project = super::event_log::entity_project_id(schema, transaction, "Note", note)?;
    if super::user_state::is_script(transaction)? {
        if super::user_state::forget_readers(transaction, note)? {
            super::event_log::log_reading(
                schema,
                transaction,
                "Note",
                note,
                "read_by_current_user",
                "unread",
                project,
            )?;
        }
        return Ok(());
    }
    let was_read = super::user_state::is_set(transaction, "Note", note, "read_by_current_user")?;
    super::event_log::log_note_reread(schema, transaction, note, project, was_read)
}

/// Return the ID of the Note a Reply answers, or `None` for other parents.
fn reply_note(
    entity: &schema::Entity,
    transaction: &Transaction<'_>,
    reply_id: i64,
) -> Result<Option<i64>, ReadError> {
    let Some((kind_column, id_column)) = entity
        .fields
        .get("entity")
        .and_then(|field| field.storage.entity_columns())
    else {
        return Ok(None);
    };
    let parent: (Option<String>, Option<i64>) = transaction.query_row(
        &format!(
            "SELECT {}, {} FROM \"Reply\" WHERE id = ?1",
            schema::quote(kind_column),
            schema::quote(id_column)
        ),
        [reply_id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    Ok(match parent {
        (Some(kind), id) if kind == "Note" => id,
        _ => None,
    })
}

/// Mark a Reply's parent Note read for the caller after the Reply is written,
/// and auto-follow the parent Note for the Reply's HumanUser author on create.
fn mark_reply_note_read(
    entity: &schema::Entity,
    transaction: &Transaction<'_>,
    reply_id: i64,
    creating: bool,
) -> Result<(), ReadError> {
    if let Some(note_id) = reply_note(entity, transaction, reply_id)? {
        super::user_state::set(transaction, "Note", note_id, "read_by_current_user", true)?;
        if creating
            && let Some((user_type_col, user_id_col)) = entity
                .fields
                .get("user")
                .and_then(|field| field.storage.entity_columns())
        {
            let reply_user: (Option<String>, Option<i64>) = transaction.query_row(
                &format!(
                    "SELECT {}, {} FROM \"Reply\" WHERE id = ?1",
                    schema::quote(user_type_col),
                    schema::quote(user_id_col)
                ),
                [reply_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?;
            if let (Some(user_kind), Some(user_id)) = reply_user
                && user_kind == "HumanUser"
            {
                super::follow::add_follow(transaction, user_id, "Note", note_id)?;
            }
        }
    }
    Ok(())
}

/// Read the optional caller identity shared by this transaction's nested writes.
fn current_actor(transaction: &Transaction<'_>) -> Result<Option<(String, i64)>, ReadError> {
    Ok(transaction
        .query_row(
            "SELECT entity_type, entity_id FROM _fake_sg_actor",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?)
}

/// Execute a mutation in an immediate transaction so concurrent writes serialize.
///
/// `create_ids` lets creates choose an unused record `id` (see
/// `ServerOptions::create_with_ids`); otherwise `id` faults as read only.
#[allow(clippy::too_many_arguments)]
pub(super) fn write(
    schema: &Schema,
    database: &Database,
    method: &str,
    params: Option<&Value>,
    origin: Option<&str>,
    claim: Option<&Claim>,
    session_uuid: Option<&str>,
    rules: ValueRules,
    create_ids: bool,
) -> Result<Value, ReadError> {
    let mut database = database.open_read_write()?;
    database.busy_timeout(Duration::from_secs(5))?;
    let transaction = database.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let params = params.ok_or_else(|| fault("Missing mutation parameters"))?;
    transaction.execute_batch("SAVEPOINT fake_sg_mutation")?;
    let mut kept_tags = false;
    let result = crate::schema_clone::records::ensure_connection_constraints(schema, &transaction)
        .map_err(ReadError::from)
        .and_then(|()| initialize_actor(schema, &transaction, claim))
        .and_then(|()| super::event_log::initialize_session(&transaction, session_uuid))
        .and_then(|()| super::user_state::ensure_table(&transaction))
        .and_then(|()| super::user_state::initialize(&transaction))
        .and_then(|()| {
            kept_tags = keep_tag_list_tags(schema, &transaction, method, params)?;
            transaction.execute_batch("SAVEPOINT fake_sg_request")?;
            mutate(
                schema,
                &transaction,
                method,
                params,
                origin,
                rules,
                create_ids,
            )
        });
    match result {
        Ok(result) => {
            transaction.execute_batch("RELEASE fake_sg_request; RELEASE fake_sg_mutation")?;
            transaction.commit()?;
            Ok(result)
        }
        Err(error) => {
            let sequences = sequence_values(&transaction)?;
            transaction.execute_batch(if kept_tags {
                // Keep the `tag_list` Tags the source would already have saved.
                "ROLLBACK TO fake_sg_request; RELEASE fake_sg_request; RELEASE fake_sg_mutation"
            } else {
                "ROLLBACK TO fake_sg_mutation; RELEASE fake_sg_mutation"
            })?;
            if !sequences.is_empty() {
                transaction.execute_batch(
                    "CREATE TABLE IF NOT EXISTS _fake_sg_id_sequences (
                        entity_type TEXT PRIMARY KEY, last_id INTEGER NOT NULL
                    )",
                )?;
                for (name, last_id) in &sequences {
                    transaction.execute(
                        "INSERT INTO _fake_sg_id_sequences (entity_type, last_id) VALUES (?1, ?2)
                         ON CONFLICT(entity_type) DO UPDATE SET last_id = MAX(last_id, excluded.last_id)",
                        (name, last_id),
                    )?;
                }
            }
            if kept_tags || !sequences.is_empty() {
                transaction.commit()?;
            }
            Err(error)
        }
    }
}

/// Update a studio, project, or user work schedule for one date in an immediate transaction.
pub(super) fn work_schedule_update(
    schema: &Schema,
    database: &Database,
    params: Option<&Value>,
    claim: Option<&Claim>,
    session_uuid: Option<&str>,
) -> Result<Value, ReadError> {
    let mut database = database.open_read_write()?;
    database.busy_timeout(Duration::from_secs(5))?;
    let transaction = database.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let params = params.ok_or_else(|| fault("Missing work_schedule_update parameters"))?;
    transaction.execute_batch("SAVEPOINT fake_sg_mutation")?;
    let result = crate::schema_clone::records::ensure_connection_constraints(schema, &transaction)
        .map_err(ReadError::from)
        .and_then(|()| initialize_actor(schema, &transaction, claim))
        .and_then(|()| super::event_log::initialize_session(&transaction, session_uuid))
        .and_then(|()| apply_work_schedule_update(schema, &transaction, params));
    match result {
        Ok(result) => {
            transaction.execute_batch("RELEASE fake_sg_mutation")?;
            transaction.commit()?;
            Ok(result)
        }
        Err(error) => {
            let sequences = sequence_values(&transaction)?;
            transaction.execute_batch("ROLLBACK TO fake_sg_mutation; RELEASE fake_sg_mutation")?;
            if !sequences.is_empty() {
                transaction.execute_batch(
                    "CREATE TABLE IF NOT EXISTS _fake_sg_id_sequences (
                        entity_type TEXT PRIMARY KEY, last_id INTEGER NOT NULL
                    )",
                )?;
                for (name, last_id) in sequences {
                    transaction.execute(
                        "INSERT INTO _fake_sg_id_sequences (entity_type, last_id) VALUES (?1, ?2)
                         ON CONFLICT(entity_type) DO UPDATE SET last_id = MAX(last_id, excluded.last_id)",
                        (name, last_id),
                    )?;
                }
                transaction.commit()?;
            }
            Err(error)
        }
    }
}

/// Apply one `work_schedule_update` inside an active write transaction.
fn apply_work_schedule_update(
    schema: &Schema,
    transaction: &Transaction<'_>,
    params: &Value,
) -> Result<Value, ReadError> {
    let prefs = SitePreferences::load(transaction)?;
    let request = super::schedule::parse_work_schedule_update(
        params,
        super::schedule::RecalculateMode::site_default(&prefs),
    )?;
    if let Some(project_id) = request.project_id {
        let exists: bool = transaction.query_row(
            "SELECT EXISTS(SELECT 1 FROM \"Project\" WHERE id = ?1)",
            [project_id],
            |row| row.get(0),
        )?;
        if !exists {
            return Err(fault(format!(
                "Invalid project: project [{project_id}] does not exist."
            )));
        }
    }
    if let Some(user_id) = request.user_id {
        let active: bool = transaction.query_row(
            "SELECT EXISTS(SELECT 1 FROM \"HumanUser\" u WHERE u.id = ?1 \
             AND NOT EXISTS (SELECT 1 FROM _fake_sg_retired_entities r \
                 WHERE r.entity_type = 'HumanUser' AND r.entity_id = u.id))",
            [user_id],
            |row| row.get(0),
        )?;
        if !active {
            return Err(fault(
                "Invalid field value, update failed [5 - Update failed for [WorkDayRule.user]: Value is not legal.]",
            ));
        }
    }
    // The source replaces the day's rule, so even changing an existing day
    // needs `create_entity` on WorkDayRule; its fault names no rule.
    if let Some(permissions) = super::permissions::ReadPermissions::load(schema, transaction)?
        && !permissions.entity_allows("create_entity", "WorkDayRule")?
    {
        return Err(fault(
            "Entity of type WorkDayRule cannot be created by this user.",
        ));
    }
    let weekday = super::schedule::weekday_of_date(transaction, request.date)?;
    super::schedule::retire_matching_schedule_rules(
        schema,
        transaction,
        request.date,
        request.project_id,
        request.user_id,
    )?;
    // Shotgun logs the new rule's fields in this order.
    let mut fields = vec![
        json!({"field_name": "start_date", "value": request.date}),
        json!({"field_name": "end_date", "value": request.date}),
        json!({"field_name": "precedence", "value": 1}),
        json!({"field_name": "day_of_week", "value": weekday}),
        json!({"field_name": "working", "value": request.working}),
    ];
    if let Some(description) = request.description {
        fields.push(json!({"field_name": "description", "value": description}));
    }
    if let Some(project_id) = request.project_id {
        fields
            .push(json!({"field_name": "project", "value": {"type": "Project", "id": project_id}}));
    }
    if let Some(user_id) = request.user_id {
        fields.push(json!({"field_name": "user", "value": {"type": "HumanUser", "id": user_id}}));
    }
    let created = create_with_schedule_mode(
        schema,
        transaction,
        &json!({
            "type": "WorkDayRule",
            "fields": fields,
            "return_fields": ["description", "project", "user"],
        }),
        Some(request.mode),
        false,
        ValueRules::Rpc,
        false,
    )
    // The source reports a rule that breaks a split Task without the create's prefix.
    .map_err(|error| match error {
        ReadError::Structured(failure) => match &failure.summary {
            Some(summary) if summary.starts_with("Create failed for [WorkDayRule]: ") => {
                fault(summary.clone())
            }
            _ => ReadError::Structured(failure),
        },
        error => error,
    })?;
    Ok(json!({
        "date": request.date,
        "working": request.working,
        "description": created.get("description").cloned().unwrap_or(Value::Null),
        "project": created.get("project").cloned().unwrap_or(Value::Null),
        "user": created.get("user").cloned().unwrap_or(Value::Null),
    }))
}

/// Snapshot allocated IDs before rolling back entity changes inside the outer write lock.
fn sequence_values(transaction: &Transaction<'_>) -> Result<Vec<(String, i64)>, ReadError> {
    let exists: bool = transaction.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = '_fake_sg_id_sequences')",
        [],
        |row| row.get(0),
    )?;
    if !exists {
        return Ok(Vec::new());
    }
    let mut statement =
        transaction.prepare("SELECT entity_type, last_id FROM _fake_sg_id_sequences")?;
    Ok(statement
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<Result<Vec<_>, _>>()?)
}

/// Derive Shotgun's PostgreSQL unique index name for a connection entity.
fn connection_unique_index_name(name: &str) -> String {
    if name == "TaskDependency" {
        return "sgcu_task_dependencies".to_owned();
    }
    let stem = name.strip_suffix("Connection").unwrap_or(name);
    let mut snake = String::with_capacity(stem.len() + 8);
    for ch in stem.chars() {
        if ch == '_' {
            if !snake.ends_with('_') {
                snake.push('_');
            }
        } else if ch.is_ascii_uppercase() {
            if !snake.is_empty() && !snake.ends_with('_') {
                snake.push('_');
            }
            snake.push(ch.to_ascii_lowercase());
        } else {
            snake.push(ch.to_ascii_lowercase());
        }
    }
    let snake = snake.trim_matches('_');
    format!("sgcu_{snake}_conn")
}

/// Whether a write failed because it would link the same two records twice.
fn is_duplicate_connection(error: &ReadError) -> bool {
    let ReadError::Internal(error) = error else {
        return false;
    };
    matches!(
        error.downcast_ref::<rusqlite::Error>(),
        Some(rusqlite::Error::SqliteFailure(_, Some(message))) if message == "_fake_sg_duplicate_connection"
    )
}

/// Preserve duplicate-connection revival faults in the observed transport formats.
fn duplicate_connection_revive_fault(name: &str, id: i64) -> ReadError {
    let detail = format!(
        "Revive failed for [{name} with id={id}]: Can't unretire the entity because a field has a non-unique value for a unique index: {}",
        connection_unique_index_name(name),
    );
    if matches!(name, "AssetShotConnection" | "TaskDependency") {
        super::fault::crud_failure_with_uuid("revive", 10, detail)
    } else {
        fault(format!("API revive() CRUD ERROR #10: {detail}"))
    }
}

/// Apply a single mutation within its caller's transaction.
///
/// `create_ids` allows a create to choose its record's `id`.
fn mutate(
    schema: &Schema,
    transaction: &Transaction<'_>,
    method: &str,
    params: &Value,
    origin: Option<&str>,
    rules: ValueRules,
    create_ids: bool,
) -> Result<Value, ReadError> {
    if matches!(method, "create" | "update") {
        reject_uploaded_urls(schema, transaction, method, params, origin)?;
    }
    let converted;
    let params = if rules != ValueRules::Rpc && matches!(method, "create" | "update") {
        converted = rest_values::convert(schema, method, params, rules)?;
        &converted
    } else {
        params
    };
    let result = match method {
        "delete" | "revive" => retire(schema, transaction, method, params),
        "update" => update_with_rules(schema, transaction, params, false, true, rules),
        "create" => {
            create_with_schedule_mode(schema, transaction, params, None, true, rules, create_ids)
        }
        "batch" => batch(schema, transaction, params, origin, rules, create_ids),
        _ => Err(fault(format!("Mutation {method:?} is not implemented"))),
    };
    match result {
        Err(error) if is_duplicate_connection(&error) => {
            let name = params.get("type").and_then(Value::as_str).unwrap_or("");
            match method {
                "create" => {
                    let title = format!(
                        "Create failed for [{name}]: Validation failed: There is already a connection between the entities."
                    );
                    Err(if name == "TaskDependency" {
                        super::fault::crud_failure_with_uuid("create", 6, title)
                    } else {
                        super::fault::crud_failure("create", 6, title)
                    })
                }
                "revive" => Err(duplicate_connection_revive_fault(
                    name,
                    params.get("id").and_then(Value::as_i64).unwrap_or_default(),
                )),
                _ if name == "TaskDependency" => {
                    let field = params
                        .get("fields")
                        .and_then(Value::as_array)
                        .into_iter()
                        .flatten()
                        .filter_map(|entry| entry.get("field_name").and_then(Value::as_str))
                        .rfind(|field| matches!(*field, "task" | "dependent_task"))
                        .unwrap_or("task");
                    Err(super::fault::crud_failure(
                        "update",
                        5,
                        format!(
                            "Update failed for [TaskDependency.{field}]: PG::UniqueViolation: ERROR:  duplicate key value violates unique constraint \"{}\"\n",
                            connection_unique_index_name(name),
                        ),
                    ))
                }
                _ => Err(fault(format!(
                    "API {method}() failed for [{name}]: There is already a connection between the entities."
                ))),
            }
        }
        other => other,
    }
}

/// Execute ordered batch requests in the shared transaction or roll them all back.
///
/// Every request follows `rules`. `create_ids` allows batched creates to choose
/// their records' `id`.
fn batch(
    schema: &Schema,
    transaction: &Transaction<'_>,
    params: &Value,
    origin: Option<&str>,
    rules: ValueRules,
    create_ids: bool,
) -> Result<Value, ReadError> {
    let calls = params.as_array().ok_or_else(|| {
        fault(format!(
            "API batch() invalid/missing array method argument:\n{}",
            super::read::ruby_value(params)
        ))
    })?;
    let mut results = Vec::with_capacity(calls.len());
    let latest_event = super::event_log::latest_event(schema, transaction)?;
    let mut created_events = BTreeSet::new();
    let mut chosen_events = BTreeSet::new();
    for (index, call) in calls.iter().enumerate() {
        let method = call
            .get("request_type")
            .and_then(Value::as_str)
            .filter(|method| matches!(*method, "create" | "update" | "delete"))
            .ok_or_else(|| fault("Invalid batch request type"))?;
        // Faults echo each request without its batch-only request type.
        let mut request = call.clone();
        if let Some(object) = request.as_object_mut() {
            object.shift_remove("request_type");
        }
        match mutate(
            schema,
            transaction,
            method,
            &request,
            origin,
            rules,
            create_ids,
        ) {
            Ok(result) => {
                if method == "create"
                    && let Some(event) = event_id(&result)
                {
                    if has_field(&request, "id") {
                        chosen_events.insert(event);
                    } else {
                        created_events.insert(event);
                    }
                }
                results.push(result);
            }
            Err(error) => return Err(batch_fault(index, error)),
        }
    }
    if let Some(latest_event) = latest_event {
        let moved = super::event_log::order_batch_events(
            transaction,
            latest_event,
            &created_events,
            &chosen_events,
        )?;
        for result in &mut results {
            if let Some(id) = event_id(result).and_then(|id| moved.get(&id)) {
                result["id"] = json!(id);
            }
        }
    }
    Ok(Value::Array(results))
}

/// Return the ID of the EventLogEntry a mutation returned, if it returned one.
fn event_id(result: &Value) -> Option<i64> {
    (result.get("type")?.as_str()? == "EventLogEntry")
        .then(|| result.get("id")?.as_i64())
        .flatten()
}

/// Tell whether a mutation request sets the named field.
fn has_field(request: &Value, name: &str) -> bool {
    request
        .get("fields")
        .and_then(Value::as_array)
        .is_some_and(|fields| {
            fields
                .iter()
                .any(|entry| entry.get("field_name").and_then(Value::as_str) == Some(name))
        })
}

/// Wrap a subrequest's RPC message without changing its REST details or internal errors.
fn batch_fault(index: usize, error: ReadError) -> ReadError {
    let wrap = |message: &str| {
        format!(
            "API batch() request with index {index} failed.  All requests rolled back.\n{message}"
        )
    };
    match error {
        ReadError::Fault(message) => ReadError::Structured(Box::new(super::fault::Fault {
            code: 104,
            omit_rpc_code: false,
            message: wrap(&message),
            summary: Some(message),
            field: None,
            detail: None,
            kind: super::fault::FaultKind::Unclassified,
        })),
        ReadError::Structured(mut error) => {
            if error.summary.is_none() {
                error.summary = Some(error.message.clone());
            }
            error.message = wrap(&error.message);
            ReadError::Structured(error)
        }
        error => error,
    }
}

/// Wrap an update failure from the create transaction in the source's create fault.
fn create_update_fault(name: &str, error: ReadError) -> ReadError {
    let prefix = "API update() CRUD ERROR #5: ";
    let wrap = |detail: &str| super::fault::create_field_failure(name, detail);
    match error {
        ReadError::Fault(message) => match message.strip_prefix(prefix) {
            Some(detail) => wrap(detail),
            None => ReadError::Fault(message),
        },
        ReadError::Structured(error) => {
            if let Some(detail) = error.message.strip_prefix(prefix) {
                wrap(detail)
            } else {
                ReadError::Structured(error)
            }
        }
        error => error,
    }
}

/// Create a record and project the requested fields before committing its transaction.
fn create(
    schema: &Schema,
    transaction: &Transaction<'_>,
    params: &Value,
    check_permissions: bool,
) -> Result<Value, ReadError> {
    create_with_schedule_mode(
        schema,
        transaction,
        params,
        None,
        check_permissions,
        ValueRules::Rpc,
        false,
    )
}

/// Create a record, naming how a new workday rule recalculates Tasks.
///
/// Without a `schedule_mode`, the rule uses the site's default.
/// With `create_ids`, an `id` field picks the new record's ID instead of
/// faulting as read only; see [`requested_id`].
fn create_with_schedule_mode(
    schema: &Schema,
    transaction: &Transaction<'_>,
    params: &Value,
    schedule_mode: Option<super::schedule::RecalculateMode>,
    check_permissions: bool,
    rules: ValueRules,
    create_ids: bool,
) -> Result<Value, ReadError> {
    super::event_log::during_create(|| {
        create_record(
            schema,
            transaction,
            params,
            schedule_mode,
            check_permissions,
            rules,
            create_ids,
        )
    })
}

/// Body of [`create_with_schedule_mode`].
fn create_record(
    schema: &Schema,
    transaction: &Transaction<'_>,
    params: &Value,
    schedule_mode: Option<super::schedule::RecalculateMode>,
    check_permissions: bool,
    rules: ValueRules,
    create_ids: bool,
) -> Result<Value, ReadError> {
    let prefs = SitePreferences::load(transaction)?;
    let (translated, tag_list) = translate_tag_list(schema, transaction, params, &prefs)?;
    let params = &translated;
    let (name, entity) = request_entity(schema, &prefs, "create", params)?;
    let has_fields = params.get("fields").is_some();
    let all_fields = match params.get("fields") {
        None => &[][..],
        Some(Value::Array(fields)) if !fields.is_empty() => fields.as_slice(),
        Some(_) => {
            return Err(fault(format!(
                "API create() invalid/missing array 'fields':\n{}",
                super::read::ruby_value(params)
            )));
        }
    };
    let (requested_id, without_id) = if create_ids {
        take_requested_id(name, all_fields)?
    } else {
        (None, all_fields.to_vec())
    };
    let fields = without_id.as_slice();
    validate_fields(schema, "create", name, entity, fields, rules)?;
    if name == "Note"
        && fields.iter().any(|entry| {
            entry.get("field_name").and_then(Value::as_str) == Some("client_note")
                && entry.get("value") == Some(&Value::Bool(true))
        })
    {
        return Err(fault(
            "API create() Client Notes can not be created through the API",
        ));
    }
    let requested = match params.get("return_fields") {
        None => &[][..],
        Some(Value::Array(fields)) if !fields.is_empty() => fields.as_slice(),
        Some(_) => {
            return Err(fault(format!(
                "API create() invalid/missing array 'return_fields':\n{}",
                super::read::ruby_value(params)
            )));
        }
    };
    let mut return_fields = Vec::new();
    for value in requested {
        return_fields.push(
            value
                .as_str()
                .ok_or_else(|| fault("Invalid return field"))?
                .to_owned(),
        );
    }
    let mut supplied = BTreeSet::new();
    for entry in fields {
        let field = entry
            .get("field_name")
            .and_then(Value::as_str)
            .ok_or_else(|| fault("Mutation field name must be a string"))?;
        if !supplied.insert(field) {
            return Err(fault("Duplicate mutation field"));
        }
        // The source reports translated `tag_list` writes as `tag_list`, not `tags`.
        let field = if tag_list && field == "tags" {
            "tag_list"
        } else {
            field
        };
        if !return_fields.iter().any(|existing| existing == field) {
            return_fields.push(field.to_owned());
        }
    }
    if name == "Department" && !supplied.contains("name") {
        return Err(empty_identifier_fault(true, name, "name"));
    }
    if (requires_project(name) || name == "EventLogEntry" && entity.fields.contains_key("project"))
        && !(name == "Task"
            && fields.iter().any(|entry| {
                entry.get("field_name").and_then(Value::as_str) == Some("task_template")
                    && entry.get("value").is_some_and(|value| !value.is_null())
            }))
        && !fields.iter().any(|entry| {
            entry.get("field_name").and_then(Value::as_str) == Some("project")
                && entry.get("value").is_some_and(|value| !value.is_null())
        })
    {
        let rendered = if !has_fields {
            "nil".to_owned()
        } else {
            let rendered = super::read::ruby_value(&Value::Array(fields.to_vec()));
            if rendered.chars().count() > 79 {
                format!(
                    "[{}]",
                    fields
                        .iter()
                        .map(super::read::ruby_value)
                        .collect::<Vec<_>>()
                        .join(",\n ")
                )
            } else {
                rendered
            }
        };
        return Err(missing_project_fault(&rendered, fields));
    }
    let new_share = if name == "PlaylistShare" {
        stamps::prepare_playlist_share(schema, entity, transaction, fields)?
    } else {
        None
    };
    task_template::check_template_task_create(name, fields)?;
    if check_permissions
        && let Some(permissions) = super::permissions::ReadPermissions::load(schema, transaction)?
    {
        let toolkit_event = name == "EventLogEntry"
            && fields.iter().any(|entry| {
                entry.get("field_name").and_then(Value::as_str) == Some("event_type")
                    && entry
                        .get("value")
                        .and_then(Value::as_str)
                        .is_some_and(|value| value.starts_with("Toolkit_"))
            });
        permissions.check_create(name, toolkit_event)?;
        if requires_project(name)
            && let Some(project_id) = fields.iter().find_map(|entry| {
                (entry.get("field_name").and_then(Value::as_str) == Some("project"))
                    .then(|| entry.get("value"))
                    .flatten()
                    .filter(|value| value.get("type").and_then(Value::as_str) == Some("Project"))
                    .and_then(|value| value.get("id").and_then(Value::as_i64))
            })
        {
            permissions.check_create_project(schema, transaction, project_id)?;
        }
    }
    // A new Task has the defaults of the fields that are only written after it was
    // first saved, and of those its draft sets.
    let mut given = supplied.clone();
    if name == "Task" {
        for entry in &fields[task_schedule::fields_before_links(fields)..] {
            given.remove(entry["field_name"].as_str().unwrap_or_default());
        }
        given.remove("pinned");
        given.remove("milestone");
    }
    let mut defaults = Vec::new();
    let mut missing = Vec::new();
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
        if editable
            && mandatory
            && default.is_none()
            && !supplied.contains(field_name.as_str())
            && generated_identifier(name) != Some(field_name.as_str())
            && !(is_person(name) && field_name == "name")
            && !(name == "Delivery" && field_name == "delivery_number")
            && !(name == "Note" && field_name == "subject")
            && !(name == "Reply" && field_name == "content")
            && !(name == "Page" && field_name == "name")
            && !(name == "Step" && field_name == "short_name")
            && !(name == "EventLogEntry" && field_name == "description")
        {
            missing.push(field_name.as_str());
        }
        if !given.contains(field_name.as_str())
            && let Some(column) = field.storage.scalar_column()
        {
            if editable && let Some(value) = default {
                defaults.push((column, scalar_value(&field.data_type, value)?));
            } else if default.is_none() && matches!(field.data_type, FieldType::Checkbox(_)) {
                defaults.push((column, SqlValue::Integer(0)));
            }
        }
    }
    if !missing.is_empty() {
        return Err(fault(format!(
            "API create() missing mandatory fields: {}",
            missing.join(", ")
        )));
    }
    let table = schema::quote(name);
    let id = match requested_id {
        Some(id) => claim_requested_id(transaction, name, id)?,
        None => next_id(transaction, name)?,
    };
    if let Some(identifier) = generated_identifier(name)
        && !given.contains(identifier)
        && let Some(field) = entity.fields.get(identifier)
        && let Some(column) = field.storage.scalar_column()
        && !defaults.iter().any(|(existing, _)| *existing == column)
    {
        let label = generated_label(name, entity);
        let value = SqlValue::Text(format!("New {label} {id}"));
        defaults.push((column, value.clone()));
        if caches_identifier(name)
            && let Some(display) = entity
                .fields
                .get("cached_display_name")
                .and_then(|field| field.storage.scalar_column())
        {
            defaults.push((display, value));
        }
    }
    if name == "Task"
        && !given.contains("milestone")
        && let Some(column) = entity
            .fields
            .get("milestone")
            .and_then(|field| field.storage.scalar_column())
        && !defaults.iter().any(|(existing, _)| *existing == column)
    {
        defaults.push((column, SqlValue::Integer(0)));
    }
    if name == "Note"
        && let Some(column) = entity
            .fields
            .get("cached_display_name")
            .and_then(|field| field.storage.scalar_column())
        && !defaults.iter().any(|(existing, _)| *existing == column)
    {
        defaults.push((column, SqlValue::Text(String::new())));
    }
    if name == "Task"
        && !given.contains("color")
        && let Some(field) = entity.fields.get("color")
        && matches!(field.data_type, FieldType::Color(_))
        && let Some(column) = field.storage.scalar_column()
        && !defaults.iter().any(|(existing, _)| *existing == column)
    {
        defaults.push((column, SqlValue::Text("pipeline_step".to_owned())));
    }
    // The source names a Step created without a short name `stp`.
    if name == "Step"
        && !given.contains("short_name")
        && let Some(column) = entity
            .fields
            .get("short_name")
            .and_then(|field| field.storage.scalar_column())
        && !defaults.iter().any(|(existing, _)| *existing == column)
    {
        defaults.push((column, SqlValue::Text("stp".to_owned())));
    }
    if name == "TaskDependency"
        && !given.contains("dependency_type")
        && let Some(column) = entity
            .fields
            .get("dependency_type")
            .and_then(|field| field.storage.scalar_column())
        && !defaults.iter().any(|(existing, _)| *existing == column)
    {
        defaults.push((
            column,
            SqlValue::Text(super::dependency::DEFAULT_TYPE.to_owned()),
        ));
    }
    if name == "TimeLog"
        && !given.contains("date")
        && let Some(field) = entity.fields.get("date")
        && matches!(field.data_type, FieldType::Date(_))
        && let Some(column) = field.storage.scalar_column()
        && !defaults.iter().any(|(existing, _)| *existing == column)
    {
        let today: String = transaction.query_row("SELECT date('now')", [], |row| row.get(0))?;
        defaults.push((column, SqlValue::Text(today)));
    }
    // A TimeLog without a description is described, and displayed, as a new log.
    if name == "TimeLog" && !given.contains("description") {
        for field_name in ["description", "cached_display_name"] {
            if let Some(column) = entity
                .fields
                .get(field_name)
                .and_then(|field| field.storage.scalar_column())
                && !defaults.iter().any(|(existing, _)| *existing == column)
            {
                defaults.push((column, SqlValue::Text("New Time Log".to_owned())));
            }
        }
    }
    if name == "Booking"
        && let Some(column) = entity
            .fields
            .get("cached_display_name")
            .and_then(|field| field.storage.scalar_column())
        && !defaults.iter().any(|(existing, _)| *existing == column)
    {
        defaults.push((column, SqlValue::Text(format!("Booking {id}"))));
    }
    if name == "PageSetting"
        && let Some(column) = entity
            .fields
            .get("cached_display_name")
            .and_then(|field| field.storage.scalar_column())
        && !defaults.iter().any(|(existing, _)| *existing == column)
    {
        defaults.push((column, SqlValue::Text(format!("PageSetting_{id}"))));
    }
    if name == "ApiUser"
        && !given.contains("generate_event_log_entries")
        && let Some(column) = entity
            .fields
            .get("generate_event_log_entries")
            .and_then(|field| field.storage.scalar_column())
    {
        if let Some((_, existing)) = defaults.iter_mut().find(|(col, _)| *col == column) {
            *existing = SqlValue::Integer(1);
        } else {
            defaults.push((column, SqlValue::Integer(1)));
        }
    }
    if matches!(name, "HumanUser" | "ApiUser")
        && !given.contains("permission_rule_set")
        && let Some(role_id) = if name == "HumanUser" {
            prefs.user_default_permission_rule_set_id()
        } else {
            prefs.script_default_permission_rule_set_id()
        }
        && let Some((type_column, id_column)) = entity
            .fields
            .get("permission_rule_set")
            .and_then(|field| field.storage.entity_columns())
        && schema.entities.contains_key("PermissionRuleSet")
        && !defaults.iter().any(|(existing, _)| *existing == id_column)
    {
        let role_exists: bool = transaction.query_row(
            "SELECT EXISTS(SELECT 1 FROM \"PermissionRuleSet\" WHERE id = ?1) \
             AND NOT EXISTS(SELECT 1 FROM _fake_sg_retired_entities WHERE entity_type = 'PermissionRuleSet' AND entity_id = ?1)",
            [role_id],
            |row| row.get(0),
        )?;
        if role_exists {
            defaults.push((type_column, SqlValue::Text("PermissionRuleSet".to_owned())));
            defaults.push((id_column, SqlValue::Integer(role_id)));
        }
    }
    if matches!(name, "Note" | "Reply")
        && !given.contains("publish_status")
        && let Some(column) = entity
            .fields
            .get("publish_status")
            .and_then(|field| field.storage.scalar_column())
        && !defaults.iter().any(|(existing, _)| *existing == column)
    {
        defaults.push((column, SqlValue::Text("published".to_owned())));
    }
    if has_reply_content(name)
        && let Some(column) = entity
            .fields
            .get("reply_content")
            .and_then(|field| field.storage.scalar_column())
        && !defaults.iter().any(|(existing, _)| *existing == column)
    {
        defaults.push((column, SqlValue::Text(NOTE_REPLY_CONTENT.to_owned())));
    }
    for (field_name, value) in fixed_defaults(name, id)? {
        if !given.contains(field_name)
            && let Some(column) = entity
                .fields
                .get(field_name)
                .and_then(|field| field.storage.scalar_column())
        {
            defaults.retain(|(existing, _)| *existing != column);
            defaults.push((column, value));
        }
    }
    if name == "WorkDayRule" {
        if let Some(column) = entity
            .fields
            .get("cached_display_name")
            .and_then(|field| field.storage.scalar_column())
            && !defaults.iter().any(|(existing, _)| *existing == column)
        {
            defaults.push((column, SqlValue::Text("Work Day Rule".to_owned())));
        }
        for field_name in ["day_of_week", "working", "precedence"] {
            if !given.contains(field_name)
                && let Some(column) = entity
                    .fields
                    .get(field_name)
                    .and_then(|field| field.storage.scalar_column())
                && !defaults.iter().any(|(existing, _)| *existing == column)
            {
                defaults.push((column, SqlValue::Integer(0)));
            }
        }
    }
    if let Some((kind, actor_id)) = current_actor(transaction)? {
        for field_name in ["created_by", "updated_by", "user"] {
            if field_name == "user"
                && !matches!(name, "Version" | "Note" | "Reply")
                && !(name == "TimeLog" && kind == "HumanUser")
            {
                continue;
            }
            if given.contains(field_name) {
                continue;
            }
            let Some(field) = entity.fields.get(field_name) else {
                continue;
            };
            let FieldType::Entity(metadata) = &field.data_type else {
                continue;
            };
            if metadata
                .allowed_types()?
                .is_some_and(|types| !types.contains(&kind.as_str()))
            {
                continue;
            }
            if let Some((type_column, id_column)) = field.storage.entity_columns() {
                defaults.push((type_column, SqlValue::Text(kind.clone())));
                defaults.push((id_column, SqlValue::Integer(actor_id)));
            }
        }
    }
    let timestamp: String =
        transaction.query_row("SELECT strftime('%Y-%m-%dT%H:%M:%SZ', 'now')", [], |row| {
            row.get(0)
        })?;
    for field_name in ["created_at", "updated_at"] {
        if !given.contains(field_name)
            && let Some(field) = entity.fields.get(field_name)
            && matches!(field.data_type, FieldType::DateTime(_))
            && let Some(column) = field.storage.scalar_column()
            && !defaults.iter().any(|(existing, _)| *existing == column)
        {
            defaults.push((column, SqlValue::Text(timestamp.clone())));
        }
    }
    if !given.contains("uuid")
        && let Some(field) = entity.fields.get("uuid")
        && matches!(field.data_type, FieldType::Uuid(_))
        && let Some(column) = field.storage.scalar_column()
        && !defaults.iter().any(|(existing, _)| *existing == column)
    {
        defaults.push((column, SqlValue::Text(generated_uuid(name, id))));
    }
    // The Task of a TaskTemplate is announced as one.
    if name == "Task"
        && given.contains("task_template")
        && let Some((type_column, id_column)) = entity
            .fields
            .get("task_template")
            .and_then(|field| field.storage.entity_columns())
        && let Some(template) = fields
            .iter()
            .find(|entry| entry["field_name"] == "task_template")
            .and_then(|entry| entry["value"]["id"].as_i64())
    {
        defaults.push((type_column, SqlValue::Text("TaskTemplate".to_owned())));
        defaults.push((id_column, SqlValue::Integer(template)));
    }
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
    let read_field = super::user_state::mark_created(transaction, name, id)?;
    if name == "Note"
        && let Some((kind, actor_id)) = current_actor(transaction)?
        && kind == "HumanUser"
    {
        super::follow::add_follow(transaction, actor_id, "Note", id)?;
    }
    let initial_project_id = fields.iter().find_map(|entry| {
        if entry.get("field_name").and_then(Value::as_str) == Some("project") {
            entry
                .get("value")
                .and_then(Value::as_object)
                .and_then(|obj| obj.get("id"))
                .and_then(Value::as_i64)
        } else {
            None
        }
    });
    // Shotgun makes a new record's linked files before the record itself.
    let attachments = create_field_attachments(schema, transaction, entity, name, fields)?;
    // Read states are logged before the record they belong to.
    if let Some(field) = read_field {
        super::event_log::log_reading(
            schema,
            transaction,
            name,
            id,
            field,
            "read",
            initial_project_id,
        )?;
    }
    if name == "Note"
        && read_field.is_some()
        && fields.iter().any(|entry| {
            entry.get("field_name").and_then(Value::as_str) == Some("content")
                && entry.get("value").is_some_and(|value| !value.is_null())
        })
    {
        super::event_log::log_note_reread(schema, transaction, id, initial_project_id, true)?;
    }
    if name == "Reply"
        && let Some(note) = fields.iter().find_map(|entry| {
            (entry.get("field_name").and_then(Value::as_str) == Some("entity"))
                .then(|| entry.get("value"))
                .flatten()
                .filter(|value| value.get("type").and_then(Value::as_str) == Some("Note"))
                .and_then(|value| value.get("id").and_then(Value::as_i64))
        })
    {
        log_note_reread(schema, transaction, note)?;
    }
    if let Some(share) = &new_share {
        super::event_log::shares::log_share(schema, transaction, &share.describe(id, fields))?;
    }
    let new_entity_event =
        super::event_log::log_entity_new(schema, transaction, name, id, initial_project_id)?;
    if let Some(share) = &new_share {
        super::event_log::shares::log_share_count(
            schema,
            transaction,
            share.playlist,
            share.count_before,
            share.count_after,
        )?;
    }
    if name == "Project" {
        stamps::link_layout_project(entity, transaction, id)?;
    }
    update_with_rules(
        schema,
        transaction,
        &json!({"type":name, "id":id, "fields":fields, ATTACHMENTS_KEY: attachments}),
        true,
        check_permissions,
        rules,
    )
    .map_err(|error| create_update_fault(name, error))?;
    if matches!(name, "Note" | "Reply")
        && let Some(event_id) = new_entity_event
    {
        super::event_log::record_deferred_entity_activity(schema, transaction, event_id)?;
    }
    if name == "Page" {
        page::finish_create(schema, transaction, entity, id, &supplied)?;
    }
    super::activity::record_entity_links_after_create(schema, transaction, name, id)?;
    // The source records the caller as the updater even when a create supplies one.
    if supplied.contains("updated_by")
        && let Some((kind, actor_id)) = current_actor(transaction)?
        && let Some((type_column, id_column)) = entity
            .fields
            .get("updated_by")
            .and_then(|field| field.storage.entity_columns())
    {
        transaction.execute(
            &format!(
                "UPDATE {table} SET {} = ?1, {} = ?2 WHERE id = ?3",
                schema::quote(type_column),
                schema::quote(id_column)
            ),
            (kind, actor_id, id),
        )?;
    }
    validate_connection_links(schema, transaction, name, id)?;
    if matches!(name, "Ticket" | "Delivery") {
        stamps::update_numbered_display_name(entity, transaction, name, id)?;
    }
    if name == "Booking" {
        validate_booking_create(entity, transaction, id)?;
        if prefs.bookings_link_people_to_projects() {
            let new_pair = booking_user_project(entity, transaction, id)?;
            sync_booking_user_project(schema, transaction, None, new_pair)?;
        }
    }
    if name == "WorkDayRule" {
        let mode =
            schedule_mode.unwrap_or_else(|| super::schedule::RecalculateMode::site_default(&prefs));
        super::schedule::recalculate_rule_with_mode(schema, transaction, id, true, mode).map_err(
            |error| match super::schedule::failure_detail(&error) {
                Some(detail) => super::fault::crud_failure_with_uuid(
                    "create",
                    6,
                    format!("Create failed for [WorkDayRule]: {detail}"),
                ),
                None => error,
            },
        )?;
    }
    let result = project(
        schema,
        transaction,
        name,
        id,
        return_fields.clone(),
        false,
        if check_permissions {
            super::read::VisibilityMode::CreateResult
        } else {
            super::read::VisibilityMode::Internal
        },
    )?;
    // The source lists the new ID first, then requested and supplied fields, then the type.
    let mut ordered = serde_json::Map::new();
    ordered.insert("id".to_owned(), json!(id));
    for field_name in return_fields
        .iter()
        .filter(|name| !matches!(name.as_str(), "id" | "type"))
    {
        if let Some(value) = result.get(field_name.as_str()) {
            ordered.insert(field_name.clone(), value.clone());
        }
    }
    ordered.insert("type".to_owned(), json!(name));
    Ok(Value::Object(ordered))
}

/// List the values a new record of some types starts with that no schema default gives.
///
/// A Delivery is numbered and titled by its ID, a shared Playlist gets a
/// random link key and lets its viewer see Notes, a person must choose a
/// new password when first signing in, and a Page starts as an entity query
/// before it is made a canvas.
fn fixed_defaults(name: &str, id: i64) -> Result<Vec<(&'static str, SqlValue)>, ReadError> {
    let text = |value: &str| SqlValue::Text(value.to_owned());
    Ok(match name {
        "Delivery" => vec![
            ("delivery_number", SqlValue::Text(id.to_string())),
            ("title", SqlValue::Text(format!("New Delivery {id}"))),
        ],
        "HumanUser" | "ClientUser" => vec![("password_change_next_login", SqlValue::Integer(1))],
        "PlaylistShare" => vec![
            ("access_key", SqlValue::Text(stamps::access_key()?)),
            ("can_see_notes", SqlValue::Integer(1)),
            ("require_user_authentication", SqlValue::Integer(1)),
            ("cached_display_name", text("ERROR - No display_name")),
        ],
        "Page" => vec![
            ("page_type", text("entity_query")),
            ("ui_category", text("reports")),
        ],
        _ => Vec::new(),
    })
}

/// Return the field a type's `cached_display_name` copies when it is written.
pub(super) fn display_source(name: &str) -> Option<&'static str> {
    match name {
        "Tag" | "Department" | "Page" => Some("name"),
        "Reply" => Some("content"),
        "TimeLog" => Some("description"),
        "Attachment" => Some("display_name"),
        "LocalStorage" => Some("code"),
        "WorkDayRule" => Some("description"),
        _ if caches_identifier(name) => generated_identifier(name),
        _ => None,
    }
}

/// Read the display name an update reports when it lists `cached_display_name`
/// before the field that renames the record.
///
/// The source answers field by field, so the record still has its old name
/// there. Returns `None` when the stored name after the update is right.
fn earlier_display_name(
    entity: &schema::Entity,
    transaction: &Transaction<'_>,
    name: &str,
    id: i64,
    fields: &[Value],
) -> Result<Option<Value>, ReadError> {
    let position = |wanted: &str| {
        fields
            .iter()
            .position(|entry| entry.get("field_name").and_then(Value::as_str) == Some(wanted))
    };
    let display = entity
        .fields
        .get("cached_display_name")
        .and_then(|field| field.storage.scalar_column());
    let (Some(column), Some(asked), Some(renamed)) = (
        display,
        position("cached_display_name"),
        display_source(name).and_then(position),
    ) else {
        return Ok(None);
    };
    if asked > renamed {
        return Ok(None);
    }
    let text: Option<String> = transaction.query_row(
        &format!(
            "SELECT {} FROM {} WHERE id = ?1",
            schema::quote(column),
            schema::quote(name)
        ),
        [id],
        |row| row.get(0),
    )?;
    Ok(Some(json!(text)))
}

/// Return whether a type holds people whose first, last, and full names follow each other.
fn is_person(entity_type: &str) -> bool {
    matches!(entity_type, "HumanUser" | "ClientUser")
}

/// Return whether a type's `reply_content` always reads as [`NOTE_REPLY_CONTENT`].
fn has_reply_content(entity_type: &str) -> bool {
    matches!(entity_type, "Note" | "Ticket" | "Delivery")
}

/// Generate a stable UUID for records and entity references.
pub(super) fn generated_uuid(entity_type: &str, id: i64) -> String {
    let digest = Sha256::digest(format!("fake-sg:{entity_type}:{id}").as_bytes());
    let mut bytes = [0; 16];
    bytes.copy_from_slice(&digest[..16]);
    bytes[6] = (bytes[6] & 0x0f) | 0x50;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    format!(
        "{:08x}-{:04x}-{:04x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        u32::from_be_bytes(bytes[0..4].try_into().expect("fixed UUID byte range")),
        u16::from_be_bytes(bytes[4..6].try_into().expect("fixed UUID byte range")),
        u16::from_be_bytes(bytes[6..8].try_into().expect("fixed UUID byte range")),
        bytes[8],
        bytes[9],
        bytes[10],
        bytes[11],
        bytes[12],
        bytes[13],
        bytes[14],
        bytes[15]
    )
}

/// A person's names after a request, and how the request got there.
struct PersonNames {
    /// The column values to store, by field.
    values: Vec<(&'static str, SqlValue)>,
    /// Each name change an update makes, field by field.
    changes: Vec<Change>,
}

/// Work out a person's names before they are compared or stored.
///
/// HumanUsers and ClientUsers follow the same rules: writing `name` splits it
/// into a first and last name, writing either of those rebuilds `name`, and a
/// request with both applies its fields in order.
fn person_names(
    entity: &schema::Entity,
    kind: &str,
    transaction: &Transaction<'_>,
    id: i64,
    fields: &[Value],
    creating: bool,
) -> Result<Option<PersonNames>, ReadError> {
    let input = |name| -> Result<Option<&Value>, ReadError> {
        fields
            .iter()
            .find(|entry| entry.get("field_name").and_then(Value::as_str) == Some(name))
            .map(|entry| {
                entry
                    .get("value")
                    .ok_or_else(|| fault("Mutation field value is missing"))
            })
            .transpose()
    };
    let provided_name = input("name")?;
    let provided_first = input("firstname")?;
    let provided_last = input("lastname")?;
    if !creating && provided_name.is_none() && provided_first.is_none() && provided_last.is_none() {
        return Ok(None);
    }
    let method = if creating { "create" } else { "update" };
    for (name, value) in [
        ("name", provided_name),
        ("firstname", provided_first),
        ("lastname", provided_last),
    ] {
        if let Some(value) = value {
            let field = entity
                .fields
                .get(name)
                .ok_or_else(|| fault(format!("{kind}.{name} is unavailable")))?;
            validate_scalar_input(method, kind, name, &field.data_type, value)?;
        }
    }
    let column = |name: &str| {
        entity
            .fields
            .get(name)
            .and_then(|field| field.storage.scalar_column())
            .map(schema::quote)
            .ok_or_else(|| fault(format!("{kind}.{name} storage is unavailable")))
    };
    let [existing_first, existing_last, mut shown]: [Option<String>; 3] = transaction.query_row(
        &format!(
            "SELECT {}, {}, {} FROM {} WHERE id = ?1",
            column("firstname")?,
            column("lastname")?,
            column("name")?,
            schema::quote(kind)
        ),
        [id],
        |row| Ok([row.get(0)?, row.get(1)?, row.get(2)?]),
    )?;
    let normalized = |value: &Value| {
        value.as_str().and_then(normalized_text).map(|value| {
            value
                .chars()
                .map(|character| {
                    if character.is_alphabetic()
                        || unicode_general_category::get_general_category(character)
                            == unicode_general_category::GeneralCategory::DecimalNumber
                        || matches!(character, ' ' | '.' | '\'' | '@' | '-')
                    {
                        character
                    } else {
                        '-'
                    }
                })
                .collect::<String>()
        })
    };
    let (mut first, mut last) = (existing_first, existing_last);
    if creating && provided_name.is_none() {
        first = Some("New".to_owned());
        if provided_last.is_none() {
            let mut random = [0_u8; 5];
            getrandom::fill(&mut random).map_err(|error| ReadError::Internal(Box::new(error)))?;
            let suffix: String = random.iter().map(|byte| format!("{byte:02x}")).collect();
            last = Some(format!("User {suffix}"));
        }
    }
    let combined = |first: &Option<String>, last: &Option<String>| match (first, last) {
        (Some(first), Some(last)) => format!("{first} {last}"),
        (Some(name), None) | (None, Some(name)) => name.clone(),
        (None, None) => format!("Anonymous User #{id}"),
    };
    let mut changes = Vec::new();
    let mut full = None;
    for entry in fields {
        let value = entry.get("value").unwrap_or(&Value::Null);
        let (old_first, old_last) = (first.clone(), last.clone());
        // `name` is logged before the parts it sets, and after a part that changes it.
        let (cause, order) = match entry.get("field_name").and_then(Value::as_str) {
            Some("name") => {
                let Some(name) = normalized(value) else {
                    let detail = "undefined method 'split' for nil";
                    return Err(if creating {
                        super::fault::crud_failure_with_uuid(
                            "create",
                            6,
                            format!("Create failed for [{kind}]: {detail}"),
                        )
                    } else {
                        super::fault::crud_failure(
                            "update",
                            5,
                            format!("Update failed for [{kind}.name]: {detail}"),
                        )
                    });
                };
                let parts: Vec<_> = name.split_whitespace().collect();
                (first, last) = if let [only] = parts[..] {
                    (Some(only.to_owned()), None)
                } else {
                    (
                        Some(parts[..parts.len() - 1].join(" ")),
                        Some(parts[parts.len() - 1].to_owned()),
                    )
                };
                full = Some(name);
                ("name", ["name", "firstname", "lastname"])
            }
            Some("firstname") => {
                first = normalized(value);
                full = None;
                ("firstname", ["firstname", "lastname", "name"])
            }
            Some("lastname") => {
                last = normalized(value);
                full = None;
                ("lastname", ["lastname", "firstname", "name"])
            }
            _ => continue,
        };
        let name = full.clone().unwrap_or_else(|| combined(&first, &last));
        for field in order {
            let (old, new) = match field {
                "name" => (json!(shown), json!(name)),
                "firstname" => (json!(old_first), json!(first)),
                _ => (json!(old_last), json!(last)),
            };
            if old != new {
                changes.push(Change {
                    cause,
                    field,
                    old,
                    new,
                    renamed: Some(name.clone()),
                });
            }
        }
        shown = Some(name);
    }
    let name = full.unwrap_or_else(|| combined(&first, &last));
    let mut values = vec![
        ("name", SqlValue::Text(name.clone())),
        ("firstname", first.map_or(SqlValue::Null, SqlValue::Text)),
        ("lastname", last.map_or(SqlValue::Null, SqlValue::Text)),
    ];
    if entity
        .fields
        .get("cached_display_name")
        .and_then(|field| field.storage.scalar_column())
        .is_some()
    {
        values.push(("cached_display_name", SqlValue::Text(name)));
    }
    Ok(Some(PersonNames { values, changes }))
}

/// Store the column values collected so far and report whether any of them changed.
fn flush_assignments(
    transaction: &Transaction<'_>,
    name: &str,
    id: i64,
    assignments: &mut Vec<String>,
    changed_columns: &mut Vec<String>,
    values: &mut Vec<SqlValue>,
) -> Result<bool, ReadError> {
    if assignments.is_empty() {
        return Ok(false);
    }
    let compared = values.clone();
    values.push(SqlValue::Integer(id));
    values.extend(compared);
    let rows = transaction.execute(
        &format!(
            "UPDATE {} SET {} WHERE id = ? AND ({})",
            schema::quote(name),
            assignments.join(", "),
            changed_columns
                .iter()
                .map(|column| format!("{column} IS NOT ?"))
                .collect::<Vec<_>>()
                .join(" OR ")
        ),
        params_from_iter(values.iter()),
    )?;
    assignments.clear();
    changed_columns.clear();
    values.clear();
    Ok(rows != 0)
}

/// Update a record as a JSON-RPC request would; see [`update_with_rules`].
fn update(
    schema: &Schema,
    transaction: &Transaction<'_>,
    params: &Value,
    creating: bool,
    check_permissions: bool,
) -> Result<Value, ReadError> {
    update_with_rules(
        schema,
        transaction,
        params,
        creating,
        check_permissions,
        ValueRules::Rpc,
    )
}

/// Update supported scalar and single-entity fields and return their stored values.
///
/// `creating` fills in a record that was just made.
fn update_with_rules(
    schema: &Schema,
    transaction: &Transaction<'_>,
    params: &Value,
    creating: bool,
    check_permissions: bool,
    rules: ValueRules,
) -> Result<Value, ReadError> {
    let method = if creating { "create" } else { "update" };
    let prefs = SitePreferences::load(transaction)?;
    // A create already translated `tag_list` before handing its fields here.
    let (translated, tag_list) = if creating {
        (params.clone(), false)
    } else {
        translate_tag_list(schema, transaction, params, &prefs)?
    };
    let params = &clear_empty_dates(schema, translated);
    let (name, entity) = request_entity(schema, &prefs, method, params)?;
    let id = request_id(method, params)?;
    let fields = params
        .get("fields")
        .and_then(Value::as_array)
        .filter(|fields| creating || !fields.is_empty())
        .ok_or_else(|| {
            fault(format!(
                "API {method}() invalid/missing array 'fields':\n{}",
                super::read::ruby_value(params)
            ))
        })?;
    if !creating {
        validate_fields(schema, method, name, entity, fields, rules)?;
    }
    let exists: bool = transaction.query_row(
        &format!(
            "SELECT EXISTS(SELECT 1 FROM {} WHERE id = ?1)",
            schema::quote(name)
        ),
        [id],
        |row| row.get(0),
    )?;
    if !exists {
        return Err(missing_record_fault("update", name, id));
    }
    let permissions = if check_permissions {
        super::permissions::ReadPermissions::load(schema, transaction)?
    } else {
        None
    };
    if !creating && let Some(permissions) = &permissions {
        permissions.check_update(schema, transaction, name, id, fields)?;
    }
    if !creating && name == "SavedFilter" && is_retired(transaction, name, id)? {
        return Err(fault(
            "API update() CRUD ERROR #18: Entity can not be accessed by this user.",
        ));
    }
    let person_names = if is_person(name) {
        person_names(entity, name, transaction, id, fields, creating)?
    } else {
        None
    };
    let phase_before = if name == "Phase" && !creating {
        Some(phase::phase_dates(entity, transaction, id)?)
    } else {
        None
    };
    let earlier_display_name = if creating {
        None
    } else {
        earlier_display_name(entity, transaction, name, id, fields)?
    };
    let contract_before = if name == "Contract" {
        Some(contract_values(entity, transaction, id)?)
    } else {
        None
    };
    let booking_before_pair = if name == "Booking" && !creating {
        booking_user_project(entity, transaction, id)?
    } else {
        None
    };
    // Shotgun moves the downstream Task after each field of a dependency it writes,
    // and REST writes a Task's schedule fields as separately as any others.
    let field_by_field = name == "TaskDependency" || name == "Task" && rules != ValueRules::Rpc;
    if field_by_field && !creating && fields.len() > 1 {
        if name == "Task" {
            super::schedule::check_milestone(transaction, fields)?;
        }
        let mut result = serde_json::Map::new();
        for entry in fields {
            let mut single = params.clone();
            single["fields"] = json!([entry]);
            if let Value::Object(part) = update_with_rules(
                schema,
                transaction,
                &single,
                false,
                check_permissions,
                rules,
            )? {
                result.extend(part);
            }
        }
        return Ok(Value::Object(result));
    }
    // Checks and the events of a new record's connections need its Project.
    let owner_project_id = if creating || prefs.enable_projects_checks_on_entity_field_updates() {
        effective_project_id(entity, transaction, name, id, fields)?
    } else {
        None
    };
    let booking_dates = if name == "Booking"
        && !creating
        && fields.iter().any(|entry| {
            matches!(
                entry.get("field_name").and_then(Value::as_str),
                Some("start_date" | "end_date")
            )
        }) {
        Some(booking_date_values(entity, transaction, id)?)
    } else {
        None
    };
    let smart_cut = if name == "Shot"
        && (creating
            || fields.iter().any(|entry| {
                entry
                    .get("field_name")
                    .and_then(Value::as_str)
                    .is_some_and(super::smart_cut::is_cut_field)
            })) {
        super::smart_cut::snapshot(entity, transaction, id)?
    } else {
        None
    };
    let has_field = |wanted: &str| {
        fields
            .iter()
            .any(|entry| entry.get("field_name").and_then(Value::as_str) == Some(wanted))
    };
    let mut task_write = if name == "Task" {
        let place = super::schedule::Place {
            schema,
            entity,
            transaction,
            id,
        };
        Some(task_schedule::TaskWrite::new(
            place, fields, creating, rules,
        )?)
    } else {
        None
    };
    let mut time_log_before =
        if name == "TimeLog" && !creating && (has_field("entity") || has_field("duration")) {
            Some(super::time_log::Tracker::before(schema, transaction, id)?)
        } else {
            None
        };
    if name == "PlaylistShare" && !creating {
        super::event_log::shares::log_share_update(schema, transaction, id, fields)?;
    }
    let mut read_states = Vec::new();
    // A Reply that keeps its text leaves its Note's read state alone.
    let mut reread_parent = name == "Reply";
    if !creating {
        read_states = reading::apply_read_states(schema, transaction, entity, name, id, fields)?;
        if reread_parent && has_field("content") {
            reread_parent = false;
            for entry in fields {
                reread_parent |=
                    reading::changes_text(entity, transaction, name, id, entry, "content")?;
            }
        }
        if reread_parent && let Some(note) = reply_note(entity, transaction, id)? {
            log_note_reread(schema, transaction, note)?;
        }
    }
    // Attachments made for this write's URL fields, linked once its events are logged.
    let mut url_attachments = Vec::new();
    let capture = |fields: &[Value], stage| {
        super::event_log::capture_before(schema, transaction, entity, name, id, fields, stage)
    };
    let mut event_snapshot = if creating && name == "Task" {
        // What comes after its upstream links is logged separately.
        let first = &fields[..task_schedule::fields_before_links(fields)];
        capture(first, Stage::Create)?
    } else if creating {
        capture(fields, Stage::Create)?
    } else {
        capture(fields, Stage::Update)?
    };
    if let Some(snapshot) = &mut event_snapshot {
        for change in read_states {
            snapshot.report(change.field, vec![change]);
        }
    }
    // Writing an entity's template link may apply the template once the write is done.
    let template_before = if has_field("task_template") {
        Some(task_template::current_template(
            entity,
            transaction,
            name,
            id,
        )?)
    } else {
        None
    };
    let mut assignments = Vec::new();
    let mut changed_columns = Vec::new();
    let mut values = Vec::new();
    let mut return_fields = Vec::new();
    let mut changed = false;
    let mut script_key_digest = None;
    let mut playlist_lock = if name == "Playlist" && !creating {
        playlist_lock_state(entity, transaction, id)?
    } else {
        None
    };
    for (position, entry) in fields.iter().enumerate() {
        if !creating
            && let Some(permissions) = &permissions
            && permissions.has_update_condition(name, entry)?
        {
            transaction.execute_batch("SAVEPOINT _fake_sg_update_condition")?;
            if !assignments.is_empty() {
                let mut pending = values.clone();
                pending.push(SqlValue::Integer(id));
                transaction.execute(
                    &format!(
                        "UPDATE {} SET {} WHERE id = ?",
                        schema::quote(name),
                        assignments.join(", ")
                    ),
                    params_from_iter(&pending),
                )?;
            }
            let result = permissions.check_update_condition(schema, transaction, name, id, entry);
            transaction.execute_batch(
                "ROLLBACK TO _fake_sg_update_condition; RELEASE _fake_sg_update_condition",
            )?;
            result?;
        }
        let field_name = entry
            .get("field_name")
            .and_then(Value::as_str)
            .ok_or_else(|| fault("Mutation field name must be a string"))?;
        let value = entry
            .get("value")
            .ok_or_else(|| fault("Mutation field value is missing"))?;
        if !creating
            && name == "Phase"
            && matches!(field_name, "code" | "start_date" | "end_date")
            && value.as_str().and_then(normalized_text).is_none()
            && (value.is_null() || value.is_string())
        {
            return Err(phase::required_fault(field_name));
        }
        if !creating && requires_project(name) && field_name == "project" && value.is_null() {
            return Err(missing_update_project_fault(name));
        }
        if (name != "Task" && generated_identifier(name) == Some(field_name)
            || name == "Department" && field_name == "name"
            || name == "Step" && field_name == "short_name")
            && (value.is_null()
                || value
                    .as_str()
                    .is_some_and(|text| normalized_text(text).is_none()))
        {
            return Err(empty_identifier_fault(creating, name, field_name));
        }
        if !creating
            && matches!(
                (name, field_name),
                ("ApiUser", "firstname") | ("LocalStorage", "code")
            )
            && (value.is_null()
                || value
                    .as_str()
                    .is_some_and(|text| normalized_text(text).is_none()))
        {
            return Err(empty_identifier_fault(creating, name, field_name));
        }
        if !creating
            && (name, field_name) == ("HumanUser", "login")
            && (value.is_null()
                || value
                    .as_str()
                    .is_some_and(|text| normalized_text(text).is_none()))
        {
            return Err(super::fault::crud_failure(
                "update",
                5,
                "Update failed for [HumanUser.login]: Login can't be blank\nLogin is too short (minimum is 1 characters)".to_owned(),
            ));
        }
        let field = entity.fields.get(field_name).ok_or_else(|| {
            fault(format!(
                "API {method}() {name}.{field_name} doesn't exist:\n{}",
                super::read::ruby_value(entry)
            ))
        })?;
        // Filmstrips can only be cleared along with the image; the source drops this quietly.
        if !creating
            && field_name == "filmstrip_image"
            && value.is_null()
            && matches!(field.data_type, FieldType::Image(_))
        {
            continue;
        }
        if creating
            && name == "WorkDayRule"
            && matches!(field_name, "day_of_week" | "precedence")
            && value.is_null()
        {
            return Err(fault(format!("WorkDayRule.{field_name} cannot be null")));
        }
        if name == "TaskDependency" && field_name == "dependency_type" {
            super::dependency::validate_type(creating, value)?;
        }
        // A locked Playlist only accepts lock changes and per-user fields, in field order.
        if let Some((locked, code)) = playlist_lock.as_mut() {
            if field_name == "locked" {
                *locked = value.as_bool().unwrap_or(false);
            } else if *locked && super::user_state::kind(name, field_name).is_none() {
                return Err(super::fault::crud_failure(
                    "update",
                    105,
                    format!("The Playlist {code} is locked, so it can not be changed."),
                ));
            }
        }
        if name == "Task" && field_name == "splits" {
            if let Some(task) = &mut task_write {
                task.set_field(field_name, value)?;
            }
            return_fields.push(field_name.to_owned());
            continue;
        }
        if let Some(kind) = super::user_state::kind(name, field_name) {
            let flagged = match kind {
                super::user_state::Kind::ReadState => {
                    if let Some(text) = value.as_str()
                        && !matches!(text, "read" | "unread")
                    {
                        return Err(invalid_choice(
                            creating,
                            name,
                            field_name,
                            &format!(
                                "'{text}' is not a valid list value. Valid list values: 'read', 'unread'."
                            ),
                        ));
                    }
                    Some(value.as_str() != Some("unread"))
                }
                super::user_state::Kind::Favorite => value.as_bool(),
                super::user_state::Kind::LastAccessed if value.is_null() => None,
                super::user_state::Kind::LastAccessed => {
                    return Err(illegal_link(name, field_name));
                }
            };
            // An update's read states were set before its other fields.
            if let Some(flagged) = flagged
                && (creating || kind != super::user_state::Kind::ReadState)
            {
                let was = super::user_state::is_set(transaction, name, id, field_name)?;
                super::user_state::set(transaction, name, id, field_name, flagged)?;
                // Shotgun only logs a favorite when it becomes one.
                if kind == super::user_state::Kind::Favorite
                    && !was
                    && super::user_state::is_set(transaction, name, id, field_name)?
                    && let Some(snapshot) = &mut event_snapshot
                {
                    let field = "current_user_favorite";
                    snapshot.report(
                        field,
                        vec![Change {
                            cause: field,
                            field,
                            old: json!(false),
                            new: json!(true),
                            renamed: None,
                        }],
                    );
                }
            }
            return_fields.push(field_name.to_owned());
            continue;
        }
        if matches!(field.data_type, FieldType::MultiEntity(_)) {
            let old_task_assignees = if name == "Task" && field_name == "task_assignees" {
                if creating {
                    Some(BTreeSet::new())
                } else {
                    Some(super::follow::linked_human_users(
                        schema,
                        transaction,
                        "Task",
                        id,
                        "task_assignees",
                    )?)
                }
            } else {
                None
            };
            let note_tasks = !creating && (name, field_name) == ("Note", "tasks");
            let old_note_tasks = if note_tasks {
                read_multi_links(schema, transaction, name, id, field_name)?.unwrap_or_default()
            } else {
                Vec::new()
            };
            let link = || {
                update_multi(
                    schema,
                    transaction,
                    name,
                    id,
                    field,
                    entry,
                    method,
                    &prefs,
                    owner_project_id,
                    permissions.as_ref(),
                )
            };
            // A new Task is saved once it is linked to its upstream Tasks.
            let saves = creating
                && name == "Task"
                && position == task_schedule::fields_before_links(fields);
            // Fields listed earlier, such as `pinned`, decide how the links move the Task.
            if name == "Task" && (!creating || saves) {
                changed |= flush_assignments(
                    transaction,
                    name,
                    id,
                    &mut assignments,
                    &mut changed_columns,
                    &mut values,
                )?;
            }
            let later = if saves {
                super::time_log::refresh_estimate(schema, transaction, id)?;
                Some(capture(&fields[position..], Stage::Rest)?)
            } else {
                None
            };
            let mut connections = Vec::new();
            // An update logs new connections with the field, not when they are made.
            let field_changed = match &mut event_snapshot {
                Some(snapshot) if !creating => {
                    let (changed, connections) = super::event_log::hold(link)?;
                    snapshot.add_connections(field_name, connections);
                    changed
                }
                _ if saves => {
                    let (changed, events) = super::event_log::hold(link)?;
                    connections = events;
                    changed
                }
                _ => link()?,
            };
            changed |= field_changed;
            if note_tasks {
                let mut tasks = read_multi_links(schema, transaction, name, id, field_name)?
                    .unwrap_or_default();
                tasks.retain(|task| !old_note_tasks.contains(task));
                if let Some((before, after, events)) =
                    link_note_task_parents(schema, transaction, id, &tasks, method)?
                {
                    changed = true;
                    if let Some(snapshot) = &mut event_snapshot {
                        snapshot.add_implied(field_name, "note_links", before, after, events);
                    }
                }
            }
            // New assignees lay a Task out again even when they are the same ones.
            if field_name == "task_assignees"
                && let Some(task) = &mut task_write
                && (!creating || task.is_saved())
            {
                let place = super::schedule::Place {
                    schema,
                    entity,
                    transaction,
                    id,
                };
                let (moved, events) =
                    super::event_log::hold(|| task_schedule::follow_assignees(place, false))?;
                task.mark_changed(moved);
                match &mut event_snapshot {
                    Some(snapshot) if !creating => snapshot.add_moves(field_name, events),
                    _ => super::event_log::log_held(schema, transaction, events)?,
                }
            }
            if let Some(old_users) = old_task_assignees {
                let new_users = super::follow::linked_human_users(
                    schema,
                    transaction,
                    "Task",
                    id,
                    "task_assignees",
                )?;
                for user_id in &new_users {
                    super::follow::add_follow(transaction, *user_id, "Task", id)?;
                }
                for user_id in old_users.difference(&new_users) {
                    super::follow::remove_follow(transaction, *user_id, "Task", id)?;
                }
            } else if name == "Note" && matches!(field_name, "addressings_to" | "addressings_cc") {
                for user_id in
                    super::follow::linked_human_users(schema, transaction, "Note", id, field_name)?
                {
                    super::follow::add_follow(transaction, user_id, "Note", id)?;
                }
            }
            if name == "Task"
                && matches!(field_name, "upstream_tasks" | "downstream_tasks")
                && field_changed
                && super::dependency::causes_loop(schema, transaction, id)?
            {
                return Err(super::fault::crud_failure(
                    "update",
                    5,
                    format!(
                        "Update failed for [Task.{field_name}]: {}",
                        super::dependency::LOOP
                    ),
                ));
            }
            if let (Some(later), Some(task)) = (later, &mut task_write) {
                let links = read_multi_links(schema, transaction, name, id, field_name)?
                    .unwrap_or_default();
                let earlier = std::mem::replace(&mut event_snapshot, later);
                task.save_links(links.len(), connections, earlier)?;
            }
        } else if matches!(field.data_type, FieldType::Entity(_)) {
            if creating
                && name == "Attachment"
                && field_name == "local_storage"
                && value.is_null()
                && fields.iter().any(|entry| {
                    entry.get("field_name").and_then(Value::as_str) == Some("this_file")
                        && entry.get("value").is_some_and(super::url::is_local)
                })
            {
                return_fields.push(field_name.to_owned());
                continue;
            }
            if name == "PublishedFile" && field_name == "path_cache_storage" {
                // The stored path decides this link once every field is written.
                return_fields.push(field_name.to_owned());
                continue;
            }
            let (kind_column, id_column) = field
                .storage
                .entity_columns()
                .ok_or_else(|| fault("Entity field has no stored reference"))?;
            let (kind, target_id) = if value.is_null() {
                (SqlValue::Null, SqlValue::Null)
            } else {
                let (kind, target_id) = entity_hash(schema, method, value)?;
                if let Some(detail) = link_type_error(method, name, field_name, field, kind, false)?
                {
                    return Err(super::fault::crud_failure(
                        "update",
                        5,
                        format!("Update failed for [{name}.{field_name}]: {detail}"),
                    ));
                }
                if target_id <= 0 {
                    return Err(illegal_link(name, field_name));
                }
                let exists: bool = transaction.query_row(
                    &format!(
                        "SELECT EXISTS(SELECT 1 FROM {} WHERE id = ?1)",
                        schema::quote(kind)
                    ),
                    [target_id],
                    |row| row.get(0),
                )?;
                let retired: bool = transaction.query_row(
                    "SELECT EXISTS(SELECT 1 FROM _fake_sg_retired_entities WHERE entity_type = ?1 AND entity_id = ?2)",
                    (kind, target_id),
                    |row| row.get(0),
                )?;
                // Creation accepts a retired project, which then reads as empty.
                if !exists || retired && !(creating && field_name == "project") {
                    return Err(illegal_link(name, field_name));
                }
                if prefs.enable_projects_checks_on_entity_field_updates() {
                    validate_cross_project_link(
                        schema,
                        transaction,
                        name,
                        owner_project_id,
                        field_name,
                        kind,
                        target_id,
                    )?;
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
            changed_columns.extend([schema::quote(kind_column), schema::quote(id_column)]);
            values.extend([kind, target_id]);
        } else {
            let column = field
                .storage
                .scalar_column()
                .ok_or_else(|| fault(format!("Updating {name}.{field_name} is not implemented")))?;
            validate_scalar_input(method, name, field_name, &field.data_type, value)?;
            validate_integer_storage_range(creating, name, field_name, &field.data_type, value)?;
            if name == "Status" && field_name == "code" {
                validate_status_code(entity, transaction, id, value)?;
            }
            validate_text_length_limit(creating, name, field_name, &field.data_type, value)?;
            validate_no_null_byte(creating, name, field_name, &field.data_type, value)?;
            // Display names are computed, so the source ignores supplied values.
            if field_name == "cached_display_name"
                || has_reply_content(name) && field_name == "reply_content"
                || smart_cut.is_some() && super::smart_cut::is_smart_field(field_name)
            {
                return_fields.push(field_name.to_owned());
                continue;
            }
            if matches!(name, "Note" | "Reply") && field_name == "publish_status" {
                validate_publish_status(transaction, creating, name, column, id, value)?;
            }
            if !creating
                && name == "Booking"
                && matches!(field_name, "start_date" | "end_date")
                && value.is_null()
            {
                return Err(super::fault::crud_failure(
                    "update",
                    5,
                    format!(
                        "Update failed for [Booking.{field_name}]: Invalid properties for new Booking: {field_name} is required."
                    ),
                ));
            }
            if person_names.is_some()
                && matches!(
                    field_name,
                    "name" | "firstname" | "lastname" | "cached_display_name"
                )
            {
                return_fields.push(field_name.to_owned());
                continue;
            }
            if let (FieldType::List(metadata), Some(text)) = (&field.data_type, value.as_str())
                && !text.chars().all(char::is_whitespace)
                && let Some(choices) = metadata.valid_values()?
                && !choices.contains(&text)
            {
                let choices = quoted_choices(&choices);
                return Err(invalid_choice(
                    creating,
                    name,
                    field_name,
                    &format!("'{text}' is not a valid list value. Valid list values: {choices}."),
                ));
            }
            if let (FieldType::StatusList(metadata), Some(text)) =
                (&field.data_type, value.as_str())
                && !text.chars().all(char::is_whitespace)
                && let Some(choices) = metadata.valid_values()?
            {
                let hidden = metadata.hidden_values()?.unwrap_or_default();
                if !choices.contains(&text) && !hidden.contains(&text) {
                    let choices = quoted_choices(&choices);
                    return Err(invalid_choice(
                        creating,
                        name,
                        field_name,
                        &format!("'{text}' is not a valid status. Valid statuses: {choices}."),
                    ));
                }
            }
            let sql_value = if matches!(field.data_type, FieldType::DateTime(_)) && !value.is_null()
            {
                datetime_value(transaction, name, field_name, value)?
            } else if matches!(field.data_type, FieldType::EntityType(_)) {
                entity_type_value(schema, method, name, field_name, value)?
            } else if matches!(field.data_type, FieldType::Url(_)) && !value.is_null() {
                let stored: Option<String> = transaction.query_row(
                    &format!(
                        "SELECT {} FROM {} WHERE id = ?1",
                        schema::quote(column),
                        schema::quote(name)
                    ),
                    [id],
                    |row| row.get(0),
                )?;
                let mut existing: Option<Value> = stored
                    .as_deref()
                    .map(serde_json::from_str)
                    .transpose()
                    .map_err(|_| fault(format!("Invalid stored URL for {field_name:?}")))?;
                if let Some(existing) = &mut existing {
                    let object = existing
                        .as_object_mut()
                        .ok_or_else(|| fault(format!("Invalid stored URL for {field_name:?}")))?;
                    // The linked Attachment is not part of what a request compares with.
                    object.remove("type");
                    object.remove("id");
                }
                let local = super::url::is_local(value);
                let explicit_storage = if local && name == "Attachment" && field_name == "this_file"
                {
                    let supplied = fields.iter().find_map(|entry| {
                        (entry.get("field_name").and_then(Value::as_str) == Some("local_storage"))
                            .then(|| entry.get("value"))
                            .flatten()
                    });
                    match supplied {
                        None | Some(Value::Null) => None,
                        Some(storage) => {
                            if storage.get("type").and_then(Value::as_str) != Some("LocalStorage") {
                                return Err(illegal_link(name, "local_storage"));
                            }
                            Some(
                                storage
                                    .get("id")
                                    .and_then(Value::as_i64)
                                    .ok_or_else(|| illegal_link(name, "local_storage"))?,
                            )
                        }
                    }
                } else {
                    None
                };
                let normalized = if local {
                    super::url::local_value(schema, transaction, value, explicit_storage, method)?
                } else {
                    web_url_value(value, existing.as_ref(), method)?
                };
                let SqlValue::Text(serialized) = normalized else {
                    return Err(fault("Invalid normalized web URL"));
                };
                let mut url: Value = serde_json::from_str(&serialized)
                    .map_err(|error| ReadError::Internal(Box::new(error)))?;
                let unchanged = !local && existing.as_ref() == Some(&url);
                if name == "Attachment" && field_name == "this_file" {
                    let object = url
                        .as_object_mut()
                        .ok_or_else(|| fault("Invalid normalized web URL"))?;
                    object.insert("type".to_owned(), json!("Attachment"));
                    object.insert("id".to_owned(), json!(id));
                    if local && explicit_storage.is_none() {
                        let (kind, storage_id) = entity
                            .fields
                            .get("local_storage")
                            .and_then(|field| field.storage.entity_columns())
                            .ok_or_else(|| {
                                fault("Attachment local storage field is unavailable")
                            })?;
                        let target_id = url
                            .get("local_storage")
                            .and_then(|storage| storage.get("id"))
                            .and_then(Value::as_i64)
                            .ok_or_else(|| fault("Local URL storage identity is unavailable"))?;
                        assignments.extend([
                            format!("{} = ?", schema::quote(kind)),
                            format!("{} = ?", schema::quote(storage_id)),
                        ]);
                        changed_columns.extend([schema::quote(kind), schema::quote(storage_id)]);
                        values.extend([
                            SqlValue::Text("LocalStorage".to_owned()),
                            SqlValue::Integer(target_id),
                        ]);
                    }
                } else if !unchanged {
                    let attachment = match params
                        .get(ATTACHMENTS_KEY)
                        .and_then(|made| made.get(field_name))
                        .and_then(Value::as_i64)
                        .filter(|_| creating)
                    {
                        Some(attachment) => attachment,
                        None => {
                            // An update logs the file with the field, not when it is made.
                            let (attachment, events) = super::event_log::hold(|| {
                                create_url_attachment(
                                    schema,
                                    transaction,
                                    if local { value } else { &url },
                                )
                            })?;
                            match &mut event_snapshot {
                                Some(snapshot) if !creating => {
                                    snapshot.add_file(field_name, events);
                                }
                                _ => super::event_log::log_held(schema, transaction, events)?,
                            }
                            attachment
                        }
                    };
                    url_attachments.push(attachment);
                    let object = url
                        .as_object_mut()
                        .ok_or_else(|| fault("Invalid normalized web URL"))?;
                    object.insert("type".to_owned(), json!("Attachment"));
                    object.insert("id".to_owned(), json!(attachment));
                    changed = true;
                }
                if unchanged {
                    SqlValue::Text(stored.ok_or_else(|| fault("Stored web URL is unavailable"))?)
                } else {
                    SqlValue::Text(url.to_string())
                }
            } else if matches!(field.data_type, FieldType::Serializable(_)) {
                serializable_value(name, field_name, value)?
            } else if matches!(field.data_type, FieldType::Color(_)) {
                color_value(method, name, field_name, value)?
            } else if matches!(field.data_type, FieldType::Jsonb(_)) {
                jsonb_value(creating, name, field_name, value)?
            } else if matches!(field.data_type, FieldType::Footage(_)) {
                footage_value(creating, name, field_name, value, prefs.frames_per_foot())?
            } else if matches!(field.data_type, FieldType::Password(_)) {
                let Some(password) = password_value(creating, name, field_name, value)? else {
                    return_fields.push(field_name.to_owned());
                    continue;
                };
                password
            } else if super::json_text::is_json_text_field(name, field_name) {
                super::json_text::stored_value(creating, name, field_name, value)?
            } else if crate::credentials::is_script_key(name, field_name) {
                let Some((key, digest)) = script_key_value(creating, value)? else {
                    return_fields.push(field_name.to_owned());
                    continue;
                };
                script_key_digest = digest;
                key
            } else {
                scalar_value(&field.data_type, value)?
            };
            if let SqlValue::Real(number) = &sql_value
                && matches!(
                    field.data_type,
                    FieldType::Float(_) | FieldType::Currency(_)
                )
                && field
                    .data_type
                    .metadata()
                    .javascript_property("field_type")?
                    == Some(&json!("dynamic"))
            {
                let limit = if matches!(field.data_type, FieldType::Currency(_)) {
                    1e13
                } else {
                    1e9
                };
                if number.abs() >= limit {
                    return Err(decimal_overflow_fault(creating, name, field_name));
                }
            }
            // An update's schedule fields are applied once the rest is written, and a new
            // Task keeps them, and its pin, until it is saved.
            if name == "Task"
                && (super::schedule::is_schedule_field(entity, field_name)
                    || creating && field_name == "pinned")
            {
                if let Some(task) = &mut task_write {
                    task.set_field(field_name, value)?;
                }
                return_fields.push(field_name.to_owned());
                continue;
            }
            let stamps = stamps::fields_stamped_by(name, field_name).filter(|_| !creating);
            if stamps.is_some() {
                // The stamps replace what the request set earlier.
                changed |= flush_assignments(
                    transaction,
                    name,
                    id,
                    &mut assignments,
                    &mut changed_columns,
                    &mut values,
                )?;
            }
            assignments.push(format!("{} = ?", schema::quote(column)));
            changed_columns.push(schema::quote(column));
            values.push(sql_value);
            if let Some(stamps) = stamps {
                let (stamped, mut changes) =
                    stamps::stamp_update(schema, entity, transaction, (name, id), stamps, || {
                        flush_assignments(
                            transaction,
                            name,
                            id,
                            &mut assignments,
                            &mut changed_columns,
                            &mut values,
                        )
                    })?;
                changed |= stamped;
                if let Some(snapshot) = &mut event_snapshot {
                    for change in &changes[1..] {
                        snapshot.overwritten(field_name, change.field, &change.old, &change.new);
                    }
                    changes.retain(|change| change.old != change.new);
                    snapshot.report(field_name, changes);
                }
            }
            if name == "Task" && field_name == "pinned" {
                changed |= flush_assignments(
                    transaction,
                    name,
                    id,
                    &mut assignments,
                    &mut changed_columns,
                    &mut values,
                )?;
                let place = super::schedule::Place {
                    schema,
                    entity,
                    transaction,
                    id,
                };
                let ((), events) = super::event_log::hold(|| task_schedule::follow_pin(place))?;
                if let Some(snapshot) = &mut event_snapshot {
                    snapshot.add_moves(field_name, events);
                }
            }
            if field_name == "image"
                && matches!(field.data_type, FieldType::Image(_))
                && value.is_null()
                && let Some(filmstrip) = entity.fields.get("filmstrip_image")
                && matches!(filmstrip.data_type, FieldType::Image(_))
                && let Some(column) = filmstrip.storage.scalar_column()
            {
                assignments.push(format!("{} = ?", schema::quote(column)));
                changed_columns.push(schema::quote(column));
                values.push(SqlValue::Null);
            }
            if display_source(name) == Some(field_name)
                && let Some(display) = entity
                    .fields
                    .get("cached_display_name")
                    .and_then(|field| field.storage.scalar_column())
            {
                assignments.push(format!("{} = ?", schema::quote(display)));
                changed_columns.push(schema::quote(display));
                let display_value = scalar_value(&field.data_type, value)?;
                values.push(match (name, display_value) {
                    ("Task", SqlValue::Null) => SqlValue::Text("-".to_owned()),
                    ("WorkDayRule", SqlValue::Null) => SqlValue::Text("Work Day Rule".to_owned()),
                    (_, value) => value,
                });
            }
        }
        return_fields.push(field_name.to_owned());
    }
    if let Some(names) = person_names {
        if !creating && let Some(snapshot) = &mut event_snapshot {
            snapshot.report_all(&["name", "firstname", "lastname"], names.changes);
        }
        for (field_name, value) in names.values {
            if matches!(field_name, "firstname" | "lastname")
                && let SqlValue::Text(text) = &value
                && text.chars().count() > 40
            {
                let reported = if fields.iter().any(|entry| {
                    entry.get("field_name").and_then(Value::as_str) == Some(field_name)
                }) {
                    field_name
                } else {
                    "name"
                };
                return Err(varchar_length_fault(creating, name, reported, 40));
            }
            let column = entity
                .fields
                .get(field_name)
                .and_then(|field| field.storage.scalar_column())
                .ok_or_else(|| fault(format!("{name}.{field_name} storage is unavailable")))?;
            assignments.push(format!("{} = ?", schema::quote(column)));
            changed_columns.push(schema::quote(column));
            values.push(value);
        }
    }
    changed |= flush_assignments(
        transaction,
        name,
        id,
        &mut assignments,
        &mut changed_columns,
        &mut values,
    )?;
    if let Some(state) = smart_cut {
        super::smart_cut::apply(entity, transaction, id, fields, state)?;
    }
    if creating && name == "Playlist" && has_field("locked") {
        changed |= record_playlist_lock(entity, transaction, id)?;
    }
    if creating && name == "Version" && has_field("client_approved") {
        changed |= stamps::stamp_client_approval(entity, transaction, id, false)?;
    }
    if name == "PublishedFile" && (has_field("path") || has_field("path_cache_storage")) {
        stamps::follow_local_path(entity, transaction, id, fields)?;
    }
    if matches!(name, "Ticket" | "Delivery") && has_field("title") {
        stamps::update_numbered_display_name(entity, transaction, name, id)?;
    }
    if name == "Phase" {
        let changes = match phase_before {
            Some(before) => {
                let (changes, moved) =
                    phase::finish_update(entity, transaction, id, fields, before)?;
                changed |= moved;
                changes
            }
            None => phase::finish_create(entity, transaction, id, fields)?,
        };
        if let Some(snapshot) = &mut event_snapshot {
            snapshot.report_all(&["start_date", "end_date", "milestone"], changes);
        }
    }
    if name == "Task" && (creating || has_field("est_in_mins")) {
        super::time_log::refresh_estimate(schema, transaction, id)?;
    }
    if name == "Note" {
        update_note_display_name(entity, transaction, id)?;
    }
    if reread_parent {
        mark_reply_note_read(entity, transaction, id, creating)?;
    }
    if name == "Attachment" {
        fill_attachment_display_name(entity, transaction, id)?;
    }
    if name == "PlaylistShare" {
        stamps::keep_sign_in(entity, transaction, id)?;
    }
    if name == "TaskDependency" && !fields.is_empty() {
        super::dependency::name_dependency(schema, transaction, id)?;
    }
    if let Some(before) = contract_before {
        validate_contract_write(entity, transaction, id, fields, &before, creating)?;
    }
    if let Some(before) = booking_dates {
        changed |= apply_booking_date_updates(entity, transaction, id, fields, before)?;
    }
    if creating
        || unique_field(name).is_some_and(|unique| has_field(unique.field) || has_field("name"))
    {
        validate_unique_value(
            entity,
            transaction,
            name,
            id,
            if creating { "create" } else { "update" },
        )?;
    }
    // An update applies a new template as soon as its link is written, so the
    // template's Tasks are logged before the request's later fields.
    let mut template_applied = false;
    if creating && let Some(task) = task_write.take() {
        task.finish_create(event_snapshot.take())?;
    }
    if let Some(snapshot) = event_snapshot {
        if !creating && let Some(before) = template_before {
            let mut apply = |field: &str| {
                if field != "task_template" {
                    return Ok(());
                }
                template_applied = true;
                let after = task_template::current_template(entity, transaction, name, id)?;
                task_template::apply_if_changed(schema, transaction, name, id, before, after)
            };
            super::event_log::emit_after_with(
                schema,
                transaction,
                entity,
                name,
                id,
                snapshot,
                creating,
                Some(&mut apply),
            )?;
        } else if let Some(tracker) = time_log_before.as_mut() {
            // An update recalculates the TimeLog's Tasks as each of its fields is written.
            let mut follow = |field: &str| tracker.after_field(schema, transaction, field);
            super::event_log::emit_after_with(
                schema,
                transaction,
                entity,
                name,
                id,
                snapshot,
                creating,
                Some(&mut follow),
            )?;
        } else {
            super::event_log::emit_after(
                schema,
                transaction,
                entity,
                name,
                id,
                snapshot,
                creating,
            )?;
        }
    }
    // A new Note is linked to its Tasks' parents once its own fields are logged.
    if creating && name == "Note" {
        let tasks = read_multi_links(schema, transaction, name, id, "tasks")?.unwrap_or_default();
        if let Some((before, mut after, events)) =
            link_note_task_parents(schema, transaction, id, &tasks, method)?
        {
            super::event_log::log_held(schema, transaction, events)?;
            after.retain(|link| !before.contains(link));
            super::event_log::log_multi_entity_change(
                schema,
                transaction,
                name,
                id,
                "note_links",
                &after,
                &[],
                true,
            )?;
        }
    }
    if name == "Project" && has_field("phases") {
        phase::destroy_unlinked(schema, transaction)?;
    }
    // Shotgun links a changed field's file after the change, and never links the
    // files a record is created with.
    if !creating {
        for attachment in url_attachments {
            link_url_attachment(schema, transaction, attachment, name, id, fields)?;
        }
    }
    // A new TimeLog's Task or Ticket is recalculated after the TimeLog's own
    // events. An update's Tasks are settled here when its events were not logged.
    if name == "TimeLog" && creating {
        super::time_log::count_changed(schema, transaction, id, true, true)?;
    } else if let Some(tracker) = time_log_before {
        let mut targets: Vec<_> = tracker.original().into_iter().collect();
        targets.extend(
            super::time_log::time_log_target(schema, transaction, id)?
                .filter(|target| !targets.contains(target)),
        );
        for target in targets {
            if let super::time_log::Target::Task(task) = target {
                super::time_log::refresh_task(schema, transaction, task, false, None)?;
            }
        }
    }
    let mut task_pinned = false;
    if let Some(task) = task_write {
        let applied = task.finish()?;
        changed |= applied.changed;
        task_pinned = applied.pinned;
    }
    if name == "TaskDependency" {
        task_schedule::apply_dependency_write(schema, transaction, id, fields, creating)?;
    }
    if !template_applied && let Some(before) = template_before {
        let after = task_template::current_template(entity, transaction, name, id)?;
        task_template::apply_if_changed(schema, transaction, name, id, before, after)?;
    }
    if changed && !creating {
        touch_updated_at(entity, transaction, name, id)?;
    }
    let has_retirement: bool = transaction.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='_fake_sg_retired_entities')",
        [], |row| row.get(0),
    )?;
    let retired = has_retirement && transaction.query_row(
        "SELECT EXISTS(SELECT 1 FROM _fake_sg_retired_entities WHERE entity_type = ?1 AND entity_id = ?2)",
        (name, id), |row| row.get::<_, bool>(0),
    )?;
    if tag_list {
        for field_name in &mut return_fields {
            if field_name == "tags" {
                *field_name = "tag_list".to_owned();
            }
        }
    }
    let mut result = project(
        schema,
        transaction,
        name,
        id,
        return_fields,
        retired,
        if creating && !check_permissions {
            super::read::VisibilityMode::Internal
        } else if creating {
            super::read::VisibilityMode::CreateResult
        } else {
            super::read::VisibilityMode::UpdateResult
        },
    )?;
    // The source echoes a new script key's salted digest from an update.
    if let (Some(digest), Some(value)) = (
        script_key_digest,
        result.get_mut(crate::credentials::SCRIPT_KEY_FIELD),
    ) {
        *value = Value::String(digest);
    }
    // Unlike a create or a read, an update leaves out which Attachment holds a link.
    if !creating && let Some(result) = result.as_object_mut() {
        for (field_name, value) in result.iter_mut() {
            if entity
                .fields
                .get(field_name)
                .is_some_and(|field| matches!(field.data_type, FieldType::Url(_)))
                && let Some(link) = value.as_object_mut()
                && link.get("link_type").and_then(Value::as_str) != Some("upload")
            {
                link.remove("type");
                link.remove("id");
            }
        }
    }
    // An update that pins a Task by moving it still echoes the requested pin state.
    if !creating
        && task_pinned
        && let (Some(value), Some(input)) = (
            result.get_mut("pinned"),
            fields.iter().find_map(|entry| {
                (entry.get("field_name").and_then(Value::as_str) == Some("pinned"))
                    .then(|| entry.get("value"))
                    .flatten()
            }),
        )
    {
        *value = input.clone();
    }
    if !creating && name == "Booking" && prefs.bookings_link_people_to_projects() {
        let booking_after_pair = booking_user_project(entity, transaction, id)?;
        if booking_before_pair != booking_after_pair {
            sync_booking_user_project(
                schema,
                transaction,
                booking_before_pair,
                booking_after_pair,
            )?;
        }
    }
    if !creating {
        for entry in fields {
            let Some(field_name) = entry.get("field_name").and_then(Value::as_str) else {
                continue;
            };
            // The source wraps a non-empty current display name and returns null otherwise.
            if field_name == "cached_display_name"
                && let Some(value) = result.get_mut(field_name)
            {
                let stored = value.take();
                *value = match earlier_display_name.clone().unwrap_or(stored) {
                    Value::String(text) if !text.is_empty() => json!({"wrapped_string": text}),
                    _ => Value::Null,
                };
            }
            // Names are echoed as written, even when a later field changed them.
            if is_person(name)
                && matches!(field_name, "name" | "firstname" | "lastname")
                && let (Some(value), Some(input)) = (result.get_mut(field_name), entry.get("value"))
            {
                *value = json!(input.as_str().and_then(normalized_text));
            }
            // JSON text fields return the stored document as compact JSON text.
            if super::json_text::is_json_text_field(name, field_name) {
                if let (Some(value), Some(input)) = (result.get_mut(field_name), entry.get("value"))
                {
                    *value = super::json_text::update_result(input, value);
                }
            } else if let Some(value) = result.get_mut(field_name) {
                reorder_update_links(value);
            }
            // A retired record has no links when read back, but a write still returns them.
            if retired
                && let Some(value) = result.get_mut(field_name)
                && let Some(mut links) =
                    read_multi_links(schema, transaction, name, id, field_name)?
            {
                links.sort();
                *value = name_links(schema, transaction, &links)?;
            }
            // Phase dates echo what was sent, not where a later field dragged them.
            if name == "Phase"
                && matches!(field_name, "start_date" | "end_date")
                && let (Some(value), Some(input)) = (result.get_mut(field_name), entry.get("value"))
            {
                value.clone_from(input);
            }
            // Cut fields echo the value each write set, before later writes moved it.
            if name == "Shot"
                && super::smart_cut::is_cut_field(field_name)
                && let (Some(value), Some(input)) = (result.get_mut(field_name), entry.get("value"))
            {
                *value = if input.is_null() && super::smart_cut::is_smart_field(field_name) {
                    json!(0)
                } else {
                    input.clone()
                };
            }
            if name == "Booking"
                && matches!(field_name, "start_date" | "end_date")
                && let (Some(value), Some(input)) = (result.get_mut(field_name), entry.get("value"))
            {
                *value = input.clone();
            }
            if entity
                .fields
                .get(field_name)
                .is_some_and(|field| matches!(field.data_type, FieldType::DateTime(_)))
                && let Some(value) = result.get_mut(field_name)
                && let Some(datetime) = value.as_str()
            {
                *value = Value::String(format!("{} {} UTC", &datetime[..10], &datetime[11..19]));
            }
        }
        if name == "Task" {
            order_task_schedule_fields(&mut result, fields);
        }
    }
    Ok(result)
}

/// Return links with the names of the records they point to.
fn name_links(
    schema: &Schema,
    transaction: &Transaction<'_>,
    links: &[(String, i64)],
) -> Result<Value, ReadError> {
    links
        .iter()
        .map(|(kind, id)| {
            let name = super::event_log::entity_display_name(schema, transaction, kind, *id)?;
            Ok(json!({"name": name, "type": kind, "id": id}))
        })
        .collect()
}

/// Order a Task update result like Shotgun, which lists schedule fields last.
///
/// `splits` comes first among them. New segments are followed by the other
/// schedule fields in request order. Otherwise the order is the one Shotgun
/// sets them in: `milestone`, then `start_date`, `due_date`, and `duration` when
/// both dates are given, or else the due date after the other two.
fn order_task_schedule_fields(result: &mut Value, fields: &[Value]) {
    const SCHEDULE: [&str; 5] = ["splits", "milestone", "start_date", "due_date", "duration"];
    let Some(object) = result.as_object_mut() else {
        return;
    };
    let mut order: Vec<&str> = fields
        .iter()
        .filter_map(|entry| entry.get("field_name").and_then(Value::as_str))
        .filter(|name| SCHEDULE.contains(name))
        .collect();
    let segments = fields.iter().any(|entry| {
        entry.get("field_name").and_then(Value::as_str) == Some("splits")
            && entry.get("value").is_some_and(|value| !value.is_null())
    });
    let dated = order.contains(&"start_date") && order.contains(&"due_date");
    order.sort_by_key(|name| match *name {
        "splits" => 0,
        _ if segments => 1,
        "milestone" => 1,
        "start_date" => 2,
        "due_date" => 3,
        _ if dated => 4,
        _ => 2,
    });
    for name in order {
        if let Some(value) = object.shift_remove(name) {
            object.insert(name.to_owned(), value);
        }
    }
}

/// Record who locked a Playlist and when, or clear both once it is unlocked.
///
/// The source sets `locked_by` to the caller and `locked_at` to the current
/// time when `locked` becomes true (locking an already locked Playlist keeps
/// them), and clears both when it becomes false. Returns whether anything changed.
fn record_playlist_lock(
    entity: &schema::Entity,
    transaction: &Transaction<'_>,
    id: i64,
) -> Result<bool, ReadError> {
    let scalar = |field: &str| {
        entity
            .fields
            .get(field)
            .and_then(|field| field.storage.scalar_column())
    };
    let (Some(locked), Some(locked_at)) = (scalar("locked"), scalar("locked_at")) else {
        return Ok(false);
    };
    let Some(locked_by) = entity.fields.get("locked_by") else {
        return Ok(false);
    };
    let FieldType::Entity(metadata) = &locked_by.data_type else {
        return Ok(false);
    };
    let Some((type_column, id_column)) = locked_by.storage.entity_columns() else {
        return Ok(false);
    };
    let (is_locked, recorded): (bool, bool) = transaction.query_row(
        &format!(
            "SELECT COALESCE({}, 0), {} IS NOT NULL OR {} IS NOT NULL FROM \"Playlist\" WHERE id = ?1",
            schema::quote(locked),
            schema::quote(id_column),
            schema::quote(locked_at)
        ),
        [id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    if is_locked == recorded {
        return Ok(false);
    }
    let actor = if is_locked {
        current_actor(transaction)?.filter(|(kind, _)| {
            metadata
                .allowed_types()
                .ok()
                .flatten()
                .is_none_or(|types| types.contains(&kind.as_str()))
        })
    } else {
        None
    };
    let (kind, actor_id) = actor.unzip();
    transaction.execute(
        &format!(
            "UPDATE \"Playlist\" SET {} = ?1, {} = ?2, {} = CASE WHEN ?3 THEN strftime('%Y-%m-%dT%H:%M:%SZ', 'now') END WHERE id = ?4",
            schema::quote(type_column),
            schema::quote(id_column),
            schema::quote(locked_at)
        ),
        rusqlite::params![kind, actor_id, is_locked, id],
    )?;
    Ok(true)
}

/// Update an entity's modification time and attributed author when available.
pub(super) fn touch_updated_at(
    entity: &schema::Entity,
    transaction: &Transaction<'_>,
    name: &str,
    id: i64,
) -> Result<(), ReadError> {
    if let Some(field) = entity.fields.get("updated_at")
        && matches!(field.data_type, FieldType::DateTime(_))
        && let Some(column) = field.storage.scalar_column()
    {
        transaction.execute(
            &format!(
                "UPDATE {} SET {} = strftime('%Y-%m-%dT%H:%M:%SZ', 'now') WHERE id = ?1",
                schema::quote(name),
                schema::quote(column)
            ),
            [id],
        )?;
    }
    if let Some(field) = entity.fields.get("updated_by")
        && let FieldType::Entity(metadata) = &field.data_type
        && let Some((type_column, id_column)) = field.storage.entity_columns()
        && let Some((kind, actor_id)) = current_actor(transaction)?
        && metadata
            .allowed_types()?
            .is_none_or(|types| types.contains(&kind.as_str()))
    {
        transaction.execute(
            &format!(
                "UPDATE {} SET {} = ?1, {} = ?2 WHERE id = ?3",
                schema::quote(name),
                schema::quote(type_column),
                schema::quote(id_column),
            ),
            (&kind, actor_id, id),
        )?;
    }
    Ok(())
}

/// Read a mutation result on the same connection before publishing its transaction.
fn project(
    schema: &Schema,
    transaction: &Transaction<'_>,
    name: &str,
    id: i64,
    return_fields: Vec<String>,
    retired: bool,
    visibility: super::read::VisibilityMode,
) -> Result<Value, ReadError> {
    let read = json!({
        "type": name, "return_fields": return_fields,
        "filters": {"logical_operator":"and", "conditions":[{"path":"id", "relation":"is", "values":[id]}]},
        "return_only": if retired { "retired" } else { "active" },
        "include_archived_projects": true,
        "_fake_sg_include_drafts": true,
        // Write results echo the own upload, not the image a query shows.
        "_fake_sg_image_view": "stored",
        "paging":{"entities_per_page":1,"current_page":1}
    });
    let result = super::read::read_in_transaction(schema, transaction, Some(&read), visibility)?;
    result
        .get("entities")
        .and_then(Value::as_array)
        .and_then(|rows| rows.first())
        .cloned()
        .ok_or_else(|| fault("Mutated entity could not be read"))
}

/// Request key telling a create's update step which Attachments its URL fields already have.
const ATTACHMENTS_KEY: &str = "_fake_sg_attachments";

/// Create the Attachment holding a URL and return its ID.
///
/// It has no links or Project. Shotgun gives it those only when an update sets
/// the field, after logging the change. See [`link_url_attachment`].
fn create_url_attachment(
    schema: &Schema,
    transaction: &Transaction<'_>,
    url: &Value,
) -> Result<i64, ReadError> {
    create(
        schema,
        transaction,
        &json!({
            "type": "Attachment", "fields": [{"field_name": "this_file", "value": url}]
        }),
        true,
    )?
    .get("id")
    .and_then(Value::as_i64)
    .ok_or_else(|| fault("Created Attachment has no ID"))
}

/// Create the Attachments of a new record's URL fields, keyed by field name.
///
/// URLs that can't be stored are skipped, so the write that follows faults on
/// them in its own order.
fn create_field_attachments(
    schema: &Schema,
    transaction: &Transaction<'_>,
    entity: &schema::Entity,
    name: &str,
    fields: &[Value],
) -> Result<Value, ReadError> {
    let mut made = serde_json::Map::new();
    if name == "Attachment" {
        return Ok(Value::Object(made));
    }
    for entry in fields {
        let (Some(field_name), Some(value)) = (
            entry.get("field_name").and_then(Value::as_str),
            entry.get("value").filter(|value| value.is_object()),
        ) else {
            continue;
        };
        if !entity.fields.get(field_name).is_some_and(|field| {
            matches!(field.data_type, FieldType::Url(_)) && field.storage.scalar_column().is_some()
        }) {
            continue;
        }
        let valid = if super::url::is_local(value) {
            super::url::local_value(schema, transaction, value, None, "create").is_ok()
        } else {
            web_url_value(value, None, "create").is_ok()
        };
        if valid {
            let id = create_url_attachment(schema, transaction, value)?;
            made.insert(field_name.to_owned(), json!(id));
        }
    }
    Ok(Value::Object(made))
}

/// Link a URL's Attachment to its owner, then to the owner's Project.
fn link_url_attachment(
    schema: &Schema,
    transaction: &Transaction<'_>,
    attachment: i64,
    owner: &str,
    owner_id: i64,
    fields: &[Value],
) -> Result<(), ReadError> {
    let project = attachment_project(schema, transaction, owner, owner_id, fields)?;
    let mut writes = vec![json!({
        "field_name": "attachment_links", "value": [{"type": owner, "id": owner_id}],
    })];
    writes.extend(project.map(|project| json!({"field_name": "project", "value": project})));
    for write in writes {
        update(
            schema,
            transaction,
            &json!({"type": "Attachment", "id": attachment, "fields": [write]}),
            false,
            false,
        )?;
    }
    Ok(())
}

/// Resolve the owning project used for an Attachment created for an entity.
fn attachment_project(
    schema: &Schema,
    transaction: &Transaction<'_>,
    owner: &str,
    owner_id: i64,
    fields: &[Value],
) -> Result<Option<Value>, ReadError> {
    let owner_entity = schema
        .entities
        .get(owner)
        .ok_or_else(|| fault("URL owner schema is unavailable"))?;
    let project = if owner == "Project" {
        Some(json!({"type": "Project", "id": owner_id}))
    } else if let Some(value) = fields.iter().find_map(|field| {
        (field.get("field_name").and_then(Value::as_str) == Some("project"))
            .then(|| field.get("value"))
            .flatten()
    }) {
        (!value.is_null()).then(|| value.clone())
    } else if let Some((kind, id)) = owner_entity
        .fields
        .get("project")
        .and_then(|field| field.storage.entity_columns())
    {
        let link: (Option<String>, Option<i64>) = transaction.query_row(
            &format!(
                "SELECT {}, {} FROM {} WHERE id = ?1",
                schema::quote(kind),
                schema::quote(id),
                schema::quote(owner),
            ),
            [owner_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        match link {
            (None, None) => None,
            (Some(kind), Some(id)) => Some(json!({"type": kind, "id": id})),
            _ => return Err(fault("Invalid URL owner project reference")),
        }
    } else {
        None
    };
    Ok(project)
}

/// How an entity type keeps one of its text fields unique among its records.
struct UniqueField {
    /// The field whose values may not repeat.
    field: &'static str,
    /// The field's name in the source's faults.
    label: &'static str,
    /// Whether values that differ only by case count as repeats.
    ignore_case: bool,
    /// Whether a retired record's value stays taken.
    include_retired: bool,
    /// The type's own validation message, for types that don't use the shared one.
    message: Option<&'static str>,
}

/// Return the unique field of an entity type, as observed on the source.
///
/// Status codes have their own check, since they are only written on create.
fn unique_field(kind: &str) -> Option<UniqueField> {
    let shared = |field, label, ignore_case| UniqueField {
        field,
        label,
        ignore_case,
        include_retired: false,
        message: None,
    };
    Some(match kind {
        "Project" => shared("name", "Project Name", false),
        "Tag" => shared("name", "Tag Name", true),
        "HumanUser" => shared("login", "Login", true),
        "PublishedFileType" => shared("code", "Published File Type Name", false),
        "ApiUser" => UniqueField {
            include_retired: true,
            message: Some("Firstname is already in use by an active or retired script"),
            ..shared("firstname", "Firstname", true)
        },
        // The source's message mentions retired storages, but their names can be reused.
        "LocalStorage" => UniqueField {
            message: Some("Code is already in use by an active or retired local storage"),
            ..shared("code", "Code", true)
        },
        _ => return None,
    })
}

/// Reject a record whose unique field repeats another record's value.
///
/// Run it after a create, an update of the field, or before a revival; types
/// without a unique field, and records that are retired or have no value,
/// always pass. Scripts and storages may be revived despite a repeated name.
fn validate_unique_value(
    entity: &schema::Entity,
    transaction: &Transaction<'_>,
    kind: &str,
    id: i64,
    method: &str,
) -> Result<(), ReadError> {
    let Some(unique) = unique_field(kind) else {
        return Ok(());
    };
    if method == "revive" && unique.message.is_some() {
        return Ok(());
    }
    let Some(column) = entity
        .fields
        .get(unique.field)
        .and_then(|field| field.storage.scalar_column())
        .map(schema::quote)
    else {
        return Ok(());
    };
    if method != "revive" && is_retired(transaction, kind, id)? {
        return Ok(());
    }
    let value: Option<String> = transaction.query_row(
        &format!("SELECT {column} FROM {} WHERE id = ?1", schema::quote(kind)),
        [id],
        |row| row.get(0),
    )?;
    let Some(value) = value.filter(|value| !value.is_empty()) else {
        return Ok(());
    };
    let active = if unique.include_retired {
        "?2 IS NOT NULL"
    } else {
        "NOT EXISTS (SELECT 1 FROM _fake_sg_retired_entities r \
         WHERE r.entity_type = ?2 AND r.entity_id = t.id)"
    };
    let mut statement = transaction.prepare(&format!(
        "SELECT t.{column} FROM {} t WHERE t.id != ?1 AND t.{column} IS NOT NULL AND {active}",
        schema::quote(kind)
    ))?;
    let mut repeated = false;
    for existing in statement.query_map((id, kind), |row| row.get::<_, String>(0))? {
        let existing = existing?;
        repeated |= existing == value
            || unique.ignore_case && existing.to_lowercase() == value.to_lowercase();
    }
    if !repeated {
        return Ok(());
    }
    Err(repeated_value_fault(kind, id, method, &unique, &value))
}

/// Build the source's fault for a create, update, or revival that repeats a unique value.
fn repeated_value_fault(
    kind: &str,
    id: i64,
    method: &str,
    unique: &UniqueField,
    value: &str,
) -> ReadError {
    let UniqueField { field, label, .. } = unique;
    let required = format!("The value for the {label} field is required to be unique. <br> ");
    match (method, unique.message) {
        ("create", Some(message)) => super::fault::crud_failure(
            "create",
            6,
            format!("Create failed for [{kind}]: Validation failed: {message}"),
        ),
        ("create", None) => {
            let title = format!("Create failed for [{kind}]: {required}");
            if kind == "Project" {
                super::fault::crud_failure_with_uuid("create", 61, title)
            } else {
                super::fault::crud_failure("create", 61, title)
            }
        }
        ("update", Some(message)) => super::fault::crud_failure(
            "update",
            5,
            format!("Update failed for [{kind}.{field}]: {message}"),
        ),
        ("update", None) => super::fault::crud_failure(
            "update",
            51,
            format!("Update failed for [{kind}.{field}]: {required}"),
        ),
        // The source's own lookup of the field's name fails for these types.
        _ if matches!(kind, "Tag" | "PublishedFileType") => {
            let title = format!(
                "Revive failed for [{kind} with id={id}]: PG::InFailedSqlTransaction: ERROR:  current transaction is aborted, commands ignored until end of transaction block\n: SELECT \"display_columns\".* FROM \"display_columns\"  WHERE \"display_columns\".\"retirement_date\" IS NULL AND \"display_columns\".\"entity_type\" = '{kind}'"
            );
            if kind == "Tag" {
                super::fault::crud_failure("revive", 10, title)
            } else {
                super::fault::crud_failure_with_uuid("revive", 10, title)
            }
        }
        _ => {
            let shown = if kind == "HumanUser" { "Person" } else { kind };
            super::fault::crud_failure_with_uuid(
                "revive",
                10,
                format!(
                    "Revive failed for [{kind} with id={id}]: Can't revive the {shown} because the column '{label}' ({field}) has a non-unique value '{value}'."
                ),
            )
        }
    }
}

/// Translate legacy `tag_list` write fields into `tags` Tag entity links when
/// `enable_tag_list_translation` is enabled.
///
/// Like the source, this runs before anything else checks the request, on
/// every entity type: `tag_list` accepts a string or array of strings
/// (faulting before any Tag is made otherwise), finds active Tags by name
/// case-insensitively or creates them, and becomes a `tags` entry of
/// `{type, id, name}` links that later faults echo. Tags are made on the
/// caller's behalf, so Tag create, field, and visibility rules don't apply.
/// Returns the rewritten request and whether a `tag_list` entry was rewritten,
/// so the result can report `tag_list` instead of `tags`.
fn translate_tag_list(
    schema: &Schema,
    transaction: &Transaction<'_>,
    params: &Value,
    prefs: &SitePreferences,
) -> Result<(Value, bool), ReadError> {
    let mut params = params.clone();
    if !prefs.enable_tag_list_translation() {
        return Ok((params, false));
    }
    let Some(fields) = params.get_mut("fields").and_then(Value::as_array_mut) else {
        return Ok((params, false));
    };
    let mut rewritten_any = false;
    for entry in fields {
        if entry.get("field_name").and_then(Value::as_str) != Some("tag_list") {
            continue;
        }
        let Some(entry) = entry.as_object_mut() else {
            continue;
        };
        let value = entry
            .get("value")
            .ok_or_else(|| fault("Mutation field value is missing"))?;
        let list_fault =
            || fault("Uncaught exception! Name List must be a string or array of strings");
        let names: Vec<String> = match value {
            Value::Null => Vec::new(),
            Value::String(text) => text
                .split(',')
                .filter_map(normalized_text)
                .map(str::to_owned)
                .collect(),
            Value::Array(items) => {
                let mut out = Vec::with_capacity(items.len());
                for item in items {
                    let text = item.as_str().ok_or_else(list_fault)?;
                    out.extend(normalized_text(text).map(str::to_owned));
                }
                out
            }
            _ => return Err(list_fault()),
        };
        let mut tag_refs = Vec::with_capacity(names.len());
        if let Some(tag_entity) = schema.entities.get("Tag")
            && let Some(name_col) = tag_entity
                .fields
                .get("name")
                .and_then(|field| field.storage.scalar_column())
        {
            for tag_name in names {
                let existing: Option<(i64, Option<String>)> = transaction
                    .query_row(
                        &format!(
                            "SELECT id, {name} FROM \"Tag\" WHERE lower({name}) = lower(?1) \
                             AND NOT EXISTS(SELECT 1 FROM _fake_sg_retired_entities WHERE entity_type = 'Tag' AND entity_id = id) \
                             ORDER BY id LIMIT 1",
                            name = schema::quote(name_col)
                        ),
                        [&tag_name],
                        |row| Ok((row.get(0)?, row.get(1)?)),
                    )
                    .optional()?;
                let (tag_id, stored_name) = match existing {
                    Some((id, stored)) => (id, stored.unwrap_or_else(|| tag_name.clone())),
                    None => {
                        let created = create(
                            schema,
                            transaction,
                            &json!({
                                "type": "Tag",
                                "fields": [{"field_name": "name", "value": tag_name}],
                                "return_fields": ["id"]
                            }),
                            false,
                        )?;
                        let id = created
                            .get("id")
                            .and_then(Value::as_i64)
                            .ok_or_else(|| fault("Failed to create Tag for tag_list"))?;
                        (id, tag_name)
                    }
                };
                tag_refs.push(json!({"type": "Tag", "id": tag_id, "name": stored_name}));
            }
        }
        entry.insert("field_name".to_owned(), json!("tags"));
        entry.insert("value".to_owned(), Value::Array(tag_refs));
        rewritten_any = true;
    }
    Ok((params, rewritten_any))
}

/// Make the Tags a standalone create or update names in `tag_list`, so they
/// outlive a fault in the rest of the request as they do on the source.
///
/// The request itself translates `tag_list` again later and finds these Tags.
/// Translation faults are left for that later pass to report, and roll back
/// anything this pass made. Returns whether the request had a `tag_list` that
/// this pass translated without faulting.
fn keep_tag_list_tags(
    schema: &Schema,
    transaction: &Transaction<'_>,
    method: &str,
    params: &Value,
) -> Result<bool, ReadError> {
    if !matches!(method, "create" | "update") {
        return Ok(false);
    }
    transaction.execute_batch("SAVEPOINT fake_sg_tag_list")?;
    let prefs = SitePreferences::load(transaction)?;
    match translate_tag_list(schema, transaction, params, &prefs) {
        Ok((_, translated)) => {
            transaction.execute_batch("RELEASE fake_sg_tag_list")?;
            Ok(translated)
        }
        Err(ReadError::Fault(_)) => {
            transaction.execute_batch("ROLLBACK TO fake_sg_tag_list; RELEASE fake_sg_tag_list")?;
            Ok(false)
        }
        Err(error) => Err(error),
    }
}

/// Resolve the effective `project` ID of the record being created or updated,
/// checking the incoming `fields` first and falling back to the stored column.
fn effective_project_id(
    entity: &schema::Entity,
    transaction: &Transaction<'_>,
    owner: &str,
    owner_id: i64,
    fields: &[Value],
) -> Result<Option<i64>, ReadError> {
    if let Some(entry) = fields
        .iter()
        .rev()
        .find(|entry| entry.get("field_name").and_then(Value::as_str) == Some("project"))
    {
        return Ok(entry
            .get("value")
            .and_then(Value::as_object)
            .and_then(|obj| obj.get("id"))
            .and_then(Value::as_i64));
    }
    let Some((_, id_column)) = entity
        .fields
        .get("project")
        .and_then(|field| field.storage.entity_columns())
    else {
        return Ok(None);
    };
    let project_id: Option<i64> = transaction
        .query_row(
            &format!(
                "SELECT {} FROM {} WHERE id = ?1",
                schema::quote(id_column),
                schema::quote(owner)
            ),
            [owner_id],
            |row| row.get(0),
        )
        .optional()?
        .flatten();
    Ok(project_id)
}

/// Reject linking a record from another project when
/// `enable_projects_checks_on_entity_field_updates` is enabled.
fn validate_cross_project_link(
    schema: &Schema,
    transaction: &Transaction<'_>,
    owner: &str,
    owner_project_id: Option<i64>,
    field_name: &str,
    target_kind: &str,
    target_id: i64,
) -> Result<(), ReadError> {
    if field_name == "project" {
        return Ok(());
    }
    let Some(owner_project) = owner_project_id else {
        return Ok(());
    };
    let Some(target_entity) = schema.entities.get(target_kind) else {
        return Ok(());
    };
    let Some((_, id_column)) = target_entity
        .fields
        .get("project")
        .and_then(|field| field.storage.entity_columns())
    else {
        return Ok(());
    };
    let target_project: Option<i64> = transaction
        .query_row(
            &format!(
                "SELECT {} FROM {} WHERE id = ?1",
                schema::quote(id_column),
                schema::quote(target_kind)
            ),
            [target_id],
            |row| row.get(0),
        )
        .optional()?
        .flatten();
    if let Some(target_project) = target_project
        && target_project != owner_project
    {
        return Err(illegal_link(owner, field_name));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    //! Check mutation validation fault formats.

    use super::*;

    /// Keep decimal overflow titles and event metadata distinct for Asset writes.
    #[test]
    fn decimal_overflow_faults_are_structured() {
        for (creating, prefix, title) in [
            (
                true,
                "API create() CRUD ERROR #6: ",
                "Create failed for [Asset]: PG::NumericValueOutOfRange: ERROR:  numeric field overflow\n",
            ),
            (
                false,
                "API update() CRUD ERROR #5: ",
                "Update failed for [Asset.sg_fake_sg_float]: Invalid statement.",
            ),
        ] {
            let ReadError::Structured(fault) =
                decimal_overflow_fault(creating, "Asset", "sg_fake_sg_float")
            else {
                panic!("expected structured overflow fault");
            };
            assert_eq!(fault.summary.as_deref(), Some(title));
            assert_eq!(fault.message, format!("{prefix}{title}"));
            assert!(matches!(
                (creating, fault.kind),
                (true, super::super::fault::FaultKind::CrudWithUuid)
                    | (false, super::super::fault::FaultKind::Crud)
            ));
        }
    }

    /// Preserve duplicate Tag name faults for both mutation transports.
    #[test]
    fn duplicate_tag_name_faults_are_structured() {
        let mut connection = rusqlite::Connection::open_in_memory().unwrap();
        connection
            .execute_batch(
                "CREATE TABLE Tag (id INTEGER, name TEXT); \
                 CREATE TABLE _fake_sg_retired_entities (entity_type TEXT, entity_id INTEGER); \
                 INSERT INTO Tag VALUES (1, 'Name'), (2, 'name');",
            )
            .unwrap();
        let transaction = connection.transaction().unwrap();
        let mut entity = schema::Entity::default();
        entity.fields.insert(
            "name".into(),
            schema::Field {
                display_column_id: None,
                data_type: FieldType::new("text", schema::Metadata::default()).unwrap(),
                display_name: None,
                description: None,
                storage: schema::FieldStorage::Scalar("name".into()),
            },
        );
        for (method, prefix, title) in [
            (
                "create",
                "API create() CRUD ERROR #61: ",
                "Create failed for [Tag]: The value for the Tag Name field is required to be unique. <br> ",
            ),
            (
                "update",
                "API update() CRUD ERROR #51: ",
                "Update failed for [Tag.name]: The value for the Tag Name field is required to be unique. <br> ",
            ),
            (
                "revive",
                "API revive() CRUD ERROR #10: ",
                "Revive failed for [Tag with id=2]: PG::InFailedSqlTransaction: ERROR:  current transaction is aborted, commands ignored until end of transaction block\n: SELECT \"display_columns\".* FROM \"display_columns\"  WHERE \"display_columns\".\"retirement_date\" IS NULL AND \"display_columns\".\"entity_type\" = 'Tag'",
            ),
        ] {
            let Err(ReadError::Structured(fault)) =
                validate_unique_value(&entity, &transaction, "Tag", 2, method)
            else {
                panic!("expected structured duplicate Tag fault");
            };
            assert_eq!(fault.summary.as_deref(), Some(title));
            assert_eq!(fault.message, format!("{prefix}{title}"));
            assert!(matches!(fault.kind, super::super::fault::FaultKind::Crud));
        }
    }

    /// Duplicate Project creation and revival carry CRUD event metadata.
    #[test]
    fn duplicate_project_create_has_crud_uuid() {
        let mut connection = rusqlite::Connection::open_in_memory().unwrap();
        connection
            .execute_batch(
                "CREATE TABLE Project (id INTEGER, name TEXT); \
                 CREATE TABLE _fake_sg_retired_entities (entity_type TEXT, entity_id INTEGER); \
                 INSERT INTO Project VALUES (1, 'Name'), (2, 'Name');",
            )
            .unwrap();
        let transaction = connection.transaction().unwrap();
        let mut entity = schema::Entity::default();
        entity.fields.insert(
            "name".into(),
            schema::Field {
                display_column_id: None,
                data_type: FieldType::new("text", schema::Metadata::default()).unwrap(),
                display_name: None,
                description: None,
                storage: schema::FieldStorage::Scalar("name".into()),
            },
        );
        for (method, with_uuid) in [("create", true), ("update", false), ("revive", true)] {
            let Err(ReadError::Structured(fault)) =
                validate_unique_value(&entity, &transaction, "Project", 2, method)
            else {
                panic!("expected structured duplicate Project fault");
            };
            assert_eq!(
                matches!(fault.kind, super::super::fault::FaultKind::CrudWithUuid),
                with_uuid
            );
            if method == "revive" {
                let title = "Revive failed for [Project with id=2]: Can't revive the Project because the column 'Project Name' (name) has a non-unique value 'Name'.";
                assert_eq!(fault.summary.as_deref(), Some(title));
                assert_eq!(
                    fault.message,
                    format!("API revive() CRUD ERROR #10: {title}")
                );
            }
        }
    }

    /// Keep empty HumanUser name errors in the source's CRUD fault family.
    #[test]
    fn empty_human_user_name_faults_are_structured() {
        let mut connection = rusqlite::Connection::open_in_memory().unwrap();
        connection
            .execute_batch(
                "CREATE TABLE HumanUser (id INTEGER, firstname TEXT, lastname TEXT); \
                 INSERT INTO HumanUser VALUES (1, 'First', 'Last');",
            )
            .unwrap();
        let transaction = connection.transaction().unwrap();
        let mut entity = schema::Entity::default();
        for name in ["name", "firstname", "lastname"] {
            entity.fields.insert(
                name.into(),
                schema::Field {
                    display_column_id: None,
                    data_type: FieldType::new("text", schema::Metadata::default()).unwrap(),
                    display_name: None,
                    description: None,
                    storage: schema::FieldStorage::Scalar(name.into()),
                },
            );
        }
        for (creating, value, prefix, title) in [
            (
                true,
                json!(""),
                "API create() CRUD ERROR #6: ",
                "Create failed for [HumanUser]: undefined method 'split' for nil",
            ),
            (
                false,
                Value::Null,
                "API update() CRUD ERROR #5: ",
                "Update failed for [HumanUser.name]: undefined method 'split' for nil",
            ),
        ] {
            let fields = [json!({"field_name": "name", "value": value})];
            let Err(ReadError::Structured(fault)) =
                person_names(&entity, "HumanUser", &transaction, 1, &fields, creating)
            else {
                panic!("expected structured HumanUser fault");
            };
            assert_eq!(fault.summary.as_deref(), Some(title));
            assert_eq!(fault.message, format!("{prefix}{title}"));
            assert!(matches!(
                (creating, fault.kind),
                (true, super::super::fault::FaultKind::CrudWithUuid)
                    | (false, super::super::fault::FaultKind::Crud)
            ));
        }
    }

    /// Keep reference duplicate-connection revival titles and event metadata.
    #[test]
    fn duplicate_connection_revive_faults_are_structured() {
        for (name, index) in [
            ("AssetShotConnection", "sgcu_asset_shot_conn"),
            ("TaskDependency", "sgcu_task_dependencies"),
        ] {
            let ReadError::Structured(fault) = duplicate_connection_revive_fault(name, 123) else {
                panic!("expected structured duplicate connection fault");
            };
            let title = format!(
                "Revive failed for [{name} with id=123]: Can't unretire the entity because a field has a non-unique value for a unique index: {index}"
            );
            assert_eq!(fault.summary.as_deref(), Some(title.as_str()));
            assert_eq!(
                fault.message,
                format!("API revive() CRUD ERROR #10: {title}")
            );
            assert!(matches!(
                fault.kind,
                super::super::fault::FaultKind::CrudWithUuid
            ));
        }
    }

    /// Validate incomplete routed connection rows with the reference CRUD title.
    #[test]
    fn incomplete_connection_fault_is_structured() {
        let mut connection = rusqlite::Connection::open_in_memory().unwrap();
        connection.execute_batch("CREATE TABLE TaskDependency (id INTEGER, source_id INTEGER, target_id INTEGER); INSERT INTO TaskDependency VALUES (1, 2, NULL);").unwrap();
        let transaction = connection.transaction().unwrap();
        let mut schema = Schema::default();
        let mut task = schema::Entity::default();
        task.fields.insert(
            "dependencies".into(),
            schema::Field {
                display_column_id: None,
                data_type: FieldType::new(
                    "multi_entity",
                    schema::Metadata::new(
                        None,
                        None,
                        Some(json!({
                            "through_join_entity_type": "TaskDependency",
                            "fake_sg_source_field": "source",
                            "fake_sg_target_field": "target",
                        })),
                    ),
                )
                .unwrap(),
                display_name: None,
                description: None,
                storage: schema::FieldStorage::None,
            },
        );
        let mut join = schema::Entity::default();
        for name in ["source", "target"] {
            join.fields.insert(
                name.into(),
                schema::Field {
                    display_column_id: None,
                    data_type: FieldType::new("entity", schema::Metadata::default()).unwrap(),
                    display_name: None,
                    description: None,
                    storage: schema::FieldStorage::EntityRef {
                        type_column: format!("{name}_type"),
                        id_column: format!("{name}_id"),
                    },
                },
            );
        }
        schema.entities.insert("Task".into(), task);
        schema.entities.insert("TaskDependency".into(), join);
        let Err(ReadError::Structured(fault)) =
            validate_connection_links(&schema, &transaction, "TaskDependency", 1)
        else {
            panic!("expected structured connection fault");
        };
        let title = "Create failed for entity type [TaskDependency]: Connection entity must have valid entities on both links.";
        assert_eq!(fault.summary.as_deref(), Some(title));
        assert_eq!(
            fault.message,
            format!("API create() CRUD ERROR #10: {title}")
        );
        assert!(matches!(
            fault.kind,
            super::super::fault::FaultKind::CrudWithUuid
        ));
    }

    /// Keep publish status transitions and invalid values in the CRUD envelope.
    #[test]
    fn publish_status_faults_preserve_transport_messages() {
        let mut connection = rusqlite::Connection::open_in_memory().unwrap();
        connection.execute_batch("CREATE TABLE Note (id INTEGER, publish_status TEXT); INSERT INTO Note VALUES (1, 'draft');").unwrap();
        let transaction = connection.transaction().unwrap();
        for (creating, value, rpc_prefix, title) in [
            (
                true,
                json!("bogus"),
                "API create() CRUD ERROR #2: ",
                "Create failed for [Note]: Validation failed: Publish status publish_status 'bogus' is invalid, accepted values are: draft, pending_publication, published.",
            ),
            (
                true,
                Value::Null,
                "API create() CRUD ERROR #6: ",
                "Create failed for [Note]: Validation failed: Publish status can't go from published to ",
            ),
            (
                false,
                json!("published"),
                "API update() CRUD ERROR #5: ",
                "Update failed for [Note.publish_status]: Publish status can't go from draft to published",
            ),
            (
                false,
                json!("bogus"),
                "API update() CRUD ERROR #5: ",
                "Update failed for [Note.publish_status]: Publish status publish_status 'bogus' is invalid, accepted values are: draft, pending_publication, published.\nPublish status can't go from draft to bogus",
            ),
        ] {
            let Err(ReadError::Structured(fault)) = validate_publish_status(
                &transaction,
                creating,
                "Note",
                "publish_status",
                1,
                &value,
            ) else {
                panic!("expected structured publish status fault");
            };
            assert_eq!(fault.summary.as_deref(), Some(title));
            assert_eq!(fault.message, format!("{rpc_prefix}{title}"));
            assert!(matches!(
                (creating, fault.kind),
                (true, super::super::fault::FaultKind::CrudWithUuid)
                    | (false, super::super::fault::FaultKind::Crud)
            ));
        }
    }

    /// Keep empty identifier faults compatible with both transports.
    #[test]
    fn empty_identifier_fault_has_reference_titles() {
        for (creating, title) in [
            (
                true,
                "Create failed for [Department]: Cannot set identifier field to empty. (Department)",
            ),
            (
                false,
                "Update failed for [Department.name]: Cannot set identifier field to empty. (Department)",
            ),
        ] {
            let ReadError::Structured(fault) =
                empty_identifier_fault(creating, "Department", "name")
            else {
                panic!("expected structured identifier fault");
            };
            let prefix = if creating {
                "API create() CRUD ERROR #6: "
            } else {
                "API update() CRUD ERROR #5: "
            };
            assert_eq!(fault.message, format!("{prefix}{title}"));
            assert_eq!(fault.summary.as_deref(), Some(title));
            assert!(matches!(
                (creating, fault.kind),
                (true, super::super::fault::FaultKind::CrudWithUuid)
                    | (false, super::super::fault::FaultKind::Crud)
            ));
        }
    }

    /// Keep a cleared project fault's original RPC code and reference REST title.
    #[test]
    fn missing_update_project_has_reference_title() {
        let ReadError::Structured(fault) = missing_update_project_fault("Asset") else {
            panic!("expected structured project fault");
        };
        let title = "Update failed for [Asset.project]. Project entities must belong to a project.";
        assert_eq!(fault.summary.as_deref(), Some(title));
        assert_eq!(
            fault.message,
            format!("API update() CRUD ERROR #31: {title}")
        );
        assert!(matches!(fault.kind, super::super::fault::FaultKind::Crud));
    }

    /// Preserve the source's different missing-project input shapes.
    #[test]
    fn missing_project_has_transport_specific_input() {
        let fields = [json!({"field_name": "subject", "value": "no project"})];
        let ReadError::Structured(fault) = missing_project_fault(
            "[{\"field_name\" => \"subject\", \"value\" => \"no project\"}]",
            &fields,
        ) else {
            panic!("expected a structured fault");
        };
        assert_eq!(
            fault.message,
            "API create() missing 'project' attribute:\n[{\"field_name\" => \"subject\", \"value\" => \"no project\"}]"
        );
        assert_eq!(
            fault.summary.as_deref(),
            Some("API create() missing 'project' attribute: {\"subject\" => \"no project\"}")
        );
    }

    /// Keep create and update multi-link type faults distinct in REST.
    #[test]
    fn multi_link_type_fault_lists_update_hash_class() {
        let mut entity = schema::Entity::default();
        entity.fields.insert(
            "shots".into(),
            schema::Field {
                display_column_id: None,
                data_type: FieldType::new("multi_entity", Default::default()).unwrap(),
                display_name: None,
                description: None,
                storage: schema::FieldStorage::None,
            },
        );
        for (method, rest_classes) in [("create", "[Array]"), ("update", "[Array, Hash]")] {
            let fields = [json!({"field_name": "shots", "value": null})];
            let ReadError::Structured(fault) = validate_fields(
                &Schema::default(),
                method,
                "Asset",
                &entity,
                &fields,
                ValueRules::Rpc,
            )
            .unwrap_err() else {
                panic!("expected a structured fault");
            };
            assert_eq!(
                fault.message,
                format!(
                    "API {method}() Asset.shots expected [Array] data type(s) but got NilClass:\nnil"
                )
            );
            assert_eq!(
                fault.summary.as_deref(),
                Some(format!("API {method}() Asset.shots expected {rest_classes} data type(s) but got NilClass: nil").as_str())
            );
        }
    }

    /// Keep a missing mutation target's REST detail and original RPC message.
    #[test]
    fn missing_record_has_reference_detail() {
        let ReadError::Structured(fault) = missing_record_fault("update", "Note", 999_999_999)
        else {
            panic!("expected a structured fault");
        };
        assert_eq!(
            fault.message,
            "API update() CRUD ERROR #3: Entity of type [Note] with id=999999999 does not exist."
        );
        assert_eq!(fault.summary.as_deref(), Some("Not Found"));
        assert_eq!(
            fault.detail.as_deref(),
            Some("Entity of type [Note] with id=999999999 does not exist.")
        );
        assert!(matches!(
            fault.kind,
            super::super::fault::FaultKind::NotFound
        ));
    }

    /// Preserve both observed formats for unknown mutation fields.
    #[test]
    fn unknown_field_has_transport_specific_text() {
        let entry = json!({"field_name": "sg_does_not_exist", "value": "x"});
        let ReadError::Structured(fault) =
            unknown_field_fault("create", "Asset", "sg_does_not_exist", &entry)
        else {
            panic!("expected a structured fault");
        };
        assert_eq!(
            fault.message,
            format!(
                "API create() Asset.sg_does_not_exist doesn't exist:\n{}",
                super::super::read::ruby_value(&entry)
            )
        );
        assert_eq!(
            fault.summary.as_deref(),
            Some("API create() Asset.sg_does_not_exist doesn't exist.")
        );
        assert!(fault.field.is_none());
    }

    /// Keep reference punctuation for read-only and create-only fields.
    #[test]
    fn readonly_field_has_transport_specific_text() {
        let entry = json!({"field_name": "admin", "value": true});
        let ReadError::Structured(error) =
            readonly_field_fault("create", "Page", "admin", "is read only", &entry)
        else {
            panic!("expected a structured fault");
        };
        assert_eq!(
            error.message,
            "API create() Page.admin is read only:\n{\"field_name\" => \"admin\", \"value\" => true}"
        );
        assert_eq!(
            error.summary.as_deref(),
            Some("API create() Page.admin is read only.")
        );
    }

    /// Keep a subrequest's structured REST fault while wrapping its RPC text.
    #[test]
    fn batch_preserves_structured_validation_fault() {
        let entry = json!({"field_name": "missing", "value": "x"});
        let error = unknown_field_fault("create", "Asset", "missing", &entry);
        let ReadError::Structured(error) = batch_fault(2, error) else {
            panic!("expected a structured fault");
        };
        assert!(error.message.starts_with(
            "API batch() request with index 2 failed.  All requests rolled back.\nAPI create()"
        ));
        assert_eq!(
            error.summary.as_deref(),
            Some("API create() Asset.missing doesn't exist.")
        );
        assert!(matches!(
            error.kind,
            super::super::fault::FaultKind::Validation
        ));
    }

    /// Keep a dependency type error's REST title when it is returned from a batch.
    #[test]
    fn batch_dependency_type_keeps_rest_title() {
        let error = super::super::dependency::validate_type(true, &json!("bogus")).unwrap_err();
        let ReadError::Structured(error) = batch_fault(0, error) else {
            panic!("expected a structured fault");
        };
        assert!(error.message.starts_with("API batch() request with index 0 failed.  All requests rolled back.\nAPI create() CRUD ERROR #6: "));
        assert_eq!(
            error.summary.as_deref(),
            Some(
                "Create failed for [TaskDependency]: Validation failed: Dependency type Dependency type 'bogus' is invalid, accepted values are finish-to-start-next-day, start-to-start, finish-to-finish, start-to-finish-next-day."
            )
        );
        assert!(matches!(
            error.kind,
            super::super::fault::FaultKind::CrudWithUuid
        ));
        let Err(ReadError::Structured(update)) =
            super::super::dependency::validate_type(false, &json!("bogus"))
        else {
            panic!("expected structured dependency update fault");
        };
        assert!(matches!(update.kind, super::super::fault::FaultKind::Crud));
    }

    /// Convert a structured update failure into the corresponding create fault.
    #[test]
    fn create_wraps_structured_update_failure() {
        let error = super::super::fault::crud_failure(
            "update",
            5,
            "Update failed for [Note.project]: Project expected, got Shot".into(),
        );
        let ReadError::Structured(error) = create_update_fault("Note", error) else {
            panic!("expected a structured fault");
        };
        let summary = "Invalid field value, update failed [5 - Update failed for [Note.project]: Project expected, got Shot]";
        assert_eq!(
            error.message,
            format!("API create() CRUD ERROR #6: {summary}")
        );
        assert_eq!(error.summary.as_deref(), Some(summary));
    }

    /// Keep a bad reference's create and update fault titles distinct.
    #[test]
    fn illegal_link_preserves_create_and_update_titles() {
        let ReadError::Structured(update) = illegal_link("Note", "project") else {
            panic!("expected a structured fault");
        };
        assert_eq!(
            update.summary.as_deref(),
            Some("Update failed for [Note.project]: Value is not legal.")
        );
        let ReadError::Structured(create) =
            create_update_fault("Note", ReadError::Structured(update))
        else {
            panic!("expected a structured fault");
        };
        assert_eq!(
            create.summary.as_deref(),
            Some(
                "Invalid field value, update failed [5 - Update failed for [Note.project]: Value is not legal.]"
            )
        );
    }

    /// Retain the source's UUID distinction when creation wraps an update failure.
    #[test]
    fn create_update_fault_metadata_depends_on_entity() {
        for (name, with_uuid) in [
            ("Asset", true),
            ("Project", true),
            ("Task", true),
            ("WorkDayRule", true),
            ("Page", false),
            ("PageSetting", false),
        ] {
            let message = format!(
                "API update() CRUD ERROR #5: Update failed for [{name}.field]: Invalid statement."
            );
            for error in [
                fault(message.clone()),
                super::super::fault::crud_failure(
                    "update",
                    5,
                    format!("Update failed for [{name}.field]: Invalid statement."),
                ),
            ] {
                let ReadError::Structured(error) = create_update_fault(name, error) else {
                    panic!("expected structured create fault");
                };
                assert_eq!(
                    error.message,
                    format!(
                        "API create() CRUD ERROR #6: Invalid field value, update failed [5 - Update failed for [{name}.field]: Invalid statement.]"
                    )
                );
                assert_eq!(
                    matches!(error.kind, super::super::fault::FaultKind::CrudWithUuid),
                    with_uuid
                );
            }
        }
    }
}
