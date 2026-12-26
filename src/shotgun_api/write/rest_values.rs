//! Convert the values of a REST write to what the write engine stores.
//!
//! REST is more lenient than JSON-RPC, in two different ways. A single create or
//! update takes plain decimal strings for numbers and `true` or `false` for
//! checkboxes, and refuses other strings as invalid data. A batch checks nothing
//! up front and converts like Ruby instead: a number keeps its leading digits
//! (`1e2` is 1), and a checkbox takes a few spellings of true, like `t`, `1`, and
//! `on`, and reads anything else as false.
//!
//! A batch that spells a Task's `milestone` in one of those ways only sets the
//! flag. The Task keeps its dates and duration until a later edit.
//!
//! An update of either kind may also wrap the links of a multi-entity field with
//! the mode to apply them with, which JSON-RPC sends beside the value. A batched
//! create ignores links wrapped like that.

use serde_json::{Value, json};

use super::ValueRules;
use crate::schema::{FieldType, Schema};
use crate::shotgun_api::fault::{Fault, FaultKind, crud_failure, crud_failure_with_uuid};
use crate::shotgun_api::read::{self, ReadError, validate::coerce_string};
use crate::shotgun_api::schedule::MILESTONE_FLAG;

/// The spellings that a batch reads as a checked box.
const CHECKED: [&str; 7] = ["1", "t", "T", "true", "TRUE", "on", "ON"];

/// The key that says how an update applies links.
const MODE: &str = "multi_entity_update_mode";

/// Return the request with its field values converted, following `rules`.
///
/// Values that a single write can't convert stay as they are for
/// [`check`], which reports them in field order. A batch reports them here.
pub(super) fn convert(
    schema: &Schema,
    method: &str,
    params: &Value,
    rules: ValueRules,
) -> Result<Value, ReadError> {
    let mut params = params.clone();
    let Some(name) = params
        .get("type")
        .and_then(Value::as_str)
        .map(str::to_owned)
    else {
        return Ok(params);
    };
    let (Some(entity), Some(fields)) = (
        schema.entities.get(&name),
        params.get_mut("fields").and_then(Value::as_array_mut),
    ) else {
        return Ok(params);
    };
    for entry in fields {
        let Some((field, kind)) = entry
            .get("field_name")
            .and_then(Value::as_str)
            .and_then(|field| Some((field.to_owned(), &entity.fields.get(field)?.data_type)))
        else {
            continue;
        };
        let value = &entry["value"];
        if matches!(kind, FieldType::MultiEntity(_)) {
            if method == "update" && links_fault(method, value).is_none() {
                let (mode, links) = (value[MODE].clone(), value["value"].clone());
                entry[MODE] = mode;
                entry["value"] = links;
            } else if rules == ValueRules::RestBatch
                && (value.is_null() || method == "create" && value.is_object())
            {
                entry["value"] = json!([]);
            }
            continue;
        }
        let converted = if rules == ValueRules::RestBatch {
            cast(kind, value).map_err(|detail| {
                let title = format!("Update failed for [{name}.{field}]: {detail}");
                if method == "create" {
                    crud_failure_with_uuid(
                        "create",
                        6,
                        format!("Invalid field value, update failed [5 - {title}]"),
                    )
                } else {
                    crud_failure("update", 5, title)
                }
            })?
        } else {
            value
                .as_str()
                .and_then(|text| coerce_string(kind.as_str(), text).flatten())
        };
        if let Some(converted) = converted {
            let spelled = !entry["value"].is_boolean() && converted == json!(true);
            if spelled && rules == ValueRules::RestBatch && name == "Task" && field == "milestone" {
                entry[MILESTONE_FLAG] = json!(true);
            }
            entry["value"] = converted;
        }
    }
    Ok(params)
}

/// Report a value that a single REST write refuses and JSON-RPC words differently.
///
/// `kind` is the type of the field `field`.
pub(super) fn check(
    method: &str,
    field: &str,
    kind: &FieldType,
    value: &Value,
) -> Result<(), ReadError> {
    if matches!(kind, FieldType::MultiEntity(_)) && method == "update" && value.is_object() {
        return links_fault(method, value).map_or(Ok(()), Err);
    }
    let Some(text) = value.as_str() else {
        return Ok(());
    };
    if coerce_string(kind.as_str(), text) != Some(None) {
        return Ok(());
    }
    let title = format!("Invalid data for '{}' data type", kind.as_str());
    let detail = format!("{title}. Value: {text}");
    Err(invalid(title, Some((field, detail))))
}

/// Say what is wrong with links wrapped with their update mode, if anything is.
fn links_fault(method: &str, value: &Value) -> Option<ReadError> {
    let mode = value.get(MODE).and_then(Value::as_str);
    let wanted = if !matches!(mode, Some("set" | "add" | "remove")) {
        "string 'multi_entity_update_mode'"
    } else if !value.get("value").is_some_and(Value::is_array) {
        "array of entity hashes 'value'"
    } else {
        return None;
    };
    Some(invalid(
        format!(
            "API {method}() invalid/missing {wanted}:\n{}",
            read::ruby_value(value)
        ),
        None,
    ))
}

/// Build a validation fault, with the field and its explanation if REST names them.
fn invalid(title: String, source: Option<(&str, String)>) -> ReadError {
    let (field, detail) = source.unzip();
    ReadError::Structured(Box::new(Fault {
        code: 104,
        omit_rpc_code: false,
        message: title.clone(),
        summary: Some(title),
        field: field.map(str::to_owned),
        detail,
        kind: FaultKind::Validation,
    }))
}

/// Convert a batch value like Ruby, or return why Shotgun can't store it.
///
/// Returns nothing for the types whose values the write engine takes as they are.
fn cast(kind: &FieldType, value: &Value) -> Result<Option<Value>, String> {
    let empty = match value {
        Value::Null => true,
        Value::String(text) => text.trim().is_empty(),
        Value::Array(items) => items.is_empty(),
        Value::Object(items) => items.is_empty(),
        _ => false,
    };
    let whole = match kind {
        FieldType::Checkbox(_) => {
            let on = match value {
                Value::Bool(on) => *on,
                Value::String(text) => CHECKED.contains(&text.as_str()),
                value => value.as_i64() == Some(1),
            };
            // An empty string is not false but an error, which the engine reports.
            return Ok((value.as_str() != Some("")).then_some(Value::Bool(on)));
        }
        FieldType::Number(_) | FieldType::Percent(_) | FieldType::Duration(_) => true,
        FieldType::Float(_) | FieldType::Currency(_) => false,
        _ => return Ok(None),
    };
    if empty {
        return Ok(Some(Value::Null));
    }
    let number = match value {
        Value::Number(number) => number.as_f64(),
        Value::String(text) => leading_number(text, whole),
        Value::Bool(_) => {
            let method = if whole { "to_i" } else { "to_d" };
            return Err(format!("undefined method '{method}' for {value}"));
        }
        _ => None,
    };
    let number = number.ok_or("Value is not legal.")?;
    Ok(Some(match value {
        Value::Number(exact) if whole && exact.is_i64() => value.clone(),
        _ if whole => json!(number.trunc() as i64),
        _ => json!(number),
    }))
}

/// Read the number that text starts with, or its leading digits if `whole`.
fn leading_number(text: &str, whole: bool) -> Option<f64> {
    let text = text.trim_start();
    let unsigned = text.strip_prefix(['+', '-']).unwrap_or(text);
    let digits = |text: &str| text.bytes().take_while(u8::is_ascii_digit).count();
    let mut end = digits(unsigned);
    if end == 0 {
        return None;
    }
    if !whole {
        if let Some(rest) = unsigned[end..].strip_prefix('.')
            && digits(rest) > 0
        {
            end += 1 + digits(rest);
        }
        if let Some(rest) = unsigned[end..].strip_prefix(['e', 'E']) {
            let power = rest.strip_prefix(['+', '-']).unwrap_or(rest);
            if digits(power) > 0 {
                end += 1 + rest.len() - power.len() + digits(power);
            }
        }
    }
    text[..text.len() - unsigned.len() + end].parse().ok()
}

#[cfg(test)]
mod tests {
    //! Check the conversions against answers observed on the reference server.

    use super::*;
    use crate::schema::Metadata;

    /// Return a field type of the given name with no other metadata.
    fn kind(name: &str) -> FieldType {
        FieldType::new(name, Metadata::new(None, None, None)).unwrap()
    }

    /// Batch numbers keep their leading digits, and floats also take exponents.
    #[test]
    fn batch_numbers_convert_like_ruby() {
        for (text, whole, float) in [
            ("5", json!(5), json!(5.0)),
            (" 5 ", json!(5), json!(5.0)),
            ("-5", json!(-5), json!(-5.0)),
            ("+5", json!(5), json!(5.0)),
            ("5.9", json!(5), json!(5.9)),
            ("1e2", json!(1), json!(100.0)),
            ("", Value::Null, Value::Null),
        ] {
            let value = json!(text);
            assert_eq!(cast(&kind("duration"), &value), Ok(Some(whole)), "{text:?}");
            assert_eq!(cast(&kind("float"), &value), Ok(Some(float)), "{text:?}");
        }
        for text in ["abc", "true"] {
            let refused = Err("Value is not legal.".to_owned());
            assert_eq!(cast(&kind("number"), &json!(text)), refused);
            assert_eq!(cast(&kind("float"), &json!(text)), refused);
        }
        assert_eq!(
            cast(&kind("number"), &json!(true)),
            Err("undefined method 'to_i' for true".to_owned())
        );
        assert_eq!(cast(&kind("number"), &json!(5.5)), Ok(Some(json!(5))));
        assert_eq!(cast(&kind("number"), &json!([])), Ok(Some(Value::Null)));
    }

    /// Batch checkboxes are on only for `true` and `t`, in any letter case.
    #[test]
    fn batch_checkboxes_default_to_false() {
        for (value, on) in [
            (json!("T"), true),
            (json!("TRUE"), true),
            (json!(true), true),
            (json!(" true"), false),
            (json!("yes"), false),
            (json!(5), false),
            (Value::Null, false),
        ] {
            assert_eq!(cast(&kind("checkbox"), &value), Ok(Some(json!(on))));
        }
        assert_eq!(cast(&kind("checkbox"), &json!("")), Ok(None));
    }
}
