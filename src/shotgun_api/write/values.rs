//! Validate and convert scalar write values (text, numbers, dates, JSON, colors, URLs, credentials)
//! into their stored SQLite form, with the source's faults.

use rusqlite::{Transaction, types::Value as SqlValue};
use serde_json::{Value, json};

use super::fault;
use crate::schema::{self, FieldType, Schema};
use crate::shotgun_api::read::ReadError;

/// Match source scalar input classes and date-format errors before writing any values.
pub(super) fn validate_scalar_input(
    method: &str,
    entity: &str,
    field: &str,
    kind: &FieldType,
    value: &Value,
) -> Result<(), ReadError> {
    scalar_class(method, entity, field, kind, value)?;
    if let Some(text) = value.as_str()
        && matches!(kind, FieldType::Date(_))
        && !crate::shotgun_api::read::valid_date(text)
    {
        return Err(ReadError::Structured(Box::new(
            crate::shotgun_api::fault::Fault {
                code: 104,
                omit_rpc_code: false,
                message: format!("Invalid date format: {text}. Correct format is: 2011-01-21"),
                summary: None,
                field: None,
                detail: None,
                kind: crate::shotgun_api::fault::FaultKind::Validation,
            },
        )));
    }
    Ok(())
}

/// Ruby classes listed in faults for values a `serializable` field can't store.
const SERIALIZABLE_CLASSES: &str = "Hash,
 ActiveSupport::HashWithIndifferentAccess,
 ActionDispatch::Http::Parameters,
 ActionDispatch::Http::ParamsHashWithIndifferentAccess,
 Array,
 NilClass";

/// Ruby classes listed in faults for values a `jsonb` field can't store.
const JSONB_CLASSES: &str = "Hash,
 ActiveSupport::HashWithIndifferentAccess,
 ActionDispatch::Http::Parameters,
 ActionDispatch::Http::ParamsHashWithIndifferentAccess,
 Array,
 String,
 NilClass";

/// Reject values a REST single-record create refuses but JSON-RPC accepts.
///
/// Only JSONB strings differ: REST creates list the serializable classes,
/// without `String`, and REST batch requests accept strings as JSON-RPC does.
pub(super) fn rest_create_class(
    entity: &str,
    field: &str,
    kind: &FieldType,
    value: &Value,
) -> Result<(), ReadError> {
    if matches!(kind, FieldType::Jsonb(_)) && value.is_string() {
        let classes = format!("[{SERIALIZABLE_CLASSES}]");
        return Err(crate::shotgun_api::fault::invalid_field_type(
            "create", entity, field, &classes, &classes, value,
        ));
    }
    Ok(())
}

/// Reject scalar values whose JSON class the source does not accept for the field type.
pub(super) fn scalar_class(
    method: &str,
    entity: &str,
    field: &str,
    kind: &FieldType,
    value: &Value,
) -> Result<(), ReadError> {
    // Passwords are the one scalar type that can't be cleared.
    if value.is_null() && !matches!(kind, FieldType::Password(_)) {
        return Ok(());
    }
    let expected = match kind {
        FieldType::Number(_) | FieldType::Percent(_) | FieldType::Timecode(_) => {
            (!json_integer(value)).then_some("Integer, NilClass")
        }
        FieldType::Password(_) => (!value.is_string()).then_some("String"),
        FieldType::Footage(_) => (!value.is_number() && !value.is_string())
            .then_some("Integer, NilClass, String, Float, BigDecimal"),
        FieldType::Jsonb(_) => {
            (!value.is_object() && !value.is_array() && !value.is_string()).then_some(JSONB_CLASSES)
        }
        FieldType::Serializable(_) => {
            (!value.is_object() && !value.is_array()).then_some(SERIALIZABLE_CLASSES)
        }
        FieldType::Duration(_) => (!value.is_number()).then_some("Integer, NilClass, Float"),
        FieldType::Float(_) | FieldType::Currency(_) => {
            (!value.is_f64()).then_some("BigDecimal, Float, NilClass")
        }
        FieldType::Text(_) | FieldType::List(_) | FieldType::StatusList(_) | FieldType::Date(_) => {
            (!value.is_string()).then_some("String, NilClass")
        }
        FieldType::DateTime(_) => {
            (!value.is_string()).then_some("XMLRPC::DateTime, String, NilClass")
        }
        _ => None,
    };
    if let Some(expected) = expected {
        // REST reports number and percent class faults as invalid data;
        // timecode keeps the class list on both transports.
        if matches!(kind, FieldType::Number(_) | FieldType::Percent(_)) {
            let class = super::ruby_class(value);
            let value_text = match value {
                Value::String(text) => text.clone(),
                other => other.to_string(),
            };
            let kind_name = kind.as_str();
            return Err(ReadError::Structured(Box::new(
                crate::shotgun_api::fault::Fault {
                    code: 104,
                    omit_rpc_code: false,
                    message: format!(
                        "API {method}() {entity}.{field} expected [{expected}] data type(s) but got {class}:\n{}",
                        crate::shotgun_api::read::ruby_value(value)
                    ),
                    summary: Some(format!("Invalid data for '{kind_name}' data type")),
                    field: Some(field.to_owned()),
                    detail: Some(format!(
                        "Invalid data for '{kind_name}' data type. Value: {value_text}"
                    )),
                    kind: crate::shotgun_api::fault::FaultKind::Validation,
                },
            )));
        }
        let rpc_classes = format!("[{expected}]");
        let rest_classes = match kind {
            FieldType::Jsonb(_) => format!("[{SERIALIZABLE_CLASSES}]"),
            FieldType::Float(_) | FieldType::Currency(_) => {
                "[String, BigDecimal, Float, NilClass]".to_owned()
            }
            _ => rpc_classes.clone(),
        };
        return Err(crate::shotgun_api::fault::invalid_field_type(
            method,
            entity,
            field,
            &rpc_classes,
            &rest_classes,
            value,
        ));
    }
    Ok(())
}

/// Return whether Shotgun accepts writes to a field whose schema marks it
/// non-editable.
///
/// Shotgun's `schema_field_read` reports `editable: false` for these fields
/// (for example because UI editing or a site permission rule restricts them),
/// even though the API layer accepts writes to them instead of returning an
/// `is read only` fault.
pub(super) fn writable_despite_schema_read_only(entity: &str, field: &str) -> bool {
    matches!(
        (entity, field),
        ("HumanUser", "oxygen_user_id" | "permission_rule_set")
            | ("ApiUser", "permission_rule_set")
            | ("TaskTemplate", "entity_type")
            | (
                "EventLogEntry",
                "attribute_name"
                    | "description"
                    | "entity"
                    | "event_type"
                    | "meta"
                    | "project"
                    | "user"
            )
    )
}

/// Validate `Status.code` on create against null, empty, and active/retired
/// case-insensitive uniqueness rules.
pub(super) fn validate_status_code(
    entity: &schema::Entity,
    transaction: &Transaction<'_>,
    id: i64,
    value: &Value,
) -> Result<(), ReadError> {
    let Some(text) = value.as_str() else {
        return Err(super::super::fault::crud_failure(
            "create",
            6,
            "Invalid field value, update failed [5 - Update failed for [Status.code]: undefined method 'downcase' for nil]".into(),
        ));
    };
    let Some(normalized) = normalized_text(text) else {
        return Err(super::super::fault::crud_failure(
            "create",
            6,
            "Create failed for [Status]: Cannot set identifier field to empty. (Status)".into(),
        ));
    };
    let column = entity
        .fields
        .get("code")
        .and_then(|field| field.storage.scalar_column())
        .map(schema::quote)
        .ok_or_else(|| fault("Status.code storage is unavailable"))?;
    let mut statement = transaction.prepare(&format!(
        "SELECT {column} FROM \"Status\" WHERE id != ?1 AND {column} IS NOT NULL"
    ))?;
    let target = normalized.to_lowercase();
    let existing = statement.query_map([id], |row| row.get::<_, String>(0))?;
    for code in existing {
        if code?.to_lowercase() == target {
            return Err(super::super::fault::crud_failure(
                "create",
                6,
                "Create failed for [Status]: Validation failed: The Short Code is already in use by an active or retired Status.".into(),
            ));
        }
    }
    Ok(())
}

/// Length constraint on a text column observed on the source Shotgun server.
pub(super) enum TextLengthLimit {
    /// ActiveRecord `validates_length_of` limit with its attribute label.
    Validation { max: usize, label: &'static str },
    /// PostgreSQL `character varying(max)` column limit.
    Varchar(usize),
}

/// Look up the source server's character length limit for a standard text field.
fn text_length_limit(entity: &str, field: &str) -> Option<TextLengthLimit> {
    match (entity, field) {
        ("Asset" | "Shot", "code") => Some(TextLengthLimit::Validation {
            max: 100,
            label: "Code",
        }),
        ("HumanUser", "login") => Some(TextLengthLimit::Validation {
            max: 80,
            label: "Login",
        }),
        ("Status", "code") => Some(TextLengthLimit::Varchar(6)),
        ("ApiUser" | "HumanUser", "firstname" | "lastname") => Some(TextLengthLimit::Varchar(40)),
        ("ApiUser", "email") => Some(TextLengthLimit::Varchar(60)),
        ("Project", "name") => Some(TextLengthLimit::Varchar(100)),
        ("HumanUser", "email") => Some(TextLengthLimit::Varchar(200)),
        ("Attachment", "original_fname")
        | ("ClientUser", "email" | "firstname" | "lastname" | "name")
        | (
            "Composition" | "Contract" | "Cut" | "CutItem" | "Department" | "Episode"
            | "FilesystemLocation" | "Group" | "Level" | "MocapSetup" | "MocapTake"
            | "MocapTakeRange" | "Performer" | "Playlist" | "Project" | "PublishedFile"
            | "RvLicense" | "Sequence" | "Software" | "TaskTemplate",
            "code",
        )
        | ("Icon", "html" | "image_map_key" | "name")
        | (
            "LocalStorage" | "PipelineConfiguration",
            "code" | "linux_path" | "mac_path" | "windows_path",
        )
        | ("Page", "folder")
        | ("PublishedFileType" | "Step", "code" | "short_name")
        | ("Status" | "Tag", "name")
        | ("Version", "code" | "frame_range") => Some(TextLengthLimit::Varchar(255)),
        _ => None,
    }
}

/// Build Shotgun's fault for a text value that exceeds a PostgreSQL `varchar` column.
pub(super) fn varchar_length_fault(
    creating: bool,
    entity: &str,
    field: &str,
    max: usize,
) -> ReadError {
    if creating {
        super::super::fault::crud_failure(
            "create",
            6,
            format!(
                "Create failed for [{entity}]: PG::StringDataRightTruncation: ERROR:  value too long for type character varying({max})\n"
            ),
        )
    } else {
        super::super::fault::crud_failure(
            "update",
            5,
            format!("Update failed for [{entity}.{field}]: Value is too long."),
        )
    }
}

/// Enforce the source server's character length limits for standard text fields.
pub(super) fn validate_text_length_limit(
    creating: bool,
    entity: &str,
    field: &str,
    kind: &FieldType,
    value: &Value,
) -> Result<(), ReadError> {
    if !matches!(kind, FieldType::Text(_)) {
        return Ok(());
    }
    let Some(text) = value.as_str() else {
        return Ok(());
    };
    let Some(limit) = text_length_limit(entity, field) else {
        return Ok(());
    };
    match limit {
        TextLengthLimit::Validation { max, label } if text.chars().count() > max => {
            if creating {
                Err(super::super::fault::crud_failure(
                    "create",
                    6,
                    format!(
                        "Create failed for [{entity}]: Validation failed: {label} is too long (maximum is {max} characters)"
                    ),
                ))
            } else {
                Err(super::super::fault::crud_failure(
                    "update",
                    5,
                    format!(
                        "Update failed for [{entity}.{field}]: {label} is too long (maximum is {max} characters)"
                    ),
                ))
            }
        }
        TextLengthLimit::Varchar(max) if text.chars().count() > max => {
            Err(varchar_length_fault(creating, entity, field, max))
        }
        _ => Ok(()),
    }
}

/// Enforce the source's signed 32-bit storage for integer-like scalar fields.
pub(super) fn validate_integer_storage_range(
    creating: bool,
    entity: &str,
    field: &str,
    kind: &FieldType,
    value: &Value,
) -> Result<(), ReadError> {
    if value.is_null()
        || !matches!(
            kind,
            FieldType::Number(_)
                | FieldType::Percent(_)
                | FieldType::Duration(_)
                | FieldType::Timecode(_)
        )
    {
        return Ok(());
    }
    let exceeds_i64 = if json_integer(value) {
        value.to_string().parse::<i64>().is_err()
    } else {
        let number = value
            .as_f64()
            .ok_or_else(|| fault(format!("Invalid value for {} field", kind.as_str())))?
            .trunc();
        number < i64::MIN as f64 || number >= -(i64::MIN as f64)
    };
    if exceeds_i64 {
        return Err(integer_range_fault(creating, entity, field, true));
    }
    let number = value
        .as_f64()
        .ok_or_else(|| fault(format!("Invalid value for {} field", kind.as_str())))?
        .trunc();
    if number < f64::from(i32::MIN) || number > f64::from(i32::MAX) {
        return Err(integer_range_fault(creating, entity, field, false));
    }
    Ok(())
}

/// Build the source's fault for an integer that doesn't fit its 32-bit column.
///
/// Values outside the signed 64-bit range get Rails' bignum message; other
/// values get PostgreSQL's out-of-range error on create or a generic
/// statement error on update.
fn integer_range_fault(creating: bool, entity: &str, field: &str, exceeds_i64: bool) -> ReadError {
    let detail = "            Provided value outside of the range of a signed 64bit integer.\n";
    if creating {
        let title = if exceeds_i64 {
            format!("Create failed for [{entity}]: {detail}")
        } else {
            format!(
                "Create failed for [{entity}]: PG::NumericValueOutOfRange: ERROR:  integer out of range\n"
            )
        };
        if entity == "Asset" {
            crate::shotgun_api::fault::crud_failure_with_uuid("create", 6, title)
        } else {
            crate::shotgun_api::fault::crud_failure("create", 6, title)
        }
    } else if exceeds_i64 {
        crate::shotgun_api::fault::crud_failure(
            "update",
            5,
            format!(
                "Update failed for [{entity}.{field}]: {detail}\n            PostgreSQL will treat the column type in question as a numeric.\n            This may result in a slow sequential scan due to a comparison\n            being performed between an integer or bigint value and a numeric value.\n\n            To allow for this potentially unwanted behavior, set\n            ActiveRecord::Base.raise_int_wider_than_64bit to false.\n"
            ),
        )
    } else {
        crate::shotgun_api::fault::crud_failure(
            "update",
            5,
            format!("Update failed for [{entity}.{field}]: Invalid statement."),
        )
    }
}

/// Convert a footage write value into a stored frame count.
///
/// Feet-and-frames text with too many frames gets the source's format fault,
/// and frame counts must fit the source's 32-bit column.
pub(super) fn footage_value(
    creating: bool,
    entity: &str,
    field: &str,
    value: &Value,
    frames_per_foot: i64,
) -> Result<SqlValue, ReadError> {
    use crate::shotgun_api::footage::Frames;
    let fpf = if frames_per_foot > 0 {
        frames_per_foot
    } else {
        crate::shotgun_api::footage::FRAMES_PER_FOOT
    };
    match crate::shotgun_api::footage::parse_write_with(value, fpf) {
        Ok(Frames::Blank) => Ok(SqlValue::Null),
        Ok(Frames::Overflow) => Err(integer_range_fault(creating, entity, field, true)),
        Ok(Frames::Count(frames)) => i32::try_from(frames)
            .map(|frames| SqlValue::Integer(i64::from(frames)))
            .map_err(|_| integer_range_fault(creating, entity, field, false)),
        Err(_) => Err(invalid_choice(
            creating,
            entity,
            field,
            &format!(
                "'{}' is not a valid format.  Valid formats are: 10-05, 10-5, 10+05, 10+5, 10'5\", 10.3125, 165 with max frames of {fpf}.",
                value.as_str().unwrap_or_default()
            ),
        )),
    }
}

/// Validate a new password, returning `None` when an update leaves it unchanged.
///
/// Like the source, an empty password on update keeps the old one, while other
/// passwords must not be blank and must have 3 to 40 characters. Create faults
/// join the messages with commas and update faults with newlines. The password
/// is stored as a salted hash so authentication can check it later.
pub(super) fn password_value(
    creating: bool,
    entity: &str,
    field: &str,
    value: &Value,
) -> Result<Option<SqlValue>, ReadError> {
    let text = value
        .as_str()
        .ok_or_else(|| fault("Password values must be strings"))?;
    if text.is_empty() && !creating {
        return Ok(None);
    }
    let length = text.chars().count();
    let mut problems = Vec::new();
    if text.chars().all(char::is_whitespace) {
        problems.push("Password can't be blank");
    }
    if length < 3 {
        problems.push("Password is too short (minimum is 3 characters)");
    }
    if length > 40 {
        problems.push("Password is too long (maximum is 40 characters)");
    }
    if problems.is_empty() {
        return Ok(Some(SqlValue::Text(hash_credential(text)?.stored)));
    }
    Err(if creating {
        let title = format!(
            "Create failed for [{entity}]: Validation failed: {}",
            problems.join(", ")
        );
        if entity == "HumanUser" {
            crate::shotgun_api::fault::crud_failure_with_uuid("create", 6, title)
        } else {
            crate::shotgun_api::fault::crud_failure("create", 6, title)
        }
    } else {
        crate::shotgun_api::fault::crud_failure(
            "update",
            5,
            format!(
                "Update failed for [{entity}.{field}]: {}",
                problems.join("\n")
            ),
        )
    })
}

/// Salt and hash a password or script key, reporting random-number failures as internal.
fn hash_credential(secret: &str) -> Result<crate::credentials::HashedSecret, ReadError> {
    crate::credentials::hash_secret(secret).map_err(|error| ReadError::Internal(Box::new(error)))
}

/// Validate and hash a new `ApiUser.salted_password` script key.
///
/// Returns `None` when an update leaves the key unchanged, and otherwise the
/// stored hash plus the digest an update echoes. The source creates scripts
/// with an empty key (no API login) unless one is given, validates created
/// keys like passwords, and reports every invalid updated key as too long.
pub(super) fn script_key_value(
    creating: bool,
    value: &Value,
) -> Result<Option<(SqlValue, Option<String>)>, ReadError> {
    let field = crate::credentials::SCRIPT_KEY_FIELD;
    let failed = |detail: &str| {
        fault(if creating {
            format!("API create() CRUD ERROR #6: Create failed for [ApiUser]: {detail}")
        } else {
            format!("API update() CRUD ERROR #5: Update failed for [ApiUser.{field}]: {detail}")
        })
    };
    let Some(text) = value.as_str() else {
        return Err(failed("no implicit conversion of nil into String"));
    };
    if text.is_empty() {
        return Ok(creating.then_some((SqlValue::Null, None)));
    }
    let length = text.chars().count();
    let mut problems = Vec::new();
    if text.chars().all(char::is_whitespace) {
        problems.push("Password can't be blank");
    }
    if length < 3 {
        problems.push("Password is too short (minimum is 3 characters)");
    }
    if length > 40 {
        problems.push("Password is too long (maximum is 40 characters)");
    }
    if !problems.is_empty() {
        return Err(if creating {
            failed(&format!("Validation failed: {}", problems.join(", ")))
        } else {
            failed("Password is too long (maximum is 40 characters)")
        });
    }
    let hashed = hash_credential(text)?;
    Ok(Some((
        SqlValue::Text(hashed.stored),
        (!creating).then_some(hashed.digest),
    )))
}

/// Store a `jsonb` value the way PostgreSQL normalizes it.
///
/// Object keys are sorted by length and then bytes, numbers are rewritten in
/// PostgreSQL's `numeric` form (`1e+20` becomes `100000000000000000000`), and
/// strings can't contain NUL characters.
pub(super) fn jsonb_value(
    creating: bool,
    entity: &str,
    field: &str,
    value: &Value,
) -> Result<SqlValue, ReadError> {
    if value.is_null() {
        return Ok(SqlValue::Null);
    }
    let normalized = jsonb_normalize(value).ok_or_else(|| {
        let detail = "PG::UntranslatableCharacter: ERROR:  unsupported Unicode escape sequence\n";
        if creating {
            crate::shotgun_api::fault::crud_failure_with_uuid(
                "create",
                6,
                format!("Create failed for [{entity}]: {detail}"),
            )
        } else {
            crate::shotgun_api::fault::crud_failure(
                "update",
                5,
                format!("Update failed for [{entity}.{field}]: {detail}"),
            )
        }
    })?;
    Ok(SqlValue::Text(normalized.to_string()))
}

/// Rebuild one JSON value in PostgreSQL `jsonb` order, or `None` if it contains NUL.
fn jsonb_normalize(value: &Value) -> Option<Value> {
    Some(match value {
        Value::String(text) if text.contains('\0') => return None,
        Value::Number(number) => {
            serde_json::from_str(&jsonb_number(&number.to_string())).unwrap_or(value.clone())
        }
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(jsonb_normalize)
                .collect::<Option<Vec<_>>>()?,
        ),
        Value::Object(object) => {
            let mut entries = object.iter().collect::<Vec<_>>();
            entries.sort_by(|(left, _), (right, _)| {
                left.len()
                    .cmp(&right.len())
                    .then_with(|| left.as_bytes().cmp(right.as_bytes()))
            });
            let mut normalized = serde_json::Map::new();
            for (key, item) in entries {
                if key.contains('\0') {
                    return None;
                }
                normalized.insert(key.clone(), jsonb_normalize(item)?);
            }
            Value::Object(normalized)
        }
        _ => value.clone(),
    })
}

/// Rewrite a JSON number literal in PostgreSQL's `numeric` output form.
///
/// The number keeps the decimal places written after the point minus the
/// exponent, so `1.0` stays `1.0` and `1.5e-07` becomes `0.00000015`.
fn jsonb_number(literal: &str) -> String {
    let (negative, unsigned) = match literal.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, literal),
    };
    let (mantissa, exponent) = match unsigned.split_once(['e', 'E']) {
        Some((mantissa, exponent)) => (mantissa, exponent.parse::<i64>().unwrap_or(0)),
        None => (unsigned, 0),
    };
    let (whole, fraction) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    let mut digits = format!("{whole}{fraction}");
    let shift = exponent - fraction.len() as i64;
    let scale = usize::try_from(-shift).unwrap_or(0);
    if shift > 0 {
        digits.push_str(&"0".repeat(usize::try_from(shift).unwrap_or(0)));
    }
    if digits.len() <= scale {
        digits.insert_str(0, &"0".repeat(scale + 1 - digits.len()));
    }
    let (integer, decimals) = digits.split_at(digits.len() - scale);
    let integer = integer.trim_start_matches('0');
    let integer = if integer.is_empty() { "0" } else { integer };
    let zero = integer == "0" && decimals.bytes().all(|byte| byte == b'0');
    let sign = if negative && !zero { "-" } else { "" };
    if scale == 0 {
        format!("{sign}{integer}")
    } else {
        format!("{sign}{integer}.{decimals}")
    }
}

/// Distinguish JSON integer tokens from floating-point tokens, including oversized integers.
pub(in crate::shotgun_api) fn json_integer(value: &Value) -> bool {
    match value {
        Value::Number(number) => !number.to_string().contains(['.', 'e', 'E']),
        _ => false,
    }
}

/// Normalize source-compatible second-precision datetimes and offsets to UTC storage.
pub(super) fn datetime_value(
    transaction: &Transaction<'_>,
    entity: &str,
    field: &str,
    value: &Value,
) -> Result<SqlValue, ReadError> {
    let text = value
        .as_str()
        .ok_or_else(|| fault(format!("Invalid datetime value for {entity}.{field}")))?;
    let invalid = || super::super::fault::invalid_datetime(text);
    let bytes = text.as_bytes();
    if !matches!(bytes.len(), 20 | 25)
        || bytes[4] != b'-'
        || bytes[7] != b'-'
        || bytes[10] != b'T'
        || bytes[13] != b':'
        || bytes[16] != b':'
        || (bytes.len() == 20 && bytes[19] != b'Z')
        || (bytes.len() == 25 && (!matches!(bytes[19], b'+' | b'-') || bytes[22] != b':'))
        || !bytes.iter().enumerate().all(|(index, byte)| {
            matches!(index, 4 | 7 | 10 | 13 | 16 | 19 | 22) || byte.is_ascii_digit()
        })
    {
        return Err(invalid());
    }
    let number = |start, end| text[start..end].parse::<i64>().map_err(|_| invalid());
    let year = number(0, 4)?;
    let month = number(5, 7)?;
    let day = number(8, 10)?;
    let hour = number(11, 13)?;
    let minute = number(14, 16)?;
    let second = number(17, 19)?;
    let offset = if bytes.len() == 25 {
        let minutes = number(20, 22)? * 60 + number(23, 25)?;
        if minutes >= 24 * 60 {
            return Err(invalid());
        }
        if bytes[19] == b'+' { minutes } else { -minutes }
    } else {
        0
    };
    if !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || hour > 24
        || minute > 59
        || second > 60
        || (hour == 24 && (minute != 0 || second != 0))
    {
        return Err(invalid());
    }
    let normalized: Option<String> = transaction.query_row(
        "SELECT strftime('%Y-%m-%dT%H:%M:%SZ', ?1, ?2, ?3)",
        (
            format!("{year:04}-{month:02}-01 00:00:00"),
            format!("{} days", day - 1),
            format!(
                "{} seconds",
                hour * 3600 + minute * 60 + second - offset * 60
            ),
        ),
        |row| row.get(0),
    )?;
    let normalized = normalized.filter(|value| crate::shotgun_api::read::valid_datetime(value)).ok_or_else(|| {
        fault(format!("API update() CRUD ERROR #5: Update failed for [{entity}.{field}]: Invalid statement."))
    })?;
    Ok(SqlValue::Text(normalized))
}

/// Store a serializable value as JSON text, keeping its keys and numbers as sent.
///
/// The validation pass already rejected values that aren't hashes, arrays, or
/// `None`. `Project.tracking_settings` also rejects arrays when it reads them.
pub(super) fn serializable_value(
    entity: &str,
    field: &str,
    value: &Value,
) -> Result<SqlValue, ReadError> {
    match value {
        Value::Null => Ok(SqlValue::Null),
        Value::Array(_) if (entity, field) == ("Project", "tracking_settings") => {
            Err(crate::shotgun_api::fault::crud_failure(
                "update",
                5,
                "Update failed for [Project.tracking_settings]: no implicit conversion of String into Integer".into(),
            ))
        }
        _ => Ok(SqlValue::Text(value.to_string())),
    }
}

/// Validate entity-type values against the source's JavaScript entity list, which
/// includes its Connection entities but not joins fake-sg generated, and list
/// them in the source's order when a value is invalid. Empty text clears the value.
pub(super) fn entity_type_value(
    schema: &Schema,
    method: &str,
    entity: &str,
    field: &str,
    value: &Value,
) -> Result<SqlValue, ReadError> {
    if value.is_null() {
        return Ok(SqlValue::Null);
    }
    let name = value.as_str().ok_or_else(|| {
        crate::shotgun_api::fault::invalid_field_type(
            method,
            entity,
            field,
            "[String, NilClass]",
            "[String, NilClass]",
            value,
        )
    })?;
    if name.is_empty() {
        return Ok(SqlValue::Null);
    }
    if !schema.javascript_order.iter().any(|valid| valid == name) {
        let valid = schema
            .javascript_order
            .iter()
            .map(|valid| format!("'{valid}'"))
            .collect::<Vec<_>>()
            .join(", ");
        return Err(crate::shotgun_api::fault::crud_failure(
            "update",
            5,
            format!(
                "Update failed for [{entity}.{field}]: '{name}' is not a valid entity type. Valid entity types: {valid}."
            ),
        ));
    }
    Ok(SqlValue::Text(name.to_owned()))
}

/// Describe a JSON value using the Ruby class names reported by the source API.
pub(in crate::shotgun_api) fn ruby_class(value: &Value) -> &'static str {
    match value {
        Value::Null => "NilClass",
        Value::Bool(true) => "TrueClass",
        Value::Bool(false) => "FalseClass",
        Value::Number(_) if json_integer(value) => "Integer",
        Value::Number(_) => "Float",
        Value::String(_) => "String",
        Value::Array(_) => "Array",
        Value::Object(_) => "Hash",
    }
}

/// Validate observed color formats and preserve Task-specific normalization.
///
/// `Task.color` has its own named colors and messages. Every other color field
/// accepts only `r,g,b` text exactly as written, or `None`.
pub(super) fn color_value(
    method: &str,
    entity: &str,
    field: &str,
    value: &Value,
) -> Result<SqlValue, ReadError> {
    let task = (entity, field) == ("Task", "color");
    if !task && value.is_null() {
        return Ok(SqlValue::Null);
    }
    let task_help = "Unsupported format for Task color field. The Task color can not be nil, the expected format is r,g,b where the values of r,g and b are in the range 0-255. The value of the color can also be set using the legacy color strings which are; Blue, Orange, Pink, Red, Green, Purple, Grey and Black. The value can also be set to the value pipeline_step to indicate that the Gantt bar should render using the color of the Task's Pipeline Step.";
    if value.is_null() {
        return Err(crate::shotgun_api::fault::crud_failure(
            "update",
            5,
            format!(
                "Update failed for [Task.color]:  (task.rb) Value cannot be nil for Task.color.{task_help}"
            ),
        ));
    }
    let text = value.as_str().ok_or_else(|| {
        crate::shotgun_api::fault::invalid_field_type(
            method,
            entity,
            field,
            "[String, NilClass]",
            "[String, NilClass]",
            value,
        )
    })?;
    let input = if task { text.trim() } else { text };
    if task {
        let named = match input.to_ascii_lowercase().as_str() {
            "blue" => Some("2,149,216"),
            "orange" => Some("253,141,3"),
            "pink" => Some("254,125,179"),
            "red" => Some("253,1,0"),
            "green" => Some("29,215,46"),
            "purple" => Some("183,0,188"),
            "grey" => Some("129,129,129"),
            "black" => Some("45,45,45"),
            _ => None,
        };
        if let Some(named) = named {
            return Ok(SqlValue::Text(named.to_owned()));
        }
        if input == "pipeline_step" {
            return Ok(SqlValue::Text(input.to_owned()));
        }
    }
    let parts: Vec<_> = input.split(',').collect();
    let is_format = parts.len() == 3
        && parts
            .iter()
            .all(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()));
    let numbers: Option<Vec<u8>> = if is_format {
        parts.iter().map(|part| part.parse::<u8>().ok()).collect()
    } else {
        None
    };
    if let Some(numbers) = numbers {
        return Ok(SqlValue::Text(if task {
            numbers
                .iter()
                .map(u8::to_string)
                .collect::<Vec<_>>()
                .join(",")
        } else {
            text.to_owned()
        }));
    }
    if !task {
        return Err(crate::shotgun_api::fault::invalid_color(
            method, value, is_format,
        ));
    }
    let problem = if parts.len() == 3 {
        if is_format {
            "At least one component value is out of range (must be between 0 and 255, inclusive)"
        } else {
            "At least one component value is not valid (must be between 0 and 255 inclusive)"
        }
    } else if parts.len() == 1 && !input.is_empty() {
        "Value is not a valid color token"
    } else {
        "The value is not a valid color expression"
    };
    Err(crate::shotgun_api::fault::crud_failure(
        "update",
        5,
        format!("Update failed for [Task.color]:  (task.rb) {problem}: [{input}]{task_help}"),
    ))
}

/// Trim source-style ASCII boundaries and treat Unicode whitespace-only text as null.
pub(super) fn normalized_text(value: &str) -> Option<&str> {
    let value =
        value.trim_matches(|character: char| character == '\0' || character.is_ascii_whitespace());
    (!value.chars().all(char::is_whitespace)).then_some(value)
}

/// Match source create and update fault envelopes for an invalid list or status value.
pub(super) fn invalid_choice(
    creating: bool,
    name: &str,
    field_name: &str,
    detail: &str,
) -> ReadError {
    let message = format!("Update failed for [{name}.{field_name}]: {detail}");
    if creating {
        crate::shotgun_api::fault::create_field_failure(name, &message)
    } else {
        crate::shotgun_api::fault::crud_failure("update", 5, message)
    }
}

/// Validate a supported scalar value before storing it in SQLite.
pub(super) fn scalar_value(kind: &FieldType, value: &Value) -> Result<SqlValue, ReadError> {
    if value.is_null() {
        return Ok(SqlValue::Null);
    }
    match kind {
        FieldType::Checkbox(_) => value
            .as_bool()
            .map(|value| SqlValue::Integer(i64::from(value))),
        FieldType::Number(_) => value.as_i64().map(SqlValue::Integer),
        FieldType::Duration(_) => value
            .as_i64()
            .or_else(|| {
                value
                    .as_f64()
                    .filter(|number| {
                        number.is_finite()
                            && *number >= i64::MIN as f64
                            && *number < -(i64::MIN as f64)
                    })
                    .map(|number| number as i64)
            })
            .map(SqlValue::Integer),
        FieldType::Float(_) | FieldType::Currency(_) => {
            if let Value::Number(number) = value {
                return Ok(SqlValue::Real(crate::shotgun_api::decimal::round(
                    number,
                    kind.as_str(),
                )?));
            }
            None
        }
        FieldType::Percent(_) => value
            .as_f64()
            .filter(|value| value.is_finite())
            .map(SqlValue::Real),
        FieldType::Text(_) => value.as_str().map(|value| {
            normalized_text(value).map_or(SqlValue::Null, |value| SqlValue::Text(value.to_owned()))
        }),
        FieldType::List(_) | FieldType::StatusList(_) => value.as_str().map(|value| {
            if value.chars().all(char::is_whitespace) {
                SqlValue::Null
            } else {
                SqlValue::Text(value.to_owned())
            }
        }),
        FieldType::EntityType(_) => value.as_str().map(|value| SqlValue::Text(value.to_owned())),
        FieldType::Date(_) => value
            .as_str()
            .filter(|value| crate::shotgun_api::read::valid_date(value))
            .map(|value| SqlValue::Text(value.to_owned())),
        FieldType::DateTime(_) => value
            .as_str()
            .filter(|value| crate::shotgun_api::read::valid_datetime(value))
            .map(|value| SqlValue::Text(value.to_owned())),
        FieldType::Timecode(_) => value.as_i64().map(SqlValue::Integer),
        FieldType::Url(_) => return web_url_value(value, None),
        _ => {
            return Err(fault(format!(
                "Updating {} fields is not implemented",
                kind.as_str()
            )));
        }
    }
    .ok_or_else(|| fault(format!("Invalid value for {} field", kind.as_str())))
}

/// Normalize a web URL to the object returned by Shotgun, rejecting unsupported uploads.
pub(super) fn web_url_value(
    value: &Value,
    existing: Option<&Value>,
) -> Result<SqlValue, ReadError> {
    let object = value
        .as_object()
        .ok_or_else(|| fault("URL mutations require a URL object or null"))?;
    for key in object.keys() {
        if !matches!(
            key.as_str(),
            "url"
                | "name"
                | "content_type"
                | "link_type"
                | "id"
                | "type"
                | "storage"
                | "relative_path"
                | "local_path_linux"
                | "local_path_mac"
                | "local_path_windows"
        ) {
            return Err(fault(format!(
                "API update() unrecognized {key:?} key:\n{}",
                crate::shotgun_api::read::ruby_value(value)
            )));
        }
    }
    let url = object
        .get("url")
        .and_then(Value::as_str)
        .filter(|url| {
            !url.chars().any(char::is_whitespace)
                && url.contains("://")
                && reqwest::Url::parse(url)
                    .ok()
                    .is_some_and(|url| url.host_str().is_some())
        })
        .ok_or_else(|| {
            fault(format!(
                "API update() invalid/missing url hash string 'url':\n{}",
                crate::shotgun_api::read::ruby_value(value)
            ))
        })?;
    let optional_string = |key: &str| -> Result<Option<&str>, ReadError> {
        match object.get(key) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(value)) => Ok(Some(value)),
            _ => Err(fault(format!(
                "API update() invalid/missing url hash string '{key}':\n{}",
                crate::shotgun_api::read::ruby_value(value)
            ))),
        }
    };
    let existing = existing.filter(|existing| {
        existing.get("link_type").and_then(Value::as_str) == Some("web")
            && existing.get("url").and_then(Value::as_str) == Some(url)
    });
    let name = match optional_string("name")? {
        Some("") => url,
        Some(name) => name,
        None => existing
            .and_then(|value| value.get("name"))
            .and_then(Value::as_str)
            .unwrap_or(url),
    };
    let content_type = match optional_string("content_type")? {
        Some("") => None,
        Some(value) => Some(value),
        None => existing
            .and_then(|value| value.get("content_type"))
            .and_then(Value::as_str),
    };
    Ok(SqlValue::Text(
        json!({
            "url": url, "name": name, "content_type": content_type, "link_type": "web"
        })
        .to_string(),
    ))
}

#[cfg(test)]
mod tests {
    //! Check structured scalar validation faults.

    use super::*;

    /// Keep Status code validation failures in the source CRUD envelope.
    #[test]
    fn status_code_faults_are_structured() {
        let mut connection = rusqlite::Connection::open_in_memory().unwrap();
        connection.execute_batch("CREATE TABLE Status (id INTEGER, code TEXT); INSERT INTO Status VALUES (1, 'used');").unwrap();
        let transaction = connection.transaction().unwrap();
        let mut entity = schema::Entity::default();
        entity.fields.insert(
            "code".into(),
            schema::Field {
                display_column_id: None,
                data_type: FieldType::new("text", schema::Metadata::default()).unwrap(),
                display_name: None,
                description: None,
                storage: schema::FieldStorage::Scalar("code".into()),
            },
        );
        for (value, title) in [
            (
                Value::Null,
                "Invalid field value, update failed [5 - Update failed for [Status.code]: undefined method 'downcase' for nil]",
            ),
            (
                json!(""),
                "Create failed for [Status]: Cannot set identifier field to empty. (Status)",
            ),
            (
                json!("USED"),
                "Create failed for [Status]: Validation failed: The Short Code is already in use by an active or retired Status.",
            ),
        ] {
            let Err(ReadError::Structured(fault)) =
                validate_status_code(&entity, &transaction, 2, &value)
            else {
                panic!("expected structured Status fault");
            };
            assert_eq!(fault.summary.as_deref(), Some(title));
            assert_eq!(
                fault.message,
                format!("API create() CRUD ERROR #6: {title}")
            );
            assert!(matches!(
                fault.kind,
                crate::shotgun_api::fault::FaultKind::Crud
            ));
        }
    }

    /// Keep model text-length failures in the CRUD envelope for both writes.
    #[test]
    fn text_validation_length_fault_is_structured() {
        let kind = FieldType::new("text", schema::Metadata::default()).unwrap();
        let value = Value::String("x".repeat(101));
        for (creating, title) in [
            (
                true,
                "Create failed for [Asset]: Validation failed: Code is too long (maximum is 100 characters)",
            ),
            (
                false,
                "Update failed for [Asset.code]: Code is too long (maximum is 100 characters)",
            ),
        ] {
            let Err(ReadError::Structured(fault)) =
                validate_text_length_limit(creating, "Asset", "code", &kind, &value)
            else {
                panic!("expected structured length fault");
            };
            assert_eq!(fault.summary.as_deref(), Some(title));
            let prefix = if creating {
                "API create() CRUD ERROR #6: "
            } else {
                "API update() CRUD ERROR #5: "
            };
            assert_eq!(fault.message, format!("{prefix}{title}"));
            assert!(matches!(
                fault.kind,
                crate::shotgun_api::fault::FaultKind::Crud
            ));
        }
    }

    /// Keep varchar storage errors' exact SQL and REST fault messages.
    #[test]
    fn varchar_length_fault_is_structured() {
        for (creating, entity, field, title) in [
            (
                true,
                "ApiUser",
                "firstname",
                "Create failed for [ApiUser]: PG::StringDataRightTruncation: ERROR:  value too long for type character varying(40)\n",
            ),
            (
                false,
                "HumanUser",
                "firstname",
                "Update failed for [HumanUser.firstname]: Value is too long.",
            ),
        ] {
            let ReadError::Structured(fault) = varchar_length_fault(creating, entity, field, 40)
            else {
                panic!("expected structured varchar fault");
            };
            assert_eq!(fault.summary.as_deref(), Some(title));
            let prefix = if creating {
                "API create() CRUD ERROR #6: "
            } else {
                "API update() CRUD ERROR #5: "
            };
            assert_eq!(fault.message, format!("{prefix}{title}"));
            assert!(matches!(
                fault.kind,
                crate::shotgun_api::fault::FaultKind::Crud
            ));
        }
    }

    /// Preserve the reference color type fault in both transport formats.
    #[test]
    fn invalid_color_type_has_reference_title() {
        let ReadError::Structured(fault) =
            color_value("update", "Status", "bg_color", &json!([1, 2, 3])).unwrap_err()
        else {
            panic!("expected a structured fault");
        };
        assert_eq!(
            fault.message,
            "API update() Status.bg_color expected [String, NilClass] data type(s) but got Array:\n[1, 2, 3]"
        );
        assert_eq!(
            fault.summary.as_deref(),
            Some(
                "API update() Status.bg_color expected [String, NilClass] data type(s) but got Array: [1, 2, 3]"
            )
        );
    }

    /// Keep the reference REST title separate from the existing RPC message.
    #[test]
    fn invalid_scalar_type_has_transport_specific_text() {
        let kind = FieldType::new("text", Default::default()).unwrap();
        let ReadError::Structured(fault) =
            scalar_class("create", "Asset", "sg_fake_sg_text", &kind, &json!(123)).unwrap_err()
        else {
            panic!("expected a structured fault");
        };
        assert_eq!(
            fault.message,
            "API create() Asset.sg_fake_sg_text expected [String, NilClass] data type(s) but got Integer:\n123"
        );
        assert_eq!(
            fault.summary.as_deref(),
            Some(
                "API create() Asset.sg_fake_sg_text expected [String, NilClass] data type(s) but got Integer: 123"
            )
        );
    }

    /// Keep the REST title for an invalid entity-type field class.
    #[test]
    fn entity_type_class_fault_has_reference_title() {
        let ReadError::Structured(fault) = entity_type_value(
            &Schema::default(),
            "create",
            "ActionMenuItem",
            "entity_type",
            &json!(1),
        )
        .unwrap_err() else {
            panic!("expected a structured fault");
        };
        assert_eq!(
            fault.message,
            "API create() ActionMenuItem.entity_type expected [String, NilClass] data type(s) but got Integer:\n1"
        );
        assert_eq!(
            fault.summary.as_deref(),
            Some(
                "API create() ActionMenuItem.entity_type expected [String, NilClass] data type(s) but got Integer: 1"
            )
        );
    }

    /// Preserve the source's entity order in an invalid entity-type choice fault.
    #[test]
    fn entity_type_choice_fault_has_reference_title() {
        let schema = Schema {
            javascript_order: vec!["Asset".into(), "Shot".into()],
            ..Default::default()
        };
        let ReadError::Structured(fault) = entity_type_value(
            &schema,
            "update",
            "ActionMenuItem",
            "entity_type",
            &json!("NoSuchEntity"),
        )
        .unwrap_err() else {
            panic!("expected a structured fault");
        };
        let detail = "Update failed for [ActionMenuItem.entity_type]: 'NoSuchEntity' is not a valid entity type. Valid entity types: 'Asset', 'Shot'.";
        assert_eq!(
            fault.message,
            format!("API update() CRUD ERROR #5: {detail}")
        );
        assert_eq!(fault.summary.as_deref(), Some(detail));
        assert!(matches!(
            fault.kind,
            crate::shotgun_api::fault::FaultKind::Crud
        ));
    }

    /// Keep invalid list choices as CRUD faults, with an event UUID only on Asset creates.
    #[test]
    fn invalid_choice_has_transport_specific_titles() {
        let detail = "Update failed for [Asset.status]: 'bad' is not a valid value.";
        for (creating, method, code, rest_title, has_uuid) in [
            (
                true,
                "create",
                6,
                format!("Invalid field value, update failed [5 - {detail}]"),
                true,
            ),
            (false, "update", 5, detail.to_owned(), false),
        ] {
            let ReadError::Structured(fault) =
                invalid_choice(creating, "Asset", "status", "'bad' is not a valid value.")
            else {
                panic!("expected a structured fault");
            };
            assert_eq!(
                fault.message,
                format!("API {method}() CRUD ERROR #{code}: {rest_title}")
            );
            assert_eq!(fault.summary.as_deref(), Some(rest_title.as_str()));
            assert_eq!(
                matches!(
                    fault.kind,
                    crate::shotgun_api::fault::FaultKind::CrudWithUuid
                ),
                has_uuid
            );
        }
    }

    /// Classify NUL characters in jsonb values like the source's create and update failures.
    #[test]
    fn jsonb_nul_faults_are_structured() {
        use crate::shotgun_api::fault::FaultKind;
        let detail = "PG::UntranslatableCharacter: ERROR:  unsupported Unicode escape sequence\n";
        for (creating, title, message) in [
            (
                true,
                format!("Create failed for [Note]: {detail}"),
                "API create() CRUD ERROR #6: ",
            ),
            (
                false,
                format!("Update failed for [Note.meta]: {detail}"),
                "API update() CRUD ERROR #5: ",
            ),
        ] {
            let ReadError::Structured(fault) =
                jsonb_value(creating, "Note", "meta", &json!({"a": "\0"})).unwrap_err()
            else {
                panic!("expected a structured fault");
            };
            assert_eq!(fault.message, format!("{message}{title}"));
            assert_eq!(fault.summary.as_deref(), Some(title.as_str()));
            assert_eq!(matches!(fault.kind, FaultKind::CrudWithUuid), creating);
            assert!(matches!(
                fault.kind,
                FaultKind::Crud | FaultKind::CrudWithUuid
            ));
        }
    }

    /// Keep range failures in the CRUD envelope with their source-specific title.
    #[test]
    fn integer_range_fault_has_reference_title() {
        let ReadError::Structured(fault) =
            integer_range_fault(false, "Asset", "sg_fake_sg_timecode", false)
        else {
            panic!("expected a structured fault");
        };
        assert_eq!(
            fault.message,
            "API update() CRUD ERROR #5: Update failed for [Asset.sg_fake_sg_timecode]: Invalid statement."
        );
        assert_eq!(
            fault.summary.as_deref(),
            Some("Update failed for [Asset.sg_fake_sg_timecode]: Invalid statement.")
        );
        assert!(matches!(
            fault.kind,
            crate::shotgun_api::fault::FaultKind::Crud
        ));
        for exceeds_i64 in [false, true] {
            let ReadError::Structured(create) =
                integer_range_fault(true, "Asset", "sg_fake_sg_number", exceeds_i64)
            else {
                panic!("expected a structured create fault");
            };
            assert!(matches!(
                create.kind,
                crate::shotgun_api::fault::FaultKind::CrudWithUuid
            ));
        }
    }

    /// Keep password validation messages in the reference CRUD envelope.
    #[test]
    fn invalid_password_has_reference_title() {
        let ReadError::Structured(fault) =
            password_value(true, "HumanUser", "password_proxy", &json!(" ")).unwrap_err()
        else {
            panic!("expected a structured fault");
        };
        let title = "Create failed for [HumanUser]: Validation failed: Password can't be blank, Password is too short (minimum is 3 characters)";
        assert_eq!(
            fault.message,
            format!("API create() CRUD ERROR #6: {title}")
        );
        assert_eq!(fault.summary.as_deref(), Some(title));
        assert!(matches!(
            fault.kind,
            crate::shotgun_api::fault::FaultKind::CrudWithUuid
        ));
        let ReadError::Structured(update) =
            password_value(false, "HumanUser", "password_proxy", &json!(" ")).unwrap_err()
        else {
            panic!("expected a structured update fault");
        };
        assert!(matches!(
            update.kind,
            crate::shotgun_api::fault::FaultKind::Crud
        ));
    }

    /// Keep scalar storage failures structured for REST and unchanged for RPC.
    #[test]
    fn task_color_and_serializable_failures_are_crud_faults() {
        let errors = [
            color_value("update", "Task", "color", &json!("bad")).unwrap_err(),
            serializable_value("Project", "tracking_settings", &json!([])).unwrap_err(),
        ];
        for error in errors {
            let ReadError::Structured(fault) = error else {
                panic!("expected a structured fault");
            };
            let title = fault.summary.as_deref().unwrap();
            assert_eq!(
                fault.message,
                format!("API update() CRUD ERROR #5: {title}")
            );
            assert!(matches!(
                fault.kind,
                crate::shotgun_api::fault::FaultKind::Crud
            ));
        }
    }

    /// Report REST's additional accepted string class for float and currency values.
    #[test]
    fn decimal_type_fault_lists_rest_string_class() {
        for field_type in ["float", "currency"] {
            let kind = FieldType::new(field_type, Default::default()).unwrap();
            let ReadError::Structured(fault) =
                scalar_class("update", "Asset", "value", &kind, &json!(1)).unwrap_err()
            else {
                panic!("expected a structured fault");
            };
            assert_eq!(
                fault.message,
                "API update() Asset.value expected [BigDecimal, Float, NilClass] data type(s) but got Integer:\n1"
            );
            assert_eq!(
                fault.summary.as_deref(),
                Some(
                    "API update() Asset.value expected [String, BigDecimal, Float, NilClass] data type(s) but got Integer: 1"
                )
            );
        }
    }

    /// Keep the reference's multiline class layout for serializable write faults.
    #[test]
    fn serializable_type_rest_title_keeps_class_layout() {
        let kind = FieldType::new("serializable", Default::default()).unwrap();
        let ReadError::Structured(fault) =
            scalar_class("create", "Project", "tracking_settings", &kind, &json!(1)).unwrap_err()
        else {
            panic!("expected a structured fault");
        };
        assert_eq!(
            fault.summary.as_deref(),
            Some(
                "API create() Project.tracking_settings expected [Hash,\n ActiveSupport::HashWithIndifferentAccess,\n ActionDispatch::Http::Parameters,\n ActionDispatch::Http::ParamsHashWithIndifferentAccess,\n Array,\n NilClass] data type(s) but got Integer: 1"
            )
        );
    }

    /// Keep the REST JSONB class list separate from RPC's accepted strings.
    #[test]
    fn jsonb_type_rest_title_excludes_string() {
        let kind = FieldType::new("jsonb", Default::default()).unwrap();
        let ReadError::Structured(fault) =
            scalar_class("create", "Note", "meta", &kind, &json!(5)).unwrap_err()
        else {
            panic!("expected a structured fault");
        };
        assert_eq!(
            fault.summary.as_deref(),
            Some(
                "API create() Note.meta expected [Hash,\n ActiveSupport::HashWithIndifferentAccess,\n ActionDispatch::Http::Parameters,\n ActionDispatch::Http::ParamsHashWithIndifferentAccess,\n Array,\n NilClass] data type(s) but got Integer: 5"
            )
        );
        assert!(fault.message.contains("\n String,\n NilClass]"));
    }
}
