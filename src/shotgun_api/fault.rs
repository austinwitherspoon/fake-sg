//! Structured operation faults shared by the API transports.

use std::fmt;

use serde_json::Value;

use super::read::ReadError;

/// Preserve both transport messages for an invalid entity hash or hash ID.
pub(crate) fn invalid_entity_hash(method: &str, part: &str, value: &Value) -> ReadError {
    let prefix = format!("API {method}() invalid/missing entity hash{part}:");
    ReadError::Structured(Box::new(Fault {
        code: 104,
        omit_rpc_code: false,
        message: format!("{prefix}\n{}", super::read::ruby_value(value)),
        summary: Some(format!("{prefix} {}", super::ruby::inspect(value))),
        field: None,
        detail: None,
        kind: FaultKind::Validation,
    }))
}

/// Describe an invalid entity hash type in both observed transport formats.
pub(crate) fn invalid_entity_hash_type(method: &str, value: &Value, valid: &str) -> ReadError {
    let prefix = format!("API {method}() invalid/missing entity hash string 'type':");
    ReadError::Structured(Box::new(Fault {
        code: 104,
        omit_rpc_code: false,
        message: format!(
            "{prefix}\n{}\nValid entity types:\n{valid}",
            super::read::ruby_value(value)
        ),
        summary: Some(format!(
            "{prefix} {} Valid entity types: {valid}",
            super::ruby::inspect(value)
        )),
        field: None,
        detail: None,
        kind: FaultKind::Validation,
    }))
}

/// Describe an invalid field value with each transport's accepted class list.
pub(crate) fn invalid_field_type(
    method: &str,
    entity: &str,
    field: &str,
    rpc_classes: &str,
    rest_classes: &str,
    value: &Value,
) -> ReadError {
    let prefix = format!("API {method}() {entity}.{field} expected");
    let class = super::write::ruby_class(value);
    ReadError::Structured(Box::new(Fault {
        code: 104,
        omit_rpc_code: false,
        message: format!(
            "{prefix} {rpc_classes} data type(s) but got {class}:\n{}",
            super::read::ruby_value(value)
        ),
        summary: Some(format!(
            "{prefix} {rest_classes} data type(s) but got {class}: {}",
            super::read::ruby_value(value)
        )),
        field: None,
        detail: None,
        kind: FaultKind::Validation,
    }))
}

/// Preserve the RPC and REST versions of a malformed or out-of-range color.
pub(crate) fn invalid_color(method: &str, value: &Value, valid_format: bool) -> ReadError {
    let category = if valid_format {
        "range in"
    } else {
        "format for"
    };
    let prefix = format!("API {method}() invalid {category} color value:");
    let explanation = "Correct format is '127,127,127' with values from 0 to 255 inclusive.";
    ReadError::Structured(Box::new(Fault {
        code: 104,
        omit_rpc_code: false,
        message: format!(
            "{prefix}\n{}\n{explanation}",
            super::read::ruby_value(value)
        ),
        summary: Some(format!(
            "{prefix} {} {explanation}",
            super::ruby::inspect(value)
        )),
        field: None,
        detail: None,
        kind: FaultKind::Validation,
    }))
}

/// Report a date filter value that is not a `YYYY-MM-DD` calendar date.
///
/// The text is the same on both transports; REST reports it as invalid data (code 103).
pub(crate) fn invalid_date(text: &str) -> ReadError {
    let message = format!("Invalid date format: {text}. Correct format is: 2011-01-21");
    ReadError::Structured(Box::new(Fault {
        code: 104,
        omit_rpc_code: false,
        message: message.clone(),
        summary: Some(message),
        field: None,
        detail: None,
        kind: FaultKind::Validation,
    }))
}

/// Preserve the transports' different explanations of valid datetime formats.
pub(crate) fn invalid_datetime(text: &str) -> ReadError {
    let prefix =
        format!("Invalid date time format: {text}. Correct format is 2011-01-21T13:26:09Z (UTC)");
    ReadError::Structured(Box::new(Fault {
        code: 104,
        omit_rpc_code: false,
        message: format!("{prefix} or 2011-01-21T13:26:09-07:00 (UTC Offset)"),
        summary: Some(format!(
            "{prefix}, 2011-01-21T13:26:09-07:00 (UTC Offset) or any ISO8601 compatible string."
        )),
        field: None,
        detail: None,
        kind: FaultKind::Validation,
    }))
}

/// Keep a CRUD failure's full RPC message and its unprefixed REST title.
pub(crate) fn crud_failure(method: &str, number: u32, detail: String) -> ReadError {
    ReadError::Structured(Box::new(Fault {
        code: 104,
        omit_rpc_code: false,
        message: format!("API {method}() CRUD ERROR #{number}: {detail}"),
        summary: Some(detail),
        field: None,
        detail: None,
        kind: FaultKind::Crud,
    }))
}

/// Mark a CRUD failure whose REST envelope includes an event UUID.
pub(crate) fn crud_failure_with_uuid(method: &str, number: u32, detail: String) -> ReadError {
    let ReadError::Structured(mut fault) = crud_failure(method, number, detail) else {
        unreachable!("CRUD failures are structured");
    };
    fault.kind = FaultKind::CrudWithUuid;
    ReadError::Structured(fault)
}

/// Report a field update failure raised while creating a record.
///
/// The source wraps it in a create CRUD fault. Captured Asset, Project, Task,
/// and WorkDayRule creates attach an event UUID to it, while Page and
/// PageSetting creates do not, so only those observed types carry one.
pub(crate) fn create_field_failure(entity: &str, detail: &str) -> ReadError {
    let title = format!("Invalid field value, update failed [5 - {detail}]");
    if matches!(entity, "Asset" | "Project" | "Task" | "WorkDayRule") {
        crud_failure_with_uuid("create", 6, title)
    } else {
        crud_failure("create", 6, title)
    }
}

/// A client-facing fault with its original RPC message and optional REST details.
#[derive(Debug)]
#[allow(
    dead_code,
    reason = "REST rendering will consume the optional fields in the next phase"
)]
pub(crate) struct Fault {
    pub(crate) code: i64,
    /// Some JSON-RPC methods omit the error code from their fault envelope.
    pub(crate) omit_rpc_code: bool,
    pub(crate) message: String,
    pub(crate) summary: Option<String>,
    pub(crate) field: Option<String>,
    pub(crate) detail: Option<String>,
    pub(crate) kind: FaultKind,
}

/// Classification of a fault when a source-specific kind is known.
#[derive(Debug)]
#[allow(
    dead_code,
    reason = "Fault families are classified as they migrate to structured errors"
)]
pub(crate) enum FaultKind {
    /// The existing engine has not yet classified this fault.
    Unclassified,
    /// The request failed a validation check.
    Validation,
    /// The shared operation failed with a source CRUD error.
    Crud,
    /// The source also associates this CRUD error with an event UUID.
    CrudWithUuid,
    /// The requested resource does not exist.
    NotFound,
    /// The caller could not authenticate.
    Auth,
}

/// Separate client-facing operation faults from internal failures.
#[derive(Debug)]
pub(crate) enum OpError {
    Fault(Fault),
    Internal(Box<dyn std::error::Error + Send + Sync>),
}

impl OpError {
    /// Preserve a fault whose JSON-RPC envelope may omit its error code.
    pub(crate) fn rpc_fault(message: impl Into<String>, code: Option<i64>) -> Self {
        Self::Fault(Fault {
            code: code.unwrap_or(104),
            omit_rpc_code: code.is_none(),
            message: message.into(),
            summary: None,
            field: None,
            detail: None,
            kind: FaultKind::Unclassified,
        })
    }

    /// Preserve an engine error while assigning the operation's RPC fault code.
    pub(crate) fn from_read(error: ReadError, code: i64) -> Self {
        match error {
            ReadError::Fault(message) => Self::Fault(Fault {
                code,
                omit_rpc_code: false,
                message,
                summary: None,
                field: None,
                detail: None,
                kind: FaultKind::Unclassified,
            }),
            ReadError::Structured(fault) => {
                let mut fault = *fault;
                fault.code = code;
                Self::Fault(fault)
            }
            ReadError::Internal(error) => Self::Internal(error),
        }
    }
}

impl From<ReadError> for OpError {
    /// Preserve engine failures from operations that normally use RPC code 104.
    fn from(error: ReadError) -> Self {
        Self::from_read(error, 104)
    }
}

impl From<rusqlite::Error> for OpError {
    /// Preserve SQLite failures as internal errors rather than API faults.
    fn from(error: rusqlite::Error) -> Self {
        Self::Internal(Box::new(error))
    }
}

impl fmt::Display for OpError {
    /// Display the original message or the underlying internal error.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Fault(fault) => formatter.write_str(&fault.message),
            Self::Internal(error) => fmt::Display::fmt(error, formatter),
        }
    }
}

impl std::error::Error for OpError {}

#[cfg(test)]
mod tests {
    use super::*;

    /// Keep reference datetime explanations distinct without changing RPC faults.
    #[test]
    fn invalid_datetime_preserves_transport_formats() {
        let ReadError::Structured(fault) = invalid_datetime("bad") else {
            panic!("expected structured datetime fault");
        };
        assert_eq!(
            fault.message,
            "Invalid date time format: bad. Correct format is 2011-01-21T13:26:09Z (UTC) or 2011-01-21T13:26:09-07:00 (UTC Offset)"
        );
        assert_eq!(
            fault.summary.as_deref(),
            Some(
                "Invalid date time format: bad. Correct format is 2011-01-21T13:26:09Z (UTC), 2011-01-21T13:26:09-07:00 (UTC Offset) or any ISO8601 compatible string."
            )
        );
        assert!(matches!(fault.kind, FaultKind::Validation));
        assert!(fault.field.is_none());
    }

    /// Keep reference punctuation for malformed link hashes and IDs.
    #[test]
    fn invalid_entity_hash_preserves_transport_formats() {
        for (part, value, expected) in [
            ("", serde_json::json!("x"), "\"x\""),
            (
                " integer 'id'",
                serde_json::json!({"type": "Shot"}),
                "{\"type\" => \"Shot\"}",
            ),
        ] {
            let ReadError::Structured(fault) = invalid_entity_hash("read", part, &value) else {
                panic!("expected a structured fault");
            };
            let prefix = format!("API read() invalid/missing entity hash{part}:");
            assert_eq!(fault.message, format!("{prefix}\n{expected}"));
            assert_eq!(
                fault.summary.as_deref(),
                Some(format!("{prefix} {expected}").as_str())
            );
        }
    }

    /// Keep the REST-only String class in checkbox type errors.
    #[test]
    fn checkbox_value_type_has_transport_specific_classes() {
        let ReadError::Structured(fault) = invalid_field_type(
            "create",
            "Asset",
            "sg_fake_sg_checkbox",
            "[FalseClass, TrueClass]",
            "[String, FalseClass, TrueClass]",
            &Value::Null,
        ) else {
            panic!("expected a structured fault");
        };
        assert_eq!(
            fault.message,
            "API create() Asset.sg_fake_sg_checkbox expected [FalseClass, TrueClass] data type(s) but got NilClass:\nnil"
        );
        assert_eq!(
            fault.summary.as_deref(),
            Some(
                "API create() Asset.sg_fake_sg_checkbox expected [String, FalseClass, TrueClass] data type(s) but got NilClass: nil"
            )
        );
    }

    /// Keep reference entity-type lists intact while changing only the transport separators.
    #[test]
    fn invalid_entity_type_preserves_transport_formats() {
        let value = serde_json::json!({"type": "Nope", "id": 1});
        let valid = "[\"Asset\",\n \"Shot\"]";
        let ReadError::Structured(fault) = invalid_entity_hash_type("read", &value, valid) else {
            panic!("expected a structured fault");
        };
        assert_eq!(
            fault.message,
            "API read() invalid/missing entity hash string 'type':\n{\"type\" => \"Nope\", \"id\" => 1}\nValid entity types:\n[\"Asset\",\n \"Shot\"]"
        );
        assert_eq!(
            fault.summary.as_deref(),
            Some(
                "API read() invalid/missing entity hash string 'type': {\"type\" => \"Nope\", \"id\" => 1} Valid entity types: [\"Asset\",\n \"Shot\"]"
            )
        );
        assert!(fault.field.is_none());
    }

    /// Keep color fault punctuation and the two transport-specific layouts.
    #[test]
    fn invalid_color_preserves_transport_formats() {
        for (value, valid_format, category, inspected) in [
            (serde_json::json!("red"), false, "format for", "\"red\""),
            (
                serde_json::json!("256,0,0"),
                true,
                "range in",
                "\"256,0,0\"",
            ),
        ] {
            let ReadError::Structured(fault) = invalid_color("update", &value, valid_format) else {
                panic!("expected a structured fault");
            };
            let prefix = format!("API update() invalid {category} color value:");
            let explanation =
                "Correct format is '127,127,127' with values from 0 to 255 inclusive.";
            assert_eq!(
                fault.message,
                format!("{prefix}\n{inspected}\n{explanation}")
            );
            assert_eq!(
                fault.summary.as_deref(),
                Some(format!("{prefix} {inspected} {explanation}").as_str())
            );
            assert!(matches!(fault.kind, FaultKind::Validation));
        }
    }

    /// Preserve the source message and operation-specific code when adapting a fault.
    #[test]
    fn wraps_fault_without_changing_the_message() {
        for code in [103, 104] {
            let error = OpError::from_read(ReadError::Fault("API read() bad field".into()), code);
            let OpError::Fault(fault) = error else {
                panic!("expected an operation fault");
            };
            assert_eq!(fault.code, code);
            assert_eq!(fault.message, "API read() bad field");
            assert!(fault.summary.is_none());
            assert!(fault.field.is_none());
            assert!(fault.detail.is_none());
            assert!(matches!(fault.kind, FaultKind::Unclassified));
        }
    }

    /// Keep a database failure internal instead of rendering it as a client fault.
    #[test]
    fn preserves_internal_errors() {
        let error = ReadError::from(rusqlite::Error::InvalidQuery);
        assert!(matches!(
            OpError::from_read(error, 103),
            OpError::Internal(_)
        ));
    }

    /// Keep structured transport details when an engine error crosses the operation boundary.
    #[test]
    fn preserves_structured_error_details() {
        let error = ReadError::Structured(Box::new(Fault {
            code: 104,
            omit_rpc_code: false,
            message: "RPC message".into(),
            summary: Some("REST title".into()),
            field: Some("Asset.code".into()),
            detail: Some("invalid".into()),
            kind: FaultKind::Validation,
        }));
        let OpError::Fault(fault) = OpError::from_read(error, 103) else {
            panic!("expected a structured fault");
        };
        assert_eq!(fault.code, 103);
        assert_eq!(fault.message, "RPC message");
        assert_eq!(fault.summary.as_deref(), Some("REST title"));
        assert_eq!(fault.field.as_deref(), Some("Asset.code"));
        assert_eq!(fault.detail.as_deref(), Some("invalid"));
        assert!(matches!(fault.kind, FaultKind::Validation));
    }
}
