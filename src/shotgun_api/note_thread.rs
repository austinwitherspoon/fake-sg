//! Shotgun `note_thread_read()` (RPC `note_thread_contents`) implementation.
//!
//! A thread is the Note followed by its active Replies and the active records
//! in `Note.attachments`, oldest first. Behavior observed on a real site:
//!
//! - The Note always comes first, even when a Reply or Attachment is older.
//! - Replies and Attachments sort by `created_at`; at equal times Replies come
//!   before Attachments, then lower IDs first.
//! - The Note has `type`, `id`, the requested `entity_fields["Note"]` in
//!   request order (unknown fields and paths through multi-entity links are
//!   left out), then `content`, `created_at`, and `created_by` unless already
//!   present. Attachments work the same way with `created_by` and
//!   `created_at` as defaults.
//! - Replies always have `type`, `id`, `content`, `user`, and `created_at`;
//!   requested Reply fields are ignored, and `user` also carries the author's
//!   `image`.
//! - A draft Note's thread is `[null]`. Retired, unknown, and zero IDs fault
//!   with `Not Found`.
//!
//! The response is a bare JSON array, not wrapped in `results`.

use std::cmp::Ordering;

use rusqlite::Connection;
use serde_json::{Map, Value, json};

use crate::{database::Database, schema::Schema};

use super::{
    fault::{Fault, FaultKind, OpError},
    identity::Claim,
    read::{self, ReadResult, VisibilityMode, ruby_value},
};

/// Fields every Note in a thread carries after the requested ones.
const NOTE_DEFAULTS: [&str; 3] = ["content", "created_at", "created_by"];
/// Fields every Attachment in a thread carries after the requested ones.
const ATTACHMENT_DEFAULTS: [&str; 2] = ["created_by", "created_at"];

/// Report a missing Note with the source's REST detail and RPC message.
fn missing_note(note_id: i64) -> OpError {
    OpError::Fault(Fault {
        code: 103,
        omit_rpc_code: false,
        message: "Not Found".into(),
        summary: Some("Not Found".into()),
        field: None,
        detail: Some(format!("Note: {note_id} not found")),
        kind: FaultKind::NotFound,
    })
}

/// Read a Note thread or return a structured fault preserving the source's RPC code.
pub(super) fn note_thread_contents(
    schema: &Schema,
    database: &Database,
    params: Option<&Value>,
    claim: Option<&Claim>,
) -> Result<Value, OpError> {
    let empty = Value::Object(Map::new());
    let params = params.unwrap_or(&empty);
    let Some(object) = params.as_object() else {
        return Err(OpError::rpc_fault(
            format!(
                "API note_thread_contents() invalid/missing hash method argument:\n{}",
                ruby_value(params)
            ),
            Some(103),
        ));
    };
    let Some(note_id) = object.get("note_id").and_then(Value::as_i64) else {
        return Err(OpError::rpc_fault(
            format!(
                "API note_thread_contents() 'note_id' missing:\n{}",
                ruby_value(params)
            ),
            Some(103),
        ));
    };
    if note_id < 0 {
        return Err(OpError::rpc_fault(
            "Uncaught exception! Every request must contain a note_id",
            None,
        ));
    }
    let requested = match requested_fields(object.get("entity_fields")) {
        Ok(requested) => requested,
        Err(message) => return Err(OpError::rpc_fault(message, None)),
    };
    let mut database = database.open_read_only()?;
    let transaction = database.transaction()?;
    super::write::initialize_actor(schema, &transaction, claim)?;
    super::user_state::initialize(&transaction)?;
    let note_fields = with_defaults(requested.get("Note"), &NOTE_DEFAULTS);
    let mut lookup = note_fields.clone();
    lookup.extend(["publish_status".to_owned(), "attachments".to_owned()]);
    let Some(note) = read_records(schema, &transaction, "Note", &[note_id], &lookup)?
        .into_iter()
        .next()
    else {
        return Err(missing_note(note_id));
    };
    if note.get("publish_status").and_then(Value::as_str) == Some("draft") {
        return Ok(json!([null]));
    }
    let attachment_ids: Vec<i64> = note
        .get("attachments")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|link| link.get("id").and_then(Value::as_i64))
        .collect();
    let mut entries = Vec::new();
    let reply_fields = [
        "content",
        "user",
        "created_at",
        "user.HumanUser.image",
        "user.ApiUser.image",
    ]
    .map(str::to_owned);
    for reply in read_replies(schema, &transaction, note_id, &reply_fields)? {
        entries.push(reply_entry(&reply));
    }
    let attachment_fields = with_defaults(requested.get("Attachment"), &ATTACHMENT_DEFAULTS);
    if !attachment_ids.is_empty() {
        for attachment in read_records(
            schema,
            &transaction,
            "Attachment",
            &attachment_ids,
            &attachment_fields,
        )? {
            entries.push(ordered_entry(&attachment, &attachment_fields));
        }
    }
    entries.sort_by(compare_entries);
    let mut thread = vec![ordered_entry(&note, &note_fields)];
    thread.extend(entries);
    transaction.commit()?;
    Ok(Value::Array(thread))
}

/// Parse `entity_fields` into each entity type's requested field names.
///
/// `null` means none. The source's Ruby code fails on other shapes with the
/// errors returned here as messages.
fn requested_fields(
    value: Option<&Value>,
) -> Result<std::collections::BTreeMap<String, Vec<String>>, &'static str> {
    let mut requested = std::collections::BTreeMap::new();
    let object = match value {
        None | Some(Value::Null) => return Ok(requested),
        Some(Value::Object(object)) => object,
        Some(Value::Array(_) | Value::Number(_)) => {
            return Err("Uncaught exception! no implicit conversion of String into Integer");
        }
        Some(_) => return Ok(requested),
    };
    for entity_type in ["Note", "Attachment"] {
        let names = match object.get(entity_type) {
            None | Some(Value::Null) => continue,
            Some(Value::Array(names)) => names,
            Some(_) => {
                return Err("Uncaught exception! no implicit conversion of Array into String");
            }
        };
        let mut fields = Vec::new();
        for name in names {
            let Some(name) = name.as_str() else {
                return Err("Uncaught exception! undefined method '[]' for nil");
            };
            fields.push(name.to_owned());
        }
        requested.insert(entity_type.to_owned(), fields);
    }
    Ok(requested)
}

/// Combine requested fields with an entity type's defaults, without `id`,
/// `type`, or repeats.
fn with_defaults(requested: Option<&Vec<String>>, defaults: &[&str]) -> Vec<String> {
    let mut fields: Vec<String> = Vec::new();
    let names = requested
        .into_iter()
        .flatten()
        .map(String::as_str)
        .chain(defaults.iter().copied());
    for name in names {
        if name != "id" && name != "type" && !fields.iter().any(|field| field == name) {
            fields.push(name.to_owned());
        }
    }
    fields
}

/// Read active records of one type by ID with the given fields.
fn read_records(
    schema: &Schema,
    transaction: &Connection,
    entity_type: &str,
    ids: &[i64],
    fields: &[String],
) -> ReadResult<Vec<Map<String, Value>>> {
    read_where(
        schema,
        transaction,
        entity_type,
        json!({"path": "id", "relation": "in", "values": ids}),
        fields,
    )
}

/// Read a Note's active Replies with the given fields.
fn read_replies(
    schema: &Schema,
    transaction: &Connection,
    note_id: i64,
    fields: &[String],
) -> ReadResult<Vec<Map<String, Value>>> {
    if !schema.entities.contains_key("Reply") {
        return Ok(Vec::new());
    }
    read_where(
        schema,
        transaction,
        "Reply",
        json!({"path": "entity", "relation": "is", "values": [{"type": "Note", "id": note_id}]}),
        fields,
    )
}

/// Read every active record of one type matching a single condition.
fn read_where(
    schema: &Schema,
    transaction: &Connection,
    entity_type: &str,
    condition: Value,
    fields: &[String],
) -> ReadResult<Vec<Map<String, Value>>> {
    read::read_all(
        schema,
        transaction,
        json!({
            "type": entity_type,
            "return_fields": fields,
            "filters": {"logical_operator": "and", "conditions": [condition]},
            "return_only": "active",
            "include_archived_projects": true,
            "_fake_sg_include_drafts": true,
        }),
        VisibilityMode::Read,
    )
}

/// Lay out a Note or Attachment as `type`, `id`, then the given fields that the read returned.
fn ordered_entry(record: &Map<String, Value>, fields: &[String]) -> Value {
    let mut entry = Map::new();
    for key in ["type", "id"] {
        entry.insert(
            key.to_owned(),
            record.get(key).cloned().unwrap_or(Value::Null),
        );
    }
    for field in fields {
        if let Some(value) = record.get(field) {
            let value = if field == "filename" && value.is_null() {
                record
                    .get("this_file")
                    .filter(|file| file.get("link_type").and_then(Value::as_str) == Some("upload"))
                    .and_then(|file| file.get("name"))
                    .cloned()
                    .unwrap_or_else(|| value.clone())
            } else {
                value.clone()
            };
            entry.insert(field.clone(), value);
        }
    }
    Value::Object(entry)
}

/// Lay out a Reply with its fixed keys and the author's image inside `user`.
fn reply_entry(record: &Map<String, Value>) -> Value {
    let mut user = record.get("user").cloned().unwrap_or(Value::Null);
    if let Value::Object(object) = &mut user {
        let kind = object
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let image = record
            .get(&format!("user.{kind}.image"))
            .cloned()
            .unwrap_or(Value::Null);
        object.insert("image".to_owned(), image);
    }
    json!({
        "type": record.get("type").cloned().unwrap_or(Value::Null),
        "id": record.get("id").cloned().unwrap_or(Value::Null),
        "content": record.get("content").cloned().unwrap_or(Value::Null),
        "user": user,
        "created_at": record.get("created_at").cloned().unwrap_or(Value::Null),
    })
}

/// Order thread entries by creation time, Replies before Attachments, then ID.
fn compare_entries(left: &Value, right: &Value) -> Ordering {
    let key = |entry: &Value| {
        (
            entry
                .get("created_at")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            entry.get("type").and_then(Value::as_str) != Some("Reply"),
            entry.get("id").and_then(Value::as_i64).unwrap_or_default(),
        )
    };
    key(left).cmp(&key(right))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Keep a missing Note's REST detail without changing its RPC fault.
    #[test]
    fn missing_note_has_reference_detail() {
        let OpError::Fault(fault) = missing_note(2_000_000_000) else {
            panic!("expected a structured fault");
        };
        assert_eq!(fault.code, 103);
        assert_eq!(fault.message, "Not Found");
        assert!(matches!(fault.kind, FaultKind::NotFound));
        assert_eq!(fault.detail.as_deref(), Some("Note: 2000000000 not found"));
    }

    /// Defaults follow requested fields and skip `id`, `type`, and repeats.
    #[test]
    fn defaults_follow_requested_fields() {
        let requested = vec!["subject".to_owned(), "id".to_owned(), "content".to_owned()];
        assert_eq!(
            with_defaults(Some(&requested), &NOTE_DEFAULTS),
            ["subject", "content", "created_at", "created_by"]
        );
    }

    /// Malformed `entity_fields` produce the source's Ruby errors.
    #[test]
    fn malformed_entity_fields_fail_like_ruby() {
        assert!(requested_fields(Some(&json!([]))).is_err());
        assert_eq!(
            requested_fields(Some(&json!({"Note": "subject"}))).unwrap_err(),
            "Uncaught exception! no implicit conversion of Array into String"
        );
        assert_eq!(
            requested_fields(Some(&json!({"Note": [1]}))).unwrap_err(),
            "Uncaught exception! undefined method '[]' for nil"
        );
        assert!(
            requested_fields(Some(&json!({"Note": null})))
                .unwrap()
                .is_empty()
        );
    }
}
