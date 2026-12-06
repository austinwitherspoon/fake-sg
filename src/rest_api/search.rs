//! `_search` filter bodies: checking their shape and translating them for the read engine.
//!
//! `POST /entity/{entity}/_search` takes filters as either an array of
//! `[path, relation, value]` conditions (the `api3_array` media type) or a
//! nested `{"logical_operator", "conditions"}` hash (the `api3_hash` media
//! type). The reference checks the shape itself, with its own fault texts,
//! before passing the conditions to the same read engine JSON-RPC uses;
//! this module reproduces those checks and builds the engine's general
//! condition hash.

use axum::http::StatusCode;
use serde_json::{Map, Value, json};

use super::{entity::ReadFailure, error::RestError};
use crate::shotgun_api::ruby;

/// Which api3 filter media type the client sent, and so which shape `filters` must have.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum FilterMedia {
    /// `application/vnd+shotgun.api3_array+json`: an array of condition arrays.
    Array,
    /// `application/vnd+shotgun.api3_hash+json`: a logical-operator hash.
    Hash,
}

/// Return the reference's 400 for a malformed `_search` filter, with `source: {}`.
fn invalid(title: String) -> ReadFailure {
    ReadFailure::Rest(Box::new(RestError {
        status: StatusCode::BAD_REQUEST,
        code: 103,
        title,
        source: json!({}),
        detail: Value::Null,
        id: None,
        crud_error_uuid: false,
    }))
}

/// Translate `_search` filters into the engine's general condition hash.
///
/// `filters` must match the media type: `Query is not an Array: ...` or
/// `Query is not an Hash: ...` (the reference's grammar) otherwise, which is
/// also the fault for null. An empty array or condition list matches every
/// record.
pub(super) fn engine_filters(filters: &Value, media: FilterMedia) -> Result<Value, ReadFailure> {
    match (media, filters) {
        (FilterMedia::Array, Value::Array(items)) => {
            if !items.iter().all(Value::is_array) {
                return Err(invalid(format!(
                    "Invalid filter. Expected array of basic condition arrays but received: {}",
                    ruby::inspect(filters)
                )));
            }
            let conditions = items.iter().map(condition).collect::<Result<Vec<_>, _>>()?;
            Ok(json!({"logical_operator": "and", "conditions": conditions}))
        }
        (FilterMedia::Hash, Value::Object(group_value)) => group(group_value, filters),
        (FilterMedia::Array, _) => Err(invalid(format!(
            "Query is not an Array: {}",
            ruby::inspect(filters)
        ))),
        (FilterMedia::Hash, _) => Err(invalid(format!(
            "Query is not an Hash: {}",
            ruby::inspect(filters)
        ))),
    }
}

/// Translate one `{"logical_operator", "conditions"}` group.
///
/// The operator must be exactly `and` or `or`. Conditions are walked in
/// order: arrays are conditions, hashes are nested groups (even ones shaped
/// like engine conditions), and anything else is `Invalid condition type:
/// <Ruby class>`. A hash of conditions is walked as `[key, value]` pairs,
/// as Ruby's `each` does; other non-array conditions fail with the
/// reference's 500.
fn group(object: &Map<String, Value>, value: &Value) -> Result<Value, ReadFailure> {
    let operator = match object.get("logical_operator") {
        None | Some(Value::Null) => {
            return Err(invalid(format!(
                "Missing logical operator: {}",
                ruby::inspect(value)
            )));
        }
        Some(operator) => operator,
    };
    if !matches!(operator.as_str(), Some("and" | "or")) {
        return Err(invalid(format!(
            "Invalid logical operator: {}",
            ruby::to_s(operator)
        )));
    }
    let items: Vec<Value> = match object.get("conditions") {
        None | Some(Value::Null) => {
            return Err(invalid(format!(
                "Missing conditions parameter: {}",
                ruby::inspect(value)
            )));
        }
        Some(Value::Array(items)) => items.clone(),
        Some(Value::Object(pairs)) => pairs
            .iter()
            .map(|(key, value)| json!([key, value]))
            .collect(),
        Some(_) => return Err(ReadFailure::Server),
    };
    let mut conditions = Vec::with_capacity(items.len());
    for item in &items {
        conditions.push(match item {
            Value::Array(_) => condition(item)?,
            Value::Object(nested) => group(nested, item)?,
            other => {
                return Err(invalid(format!(
                    "Invalid condition type: {}",
                    ruby::class_name(other)
                )));
            }
        });
    }
    Ok(json!({"logical_operator": operator, "conditions": conditions}))
}

/// Translate one `[path, relation, value]` condition array.
///
/// Any other length is `Invalid condition: ...`. An array value is the
/// condition's value list and any other value becomes a one-item list. The
/// relation is passed on unchecked so the engine reports it; a path that is
/// neither a string nor an array fails with the reference's 500.
fn condition(item: &Value) -> Result<Value, ReadFailure> {
    let Value::Array(parts) = item else {
        return Err(ReadFailure::Server);
    };
    let [path, relation, value] = parts.as_slice() else {
        return Err(invalid(format!(
            "Invalid condition: {}",
            ruby::inspect(item)
        )));
    };
    if !matches!(path, Value::String(_) | Value::Array(_)) {
        return Err(ReadFailure::Server);
    }
    let values = match value {
        Value::Array(values) => values.clone(),
        other => vec![other.clone()],
    };
    Ok(json!({"path": path, "relation": relation, "values": values}))
}

#[cfg(test)]
mod tests {
    //! Check `_search` filter translation and its reference fault texts.

    use super::*;

    /// Return a translated filter, or the fault title (`500` for server errors).
    fn translate(filters: Value, media: FilterMedia) -> Result<Value, String> {
        engine_filters(&filters, media).map_err(|failure| match failure {
            ReadFailure::Rest(error) => error.title,
            ReadFailure::Server => "500".into(),
            ReadFailure::Rendered(_) => "rendered".into(),
        })
    }

    /// Wrap array conditions in an `and` group and expand scalar values to lists.
    #[test]
    fn array_filters_become_and_groups() {
        assert_eq!(
            translate(
                json!([
                    ["code", "in", ["a", "b"]],
                    ["id", "is", 5],
                    ["sg_x", "is", null]
                ]),
                FilterMedia::Array
            )
            .unwrap(),
            json!({"logical_operator": "and", "conditions": [
                {"path": "code", "relation": "in", "values": ["a", "b"]},
                {"path": "id", "relation": "is", "values": [5]},
                {"path": "sg_x", "relation": "is", "values": [null]},
            ]})
        );
        assert_eq!(
            translate(json!([]), FilterMedia::Array).unwrap(),
            json!({"logical_operator": "and", "conditions": []})
        );
    }

    /// Keep nested hash groups and treat every hash item as a group.
    #[test]
    fn hash_filters_nest_groups() {
        assert_eq!(
            translate(
                json!({"logical_operator": "and", "conditions": [
                    {"logical_operator": "or", "conditions": [["code", "is", "a"], ["code", "is", "b"]]},
                ]}),
                FilterMedia::Hash
            )
            .unwrap(),
            json!({"logical_operator": "and", "conditions": [
                {"logical_operator": "or", "conditions": [
                    {"path": "code", "relation": "is", "values": ["a"]},
                    {"path": "code", "relation": "is", "values": ["b"]},
                ]},
            ]})
        );
        assert_eq!(
            translate(
                json!({"logical_operator": "and", "conditions": {}}),
                FilterMedia::Hash
            )
            .unwrap(),
            json!({"logical_operator": "and", "conditions": []})
        );
    }

    /// Reproduce the reference's shape fault titles.
    #[test]
    fn shape_faults_match_reference_titles() {
        let cases = [
            (
                json!({"a": 1}),
                FilterMedia::Array,
                r#"Query is not an Array: {"a" => 1}"#,
            ),
            (
                json!(null),
                FilterMedia::Array,
                "Query is not an Array: nil",
            ),
            (json!([]), FilterMedia::Hash, "Query is not an Hash: []"),
            (
                json!(["x", ["code", "is", "a"]]),
                FilterMedia::Array,
                r#"Invalid filter. Expected array of basic condition arrays but received: ["x", ["code", "is", "a"]]"#,
            ),
            (
                json!([["code", "is"]]),
                FilterMedia::Array,
                r#"Invalid condition: ["code", "is"]"#,
            ),
            (
                json!({"conditions": []}),
                FilterMedia::Hash,
                r#"Missing logical operator: {"conditions" => []}"#,
            ),
            (
                json!({"logical_operator": "OR", "conditions": []}),
                FilterMedia::Hash,
                "Invalid logical operator: OR",
            ),
            (
                json!({"logical_operator": "and", "conditions": null}),
                FilterMedia::Hash,
                r#"Missing conditions parameter: {"logical_operator" => "and", "conditions" => nil}"#,
            ),
            (
                json!({"logical_operator": "and", "conditions": [null]}),
                FilterMedia::Hash,
                "Invalid condition type: NilClass",
            ),
            (
                json!({"logical_operator": "and", "conditions": ["x"]}),
                FilterMedia::Hash,
                "Invalid condition type: String",
            ),
            (
                json!({"logical_operator": "and", "conditions": [{"path": "code", "relation": "is", "values": ["x"]}]}),
                FilterMedia::Hash,
                r#"Missing logical operator: {"path" => "code", "relation" => "is", "values" => ["x"]}"#,
            ),
            (
                json!({"logical_operator": "and", "conditions": {"code": "x"}}),
                FilterMedia::Hash,
                r#"Invalid condition: ["code", "x"]"#,
            ),
            (json!([[5, "is", "x"]]), FilterMedia::Array, "500"),
            (json!([[null, "is", "x"]]), FilterMedia::Array, "500"),
            (
                json!({"logical_operator": "and", "conditions": "x"}),
                FilterMedia::Hash,
                "500",
            ),
        ];
        for (filters, media, title) in cases {
            assert_eq!(
                translate(filters.clone(), media).unwrap_err(),
                title,
                "{filters}"
            );
        }
    }

    /// Pass unusual relations and array paths through for the engine to report.
    #[test]
    fn engine_checks_relations_and_array_paths() {
        assert_eq!(
            translate(json!([[["a"], 5, "x"]]), FilterMedia::Array).unwrap(),
            json!({"logical_operator": "and", "conditions": [
                {"path": ["a"], "relation": 5, "values": ["x"]},
            ]})
        );
    }
}
