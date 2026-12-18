//! Decide whether a field can be edited at all, before permission rules.
//!
//! Shotgun's `editable` field property combines two things: whether the field
//! can ever be written, and whether the caller's permission role lets them
//! update it. A clone sees only the combination for the cloning user, so a
//! read-only user's clone would mark every field read only. Clones therefore
//! store this module's caller-independent answer, and schema reads narrow it
//! for each caller (see `permissions::field_updatable`).
//!
//! On a reference site, a field's JavaScript metadata predicted the
//! caller-independent value for every field that has JavaScript metadata:
//! `read_only` and `create_only` fields, and computed `summary`,
//! `pivot_column`, and `calculated` fields, are never editable. Every other
//! non-editable field there was explained by the cloning admin's own rules.
//! Fields without JavaScript metadata carry no such hint, so the few of those
//! that the source refuses to write are listed in
//! [`READ_ONLY_WITHOUT_JAVASCRIPT`].

use serde_json::Value;

/// Data types whose values the source computes, so no caller can write them.
const COMPUTED_TYPES: [&str; 3] = ["summary", "pivot_column", "calculated"];

/// Fields without JavaScript metadata that the source refuses to write.
///
/// Their official metadata looks like any editable field's, so it can't tell
/// them apart. Each was refused as `is read only` (or, for `Note.meta`,
/// accepted only on create) by an admin on a reference site.
const READ_ONLY_WITHOUT_JAVASCRIPT: [(&str, &str); 7] = [
    ("Note", "meta"),
    ("Note", "otio_playable"),
    ("Shot", "smart_cut_summary_display"),
    ("Shot", "smart_duration_summary_display"),
    ("Shot", "smart_working_duration"),
    ("Task", "workload_assignee_count"),
    ("Version", "otio_playable"),
];

/// Tell whether a field can ever be edited, whatever the caller's role.
///
/// `data_type` is the field's Shotgun data type and `javascript` its
/// JavaScript metadata, if any. `source_editable` is the `editable` value the
/// source reported: for a field without JavaScript metadata, a source that
/// called it editable is believed, since rules can only take editability away.
pub fn inherently_editable(
    entity: &str,
    field: &str,
    data_type: &str,
    javascript: Option<&Value>,
    source_editable: Option<bool>,
) -> bool {
    if COMPUTED_TYPES.contains(&data_type) {
        return false;
    }
    match javascript {
        Some(javascript) => {
            let flag = |key: &str| javascript.get(key).and_then(Value::as_bool) == Some(true);
            !flag("read_only") && !flag("create_only")
        }
        None => {
            source_editable == Some(true)
                || !READ_ONLY_WITHOUT_JAVASCRIPT.contains(&(entity, field))
        }
    }
}

/// Tell whether every caller may update a field, whatever their role.
///
/// The source marks per-user fields, such as `Project.current_user_favorite`
/// or `HumanUser.ui_theme`, with `fundamental: "read-write"` in their
/// JavaScript metadata. They stayed editable for a role denying all updates.
pub fn fundamentally_writable(javascript: Option<&Value>) -> bool {
    javascript
        .and_then(|javascript| javascript.get("fundamental"))
        .and_then(Value::as_str)
        == Some("read-write")
}

/// Replace the `value` of an official field's `editable` property.
///
/// Leaves metadata without an `editable` object unchanged.
pub fn set_editable(official: &mut Value, editable: bool) {
    if let Some(property) = official.get_mut("editable").and_then(Value::as_object_mut) {
        property.insert("value".to_owned(), Value::Bool(editable));
    }
}

#[cfg(test)]
mod tests {
    //! Check the caller-independent editability rules.

    use serde_json::json;

    use super::*;

    /// JavaScript flags and computed types decide fields that have JavaScript metadata.
    #[test]
    fn javascript_flags_decide() {
        let plain = json!({"read_only": false});
        assert!(inherently_editable(
            "Asset",
            "code",
            "text",
            Some(&plain),
            Some(false)
        ));
        let read_only = json!({"read_only": true});
        assert!(!inherently_editable(
            "Asset",
            "id",
            "number",
            Some(&read_only),
            Some(true)
        ));
        let create_only = json!({"create_only": true});
        assert!(!inherently_editable(
            "Asset",
            "created_at",
            "date_time",
            Some(&create_only),
            None
        ));
        assert!(!inherently_editable(
            "Asset",
            "open_notes_count",
            "summary",
            Some(&plain),
            None
        ));
    }

    /// Fields without JavaScript metadata are editable unless listed or computed.
    #[test]
    fn fields_without_javascript_use_the_list() {
        assert!(inherently_editable(
            "Shot",
            "smart_cut_in",
            "number",
            None,
            Some(false)
        ));
        assert!(!inherently_editable(
            "Shot",
            "smart_working_duration",
            "number",
            None,
            Some(false)
        ));
        assert!(inherently_editable(
            "Shot",
            "smart_working_duration",
            "number",
            None,
            Some(true)
        ));
        assert!(!inherently_editable(
            "Task",
            "workload_per_day",
            "calculated",
            None,
            Some(true)
        ));
    }

    /// Only `fundamental: "read-write"` marks a field writable for every role.
    #[test]
    fn fundamental_read_write_fields() {
        assert!(fundamentally_writable(Some(
            &json!({"fundamental": "read-write"})
        )));
        assert!(!fundamentally_writable(Some(
            &json!({"fundamental": "read"})
        )));
        assert!(!fundamentally_writable(None));
    }

    /// Only an existing `editable` property is changed.
    #[test]
    fn sets_existing_editable_value() {
        let mut official = json!({"editable": {"editable": false, "value": false}});
        set_editable(&mut official, true);
        assert_eq!(
            official,
            json!({"editable": {"editable": false, "value": true}})
        );
        let mut bare = json!({"name": {"value": "Id"}});
        set_editable(&mut bare, true);
        assert_eq!(bare, json!({"name": {"value": "Id"}}));
    }
}
