//! REST request parameters: Rack-style query parsing and reference validation.
//!
//! The reference server is a Rails app, so query strings such as
//! `filter[project.Project.name]=x&page[size]=5` arrive as nested hashes of
//! strings. This module rebuilds that structure without interpreting values,
//! so later validation sees the same raw strings the reference coerces.

use serde_json::{Map, Value};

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
