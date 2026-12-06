//! REST request parameters: Rack-style query parsing and reference validation.
//!
//! The reference server is a Rails app, so query strings such as
//! `filter[project.Project.name]=x&page[size]=5` arrive as nested hashes of
//! strings. This module rebuilds that structure without interpreting values,
//! so later validation sees the same raw strings the reference coerces.

use axum::http::StatusCode;
use serde_json::{Map, Value};

use super::error::RestError;

/// Parse a URL query string into nested hashes and arrays the way Rack does.
///
/// Keys use bracket syntax: `a=1` sets `a`, `a[b]=1` sets `b` inside the hash
/// `a`, and `a[]=1` appends to the array `a`. Values stay strings, and a
/// repeated key keeps its last value. Keys and values are form-decoded
/// (`+` is a space). A key that would change an existing value's shape, such
/// as `a[b]=1` after `a=1`, replaces the earlier value instead of failing, and
/// pairs with an empty key are ignored, as in Rack.
pub(super) fn parse_query(query: &str) -> Map<String, Value> {
    let mut params = Map::new();
    for (name, value) in form_urlencoded::parse(query.as_bytes()) {
        normalize(&mut params, &name, Value::String(value.into_owned()));
    }
    params
}

/// Insert one decoded pair into `params`, following Rack's `normalize_params`.
fn normalize(params: &mut Map<String, Value>, name: &str, value: Value) {
    let (key, after) = split_key(name);
    if key.is_empty() {
        return;
    }
    match after {
        "" => {
            params.insert(key.to_owned(), value);
        }
        "[" => {
            params.insert(name.to_owned(), value);
        }
        "[]" => {
            let entry = params
                .entry(key.to_owned())
                .or_insert_with(|| Value::Array(Vec::new()));
            if !entry.is_array() {
                *entry = Value::Array(Vec::new());
            }
            if let Value::Array(items) = entry {
                items.push(value);
            }
        }
        _ if after.starts_with("[]") => {
            // `a[][b]=1` appends hashes, filling the last one until a key repeats.
            let child = after
                .strip_prefix("[][")
                .and_then(|rest| rest.strip_suffix(']'))
                .filter(|child| !child.contains(['[', ']']))
                .unwrap_or(&after[2..]);
            let entry = params
                .entry(key.to_owned())
                .or_insert_with(|| Value::Array(Vec::new()));
            if !entry.is_array() {
                *entry = Value::Array(Vec::new());
            }
            let Value::Array(items) = entry else {
                return;
            };
            let (child_key, _) = split_key(child);
            match items.last_mut() {
                Some(Value::Object(last)) if !last.contains_key(child_key) => {
                    normalize(last, child, value);
                }
                _ => {
                    let mut hash = Map::new();
                    normalize(&mut hash, child, value);
                    items.push(Value::Object(hash));
                }
            }
        }
        _ => {
            let entry = params
                .entry(key.to_owned())
                .or_insert_with(|| Value::Object(Map::new()));
            if !entry.is_object() {
                *entry = Value::Object(Map::new());
            }
            if let Value::Object(hash) = entry {
                normalize(hash, after, value);
            }
        }
    }
}

/// Split a parameter name into its first key and the bracket text after it.
///
/// This matches Rack's `\A[\[\]]*([^\[\]]+)\]*` prefix: leading brackets are
/// skipped, the key runs to the next bracket, and closing brackets right after
/// it are consumed. `filter[a.b]` gives `filter` and `[a.b]`; `[a.b]` gives
/// `a.b` and an empty remainder.
fn split_key(name: &str) -> (&str, &str) {
    let start = name.find(|c| c != '[' && c != ']').unwrap_or(name.len());
    let rest = &name[start..];
    let end = rest.find(['[', ']']).unwrap_or(rest.len());
    (&rest[..end], rest[end..].trim_start_matches(']'))
}

/// Parameter failures collected in the reference's dry-validation shape.
///
/// The reference validates every parameter before failing, then reports them
/// together under `source`, nested like the parameters themselves:
/// `{"page": {"size": ["size must be an integer"]}}`. Array items use their
/// index as a string key. Failures keep the order they were added in, which
/// callers make match the reference's schema order.
#[derive(Debug, Default)]
pub(super) struct Failures {
    tree: Map<String, Value>,
}

impl Failures {
    /// Record `<leaf> <predicate>` for the parameter at `path`, such as `size must be filled`.
    pub(super) fn add(&mut self, path: &[&str], predicate: &str) {
        let leaf = path.last().copied().unwrap_or_default();
        self.add_message(path, format!("{leaf} {predicate}"));
    }

    /// Record a complete message for the parameter at `path`.
    ///
    /// Most messages start with the parameter name (see [`Failures::add`]);
    /// a few, such as the batch `data` message, do not.
    pub(super) fn add_message(&mut self, path: &[&str], message: String) {
        let Some((leaf, parents)) = path.split_last() else {
            return;
        };
        let mut node = &mut self.tree;
        for parent in parents {
            let child = node
                .entry((*parent).to_owned())
                .or_insert_with(|| Value::Object(Map::new()));
            if !child.is_object() {
                // A parent that already failed as a whole hides its children.
                return;
            }
            let Value::Object(child) = child else {
                return;
            };
            node = child;
        }
        let messages = node
            .entry((*leaf).to_owned())
            .or_insert_with(|| Value::Array(Vec::new()));
        if let Value::Array(messages) = messages {
            messages.push(Value::String(message));
        }
    }

    /// Return whether no parameter failed.
    pub(super) fn is_empty(&self) -> bool {
        self.tree.is_empty()
    }

    /// Turn the collected failures into the reference's 400 parameter fault.
    pub(super) fn into_error(self) -> RestError {
        RestError {
            status: StatusCode::BAD_REQUEST,
            code: 103,
            title: "Request Parameters invalid.".into(),
            source: Value::Object(self.tree),
            detail: Value::Null,
            id: None,
            crud_error_uuid: false,
        }
    }
}

#[cfg(test)]
mod tests {
    //! Check query parsing against Rack's documented nesting rules.

    use serde_json::json;

    use super::*;

    /// Build nested hashes from bracketed keys and keep values as raw strings.
    #[test]
    fn brackets_build_nested_hashes() {
        assert_eq!(
            Value::Object(parse_query(
                "filter%5Bproject.Project.name%5D=a+b&filter[id]=1,2&page[size]=05&page[number]=x&options[return_only]=active&entity_fields[Shot]=code&fields=*"
            )),
            json!({
                "filter": {"project.Project.name": "a b", "id": "1,2"},
                "page": {"size": "05", "number": "x"},
                "options": {"return_only": "active"},
                "entity_fields": {"Shot": "code"},
                "fields": "*",
            })
        );
    }

    /// Keep the last repeated value, append array items, and let shape changes replace values.
    #[test]
    fn repeats_arrays_and_shape_changes_follow_rack() {
        assert_eq!(
            Value::Object(parse_query("fields=id&fields=code&a[]=1&a[]=2&empty=")),
            json!({"fields": "code", "a": ["1", "2"], "empty": ""})
        );
        assert_eq!(
            Value::Object(parse_query("page[size]=2&page=1")),
            json!({"page": "1"})
        );
        assert_eq!(
            Value::Object(parse_query("filter[]=3&filter[id][x]=4")),
            json!({"filter": {"id": {"x": "4"}}})
        );
        assert_eq!(
            Value::Object(parse_query("a[][b]=1&a[][c]=2&a[][b]=3")),
            json!({"a": [{"b": "1", "c": "2"}, {"b": "3"}]})
        );
        assert_eq!(
            Value::Object(parse_query("=1&[]=2&plain")),
            json!({"plain": ""})
        );
    }

    /// Nest failures by parameter path, keep their order, and use string array indexes.
    #[test]
    fn failures_build_the_reference_source_tree() {
        let mut failures = Failures::default();
        assert!(failures.is_empty());
        failures.add(&["fields"], "must be filled");
        failures.add(&["page", "size"], "must be greater than 0");
        failures.add(&["page", "number"], "must be an integer");
        failures.add(&["requests", "0", "request_type"], "is missing");
        failures.add_message(
            &["data"],
            "data hash containing field/value pairs is required for the given request".into(),
        );
        failures.add(&["page", "size"], "must be less than 5000");
        let error = failures.into_error();
        assert_eq!(error.status, StatusCode::BAD_REQUEST);
        assert_eq!(error.code, 103);
        assert_eq!(error.title, "Request Parameters invalid.");
        assert_eq!(
            serde_json::to_string(&error.source).unwrap(),
            json!({
                "fields": ["fields must be filled"],
                "page": {
                    "size": ["size must be greater than 0", "size must be less than 5000"],
                    "number": ["number must be an integer"],
                },
                "requests": {"0": {"request_type": ["request_type is missing"]}},
                "data": ["data hash containing field/value pairs is required for the given request"],
            })
            .to_string()
        );
    }

    /// Split names exactly where Rack's key pattern does.
    #[test]
    fn keys_split_like_rack() {
        for (name, key, after) in [
            ("filter[a.b]", "filter", "[a.b]"),
            ("[a.b]", "a.b", ""),
            ("a]]", "a", ""),
            ("a][b]", "a", "[b]"),
            ("a[", "a", "["),
            ("a[]", "a", "[]"),
            ("[]", "", ""),
        ] {
            assert_eq!(split_key(name), (key, after), "{name}");
        }
    }
}
