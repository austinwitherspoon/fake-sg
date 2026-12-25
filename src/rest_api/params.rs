//! REST request parameters: Rack-style query parsing and reference validation.
//!
//! The reference server is a Rails app, so query strings such as
//! `filter[project.Project.name]=x&page[size]=5` arrive as nested hashes of
//! strings. This module rebuilds that structure without interpreting values,
//! so later validation sees the same raw strings the reference coerces.

use axum::http::StatusCode;
use serde_json::{Map, Value, json};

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

/// Which read endpoint's parameter schema applies.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ReadKind {
    /// `GET /entity/{entity}` and single-record reads: query-string parameters only.
    List,
    /// `POST /entity/{entity}/_search`: JSON body parameters over the query string.
    Search,
    /// `GET /entity/{entity}/{id}`, through [`validate_record`]: its
    /// `fields` follow the list rules.
    Single,
}

/// One requested sort key: a field path and its direction.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct SortKey {
    pub(super) field: String,
    pub(super) descending: bool,
}

/// Validated read parameters, with `None` for parameters the client omitted.
#[derive(Clone, Debug, Default, PartialEq)]
pub(super) struct ReadParams {
    /// Requested fields; `*` stands for every field.
    pub(super) fields: Option<Vec<String>>,
    /// `fields` exactly as sent once valid: a comma-separated string, or an
    /// array in `_search` bodies. Links repeat it in this shape.
    pub(super) fields_param: Option<Value>,
    /// Requested sort keys in priority order.
    pub(super) sort: Option<Vec<SortKey>>,
    /// `sort` exactly as sent once valid, repeated in links like `fields_param`.
    pub(super) sort_param: Option<Value>,
    /// `page[size]`, at most [`MAX_PAGE_SIZE`].
    pub(super) page_size: Option<i64>,
    /// `page[number]`, starting at 1.
    pub(super) page_number: Option<i64>,
    /// `options[return_only]`: `active` or `retired`.
    pub(super) return_only: Option<String>,
    /// `options[include_archived_projects]`, coerced to a boolean.
    pub(super) include_archived_projects: Option<bool>,
    /// `options[local_timezone_offset]`: whole hours from UTC for calendar filters.
    pub(super) local_timezone_offset: Option<i64>,
    /// Simple list filters (`filter[path]=value`), still unchecked raw values.
    pub(super) filter: Option<Map<String, Value>>,
    /// `_search` filters: an array, a hash, or null, with its shape still unchecked.
    pub(super) filters: Option<Value>,
}

/// The default `page[size]` when the client sends none.
pub(super) const DEFAULT_PAGE_SIZE: i64 = 500;

/// The largest accepted `page[size]`.
///
/// The reference accepts 5000 and rejects 5001, although its message says
/// "size must be less than 5000".
pub(super) const MAX_PAGE_SIZE: i64 = 5000;

/// Why read parameters were rejected.
#[derive(Debug)]
pub(super) enum ParamError {
    /// Ordinary parameter failures, reported together as one 400 fault.
    Invalid(Failures),
    /// A parameter group the reference reads before validating, such as an
    /// `options` value that is not a hash, which it answers with a 500.
    ServerError,
}

/// Validate read parameters in the reference's schema order.
///
/// List reads check `fields` and `sort`; searches accept JSON arrays for
/// both as well as comma-separated strings, and first require `filters` to
/// be an array, a hash, or null (its shape is checked later). Every failure
/// is collected before returning.
pub(super) fn validate_read(
    params: &Map<String, Value>,
    kind: ReadKind,
) -> Result<ReadParams, ParamError> {
    let mut failures = Failures::default();
    let mut result = ReadParams::default();
    if kind == ReadKind::Search {
        match params.get("filters") {
            None => failures.add(&["filters"], "is missing"),
            Some(filters @ (Value::Array(_) | Value::Object(_) | Value::Null)) => {
                result.filters = Some(filters.clone());
            }
            Some(_) => failures.add_message(
                &["filters"],
                "filters must be an array or filters must be a hash".into(),
            ),
        }
    }
    result.fields = name_list(params, "fields", kind, false, &mut failures);
    result.fields_param = result.fields.as_ref().and(params.get("fields").cloned());
    if kind == ReadKind::List
        && let Some(filter) = params.get("filter")
    {
        match filter {
            Value::Object(filter) => result.filter = Some(filter.clone()),
            _ => failures.add(&["filter"], "must be a hash"),
        }
    }
    result.sort = name_list(params, "sort", kind, true, &mut failures).map(|names| {
        names
            .into_iter()
            .map(|name| match name.strip_prefix('-') {
                Some(field) => SortKey {
                    field: field.to_owned(),
                    descending: true,
                },
                None => SortKey {
                    field: name,
                    descending: false,
                },
            })
            .collect()
    });
    result.sort_param = result.sort.as_ref().and(params.get("sort").cloned());
    if let Some(page) = params.get("page") {
        match page {
            Value::Object(page) => {
                result.page_size = page_integer(page, "size", Some(MAX_PAGE_SIZE), &mut failures);
                result.page_number = page_integer(page, "number", None, &mut failures);
            }
            _ => failures.add(&["page"], "must be a hash"),
        }
    }
    read_options(params, &mut result, &mut failures)?;
    if failures.is_empty() {
        Ok(result)
    } else {
        Err(ParamError::Invalid(failures))
    }
}

/// Which record route's parameters are being validated.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum RecordRoute {
    /// `GET /entity/{entity}/{id}`: `fields` and `options`.
    Single,
    /// `GET /entity/{entity}/{id}/relationships/{field}`: `options` only.
    Relationship,
    /// `GET /entity/{entity}/{id}/{field}`: `alt` only.
    File,
}

/// The `alt` parameter of the file-field endpoint.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum FileAlt {
    /// `alt=original`: the stored file's bytes.
    Original,
    /// `alt=thumbnail`: the file's thumbnail bytes.
    Thumbnail,
}

/// Validated parameters of a record route.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct RecordParams {
    /// The record ID from the path, without its leading zeros.
    pub(super) id: i64,
    /// `fields` and `options` where the route reads them.
    pub(super) read: ReadParams,
    /// `alt` on the file-field endpoint.
    pub(super) alt: Option<FileAlt>,
}

/// Validate a record route's path ID and parameters in the reference's order.
///
/// `record_id` (the path's digits) must be greater than 0 and is checked
/// first. Single-record reads then check `fields` and `options`,
/// relationship reads only `options`, and file-field reads only `alt`;
/// every other parameter is ignored. IDs too large for `i64` saturate, as
/// no record has one.
pub(super) fn validate_record(
    params: &Map<String, Value>,
    record_id: &str,
    route: RecordRoute,
) -> Result<RecordParams, ParamError> {
    let mut failures = Failures::default();
    let id = ruby_integer(record_id).unwrap_or(i64::MAX);
    if id <= 0 {
        failures.add(&["record_id"], "must be greater than 0");
    }
    let mut read = ReadParams::default();
    let mut alt = None;
    match route {
        RecordRoute::Single => {
            read.fields = name_list(params, "fields", ReadKind::Single, false, &mut failures);
            read.fields_param = read.fields.as_ref().and(params.get("fields").cloned());
            read_options(params, &mut read, &mut failures)?;
        }
        RecordRoute::Relationship => read_options(params, &mut read, &mut failures)?,
        RecordRoute::File => {
            alt = match params.get("alt").map(Value::as_str) {
                None => None,
                Some(Some("original")) => Some(FileAlt::Original),
                Some(Some("thumbnail")) => Some(FileAlt::Thumbnail),
                Some(_) => {
                    failures.add(&["alt"], "must be one of: original, thumbnail");
                    None
                }
            };
        }
    }
    if failures.is_empty() {
        Ok(RecordParams { id, read, alt })
    } else {
        Err(ParamError::Invalid(failures))
    }
}

/// Validate `options[include_archived_projects]`, `options[return_only]`, and
/// `options[local_timezone_offset]`.
///
/// An `options` value that is not a hash fails with the reference's 500.
fn read_options(
    params: &Map<String, Value>,
    result: &mut ReadParams,
    failures: &mut Failures,
) -> Result<(), ParamError> {
    match params.get("options") {
        None => {}
        Some(Value::Object(options)) => {
            if let Some(value) = options.get("include_archived_projects") {
                result.include_archived_projects = match value {
                    Value::Null => {
                        failures.add(&["options", "include_archived_projects"], "must be filled");
                        None
                    }
                    Value::String(text) if text.is_empty() => {
                        failures.add(&["options", "include_archived_projects"], "must be filled");
                        None
                    }
                    value => coerce_boolean(value).or_else(|| {
                        failures.add(&["options", "include_archived_projects"], "must be boolean");
                        None
                    }),
                };
            }
            if let Some(value) = options.get("return_only") {
                result.return_only = match value {
                    Value::String(text) if matches!(text.as_str(), "active" | "retired") => {
                        Some(text.clone())
                    }
                    Value::Null => {
                        failures.add(&["options", "return_only"], "must be filled");
                        None
                    }
                    Value::String(text) if text.is_empty() => {
                        failures.add(&["options", "return_only"], "must be filled");
                        None
                    }
                    Value::String(_) => {
                        failures.add(
                            &["options", "return_only"],
                            "must be one of: active, retired",
                        );
                        None
                    }
                    _ => {
                        failures.add(&["options", "return_only"], "must be a string");
                        None
                    }
                };
            }
            if let Some(value) = options.get("local_timezone_offset") {
                result.local_timezone_offset = timezone_offset(value, failures);
            }
        }
        Some(_) => return Err(ParamError::ServerError),
    }
    Ok(())
}

/// Validate a timezone offset: hours between -12 and 14, not counting either end.
///
/// Query strings send it as text, which must be a whole number. A JSON body
/// may send a decimal number, whose fraction the source ignores. Returns `None`
/// after recording why it is invalid.
fn timezone_offset(value: &Value, failures: &mut Failures) -> Option<i64> {
    let path = ["options", "local_timezone_offset"];
    let hours = match value {
        Value::Null => {
            failures.add(&path, "must be filled");
            return None;
        }
        Value::String(text) if text.is_empty() => {
            failures.add(&path, "must be filled");
            return None;
        }
        Value::Array(items) if items.is_empty() => {
            failures.add(&path, "must be filled");
            return None;
        }
        Value::Object(items) if items.is_empty() => {
            failures.add(&path, "must be filled");
            return None;
        }
        Value::String(text) => ruby_integer(text).map(|hours| hours as f64),
        value => value.as_f64(),
    };
    match hours {
        None => failures.add(&path, "must be an integer"),
        Some(hours) if hours <= -12.0 => failures.add(&path, "must be greater than -12"),
        Some(hours) if hours >= 14.0 => failures.add(&path, "must be less than 14"),
        Some(hours) => return Some(hours.trunc() as i64),
    }
    None
}

/// Validate a `fields` or `sort` parameter and split it into names.
///
/// Strings are comma-separated lists with no spaces or empty items. Searches
/// also accept arrays of such names, one per item. Field names use ASCII word
/// characters and dots; `fields` items may also contain `*`, and `sort` items
/// may start with one `-`. Returns `None` when the parameter is absent or
/// invalid (recording why).
fn name_list(
    params: &Map<String, Value>,
    name: &str,
    kind: ReadKind,
    sort: bool,
    failures: &mut Failures,
) -> Option<Vec<String>> {
    let value = params.get(name)?;
    let valid_item = |item: &str| {
        let item = if sort {
            item.strip_prefix('-').unwrap_or(item)
        } else {
            item
        };
        !item.is_empty()
            && item.bytes().all(|byte| {
                byte.is_ascii_alphanumeric()
                    || byte == b'_'
                    || byte == b'.'
                    || (!sort && byte == b'*')
            })
    };
    match (value, kind) {
        (Value::Null, _) => failures.add(&[name], "must be filled"),
        (Value::String(text), _) if text.is_empty() => failures.add(&[name], "must be filled"),
        (Value::String(text), _) => {
            let items: Vec<&str> = text.split(',').collect();
            if items.iter().all(|item| valid_item(item)) {
                return Some(items.into_iter().map(str::to_owned).collect());
            }
            failures.add(&[name], "list is not valid");
        }
        (Value::Array(items), ReadKind::Search) if items.is_empty() => {
            failures.add(&[name], "must be filled");
        }
        (Value::Array(items), ReadKind::Search) => {
            let names: Option<Vec<String>> = items
                .iter()
                .map(|item| {
                    item.as_str()
                        .filter(|item| valid_item(item))
                        .map(str::to_owned)
                })
                .collect();
            if names.is_some() {
                return names;
            }
            failures.add(&[name], "array is not valid");
        }
        (_, ReadKind::List | ReadKind::Single) => failures.add(&[name], "must be a string"),
        (_, ReadKind::Search) => failures.add_message(
            &[name],
            format!("{name} must be a string or {name} must be an array"),
        ),
    }
    None
}

/// Turn simple list filters into an engine filter group combined with AND.
///
/// Each `filter[path]=value` becomes one condition whose values are the
/// comma-separated parts of the raw string, split like Ruby's `String#split`
/// (trailing empty parts are dropped). One part means `is` and several mean
/// `in`; an empty value therefore becomes `is` with no values, which the
/// engine rejects with the reference's message. Values stay strings so the
/// engine applies its usual coercion and faults. A nested value, such as
/// `filter[id][x]=1`, fails with the reference's `Invalid filter`.
pub(super) fn simple_filters(filter: &Map<String, Value>) -> Result<Value, Box<RestError>> {
    let mut conditions = Vec::with_capacity(filter.len());
    for (path, value) in filter {
        let Value::String(text) = value else {
            return Err(Box::new(RestError {
                status: StatusCode::BAD_REQUEST,
                code: 103,
                title: "Invalid filter".into(),
                source: Value::Null,
                detail: Value::Null,
                id: None,
                crud_error_uuid: false,
            }));
        };
        let mut values: Vec<&str> = text.split(',').collect();
        while values.last() == Some(&"") {
            values.pop();
        }
        let relation = if values.len() > 1 { "in" } else { "is" };
        conditions.push(json!({"path": path, "relation": relation, "values": values}));
    }
    Ok(json!({"logical_operator": "and", "conditions": conditions}))
}

/// Coerce a parameter to a boolean the way dry-types' params coercion does.
///
/// JSON booleans pass through, JSON integers 1 and 0 count as true and
/// false, and strings must be one of the listed spellings. Mixed-case
/// spellings such as `tRue` are rejected, as at the reference.
pub(super) fn coerce_boolean(value: &Value) -> Option<bool> {
    match value {
        Value::Bool(flag) => Some(*flag),
        Value::Number(number) => match number.as_i64()? {
            1 => Some(true),
            0 => Some(false),
            _ => None,
        },
        Value::String(text) => match text.as_str() {
            "1" | "on" | "On" | "ON" | "t" | "true" | "True" | "TRUE" | "T" | "y" | "yes"
            | "Yes" | "YES" | "Y" => Some(true),
            "0" | "off" | "Off" | "OFF" | "f" | "false" | "False" | "FALSE" | "F" | "n" | "no"
            | "No" | "NO" | "N" => Some(false),
            _ => None,
        },
        _ => None,
    }
}

/// Validate one positive `page` integer, recording the first rule it breaks.
pub(super) fn page_integer(
    page: &Map<String, Value>,
    name: &str,
    maximum: Option<i64>,
    failures: &mut Failures,
) -> Option<i64> {
    let value = page.get(name)?;
    let Some(number) = coerce_integer(value) else {
        failures.add(&["page", name], "must be an integer");
        return None;
    };
    if number <= 0 {
        failures.add(&["page", name], "must be greater than 0");
        return None;
    }
    if let Some(maximum) = maximum
        && number > maximum
    {
        failures.add(&["page", name], &format!("must be less than {maximum}"));
        return None;
    }
    Some(number)
}

/// Coerce a parameter to an integer the way dry-types' params coercion does.
///
/// Strings go through Ruby's `Integer(text, 10)`: surrounding whitespace, one
/// sign, and single underscores between digits are allowed, and leading
/// zeros are still decimal. JSON integers pass through and JSON fractions are
/// truncated toward zero. Booleans, `null`, and anything else fail. Values
/// too large for `i64` saturate, since every caller then rejects them or
/// treats them as out of range anyway.
pub(super) fn coerce_integer(value: &Value) -> Option<i64> {
    match value {
        Value::String(text) => ruby_integer(text),
        Value::Number(number) => number.as_i64().or_else(|| {
            let float = number.as_f64()?;
            float.is_finite().then(|| float.trunc() as i64)
        }),
        _ => None,
    }
}

/// Parse a decimal integer with Ruby's `Integer(text, 10)` syntax.
fn ruby_integer(text: &str) -> Option<i64> {
    let ruby_space = |c: char| matches!(c, ' ' | '\t' | '\n' | '\u{b}' | '\u{c}' | '\r');
    let text = text.trim_matches(ruby_space);
    let (negative, digits) = match text.as_bytes().first() {
        Some(b'-') => (true, &text[1..]),
        Some(b'+') => (false, &text[1..]),
        _ => (false, text),
    };
    let bytes = digits.as_bytes();
    let well_formed = bytes.first().is_some_and(u8::is_ascii_digit)
        && bytes.last().is_some_and(u8::is_ascii_digit)
        && bytes
            .iter()
            .all(|byte| byte.is_ascii_digit() || *byte == b'_')
        && !digits.contains("__");
    if !well_formed {
        return None;
    }
    let magnitude = digits
        .bytes()
        .filter(u8::is_ascii_digit)
        .fold(0_i64, |total, digit| {
            total
                .saturating_mul(10)
                .saturating_add(i64::from(digit - b'0'))
        });
    Some(if negative { -magnitude } else { magnitude })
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

    /// Validate one parameter map and return its parsed values or failure tree.
    ///
    /// Searches get empty `filters` unless the test sends its own, so tests of
    /// other parameters need not repeat it.
    fn check(params: Value, kind: ReadKind) -> Result<ReadParams, Value> {
        let Value::Object(mut params) = params else {
            panic!("parameters must be a hash");
        };
        if kind == ReadKind::Search {
            params.entry("filters").or_insert_with(|| json!([]));
        }
        check_exact(params, kind)
    }

    /// Validate parameters exactly as given and return the failure tree on error.
    fn check_exact(params: Map<String, Value>, kind: ReadKind) -> Result<ReadParams, Value> {
        validate_read(&params, kind).map_err(|error| match error {
            ParamError::Invalid(failures) => failures.into_error().source,
            ParamError::ServerError => json!("server error"),
        })
    }

    /// Accept the reference's field and sort lists and reject what it rejected.
    #[test]
    fn fields_and_sort_follow_reference_rules() {
        let parsed = check(
            json!({"fields": "id,*,project.Project.name,a*b", "sort": "-code,id,a."}),
            ReadKind::List,
        )
        .unwrap();
        assert_eq!(
            parsed.fields.unwrap(),
            ["id", "*", "project.Project.name", "a*b"]
        );
        assert_eq!(
            parsed.sort.unwrap(),
            [
                SortKey {
                    field: "code".into(),
                    descending: true
                },
                SortKey {
                    field: "id".into(),
                    descending: false
                },
                SortKey {
                    field: "a.".into(),
                    descending: false
                },
            ]
        );
        for (fields, sort, expected) in [
            (
                "",
                "",
                json!({"fields": ["fields must be filled"], "sort": ["sort must be filled"]}),
            ),
            (
                "code,,id",
                "code,",
                json!({"fields": ["fields list is not valid"], "sort": ["sort list is not valid"]}),
            ),
            (
                " code",
                "--code",
                json!({"fields": ["fields list is not valid"], "sort": ["sort list is not valid"]}),
            ),
            (
                "-a",
                "*",
                json!({"fields": ["fields list is not valid"], "sort": ["sort list is not valid"]}),
            ),
            (
                "é",
                "-",
                json!({"fields": ["fields list is not valid"], "sort": ["sort list is not valid"]}),
            ),
        ] {
            assert_eq!(
                check(json!({"fields": fields, "sort": sort}), ReadKind::List).unwrap_err(),
                expected,
                "{fields} {sort}"
            );
        }
        assert_eq!(
            check(json!({"fields": ["code"]}), ReadKind::List).unwrap_err(),
            json!({"fields": ["fields must be a string"]})
        );
    }

    /// Searches also take arrays of single names and name both accepted types on failure.
    #[test]
    fn search_lists_accept_arrays() {
        let parsed = check(
            json!({"fields": ["code", "id"], "sort": ["-code"]}),
            ReadKind::Search,
        )
        .unwrap();
        assert_eq!(parsed.fields.unwrap(), ["code", "id"]);
        assert!(parsed.sort.unwrap()[0].descending);
        for (body, expected) in [
            (
                json!({"fields": [], "sort": []}),
                json!({"fields": ["fields must be filled"], "sort": ["sort must be filled"]}),
            ),
            (
                json!({"fields": ["code", 5], "sort": ["code", " x"]}),
                json!({"fields": ["fields array is not valid"], "sort": ["sort array is not valid"]}),
            ),
            (
                json!({"fields": ["code,id"], "sort": ["-code,id"]}),
                json!({"fields": ["fields array is not valid"], "sort": ["sort array is not valid"]}),
            ),
            (
                json!({"fields": 5, "sort": 5}),
                json!({
                    "fields": ["fields must be a string or fields must be an array"],
                    "sort": ["sort must be a string or sort must be an array"],
                }),
            ),
        ] {
            assert_eq!(
                check(body.clone(), ReadKind::Search).unwrap_err(),
                expected,
                "{body}"
            );
        }
    }

    /// Coerce page numbers like Ruby and enforce the reference's limits.
    #[test]
    fn page_limits_follow_reference() {
        for (size, expected) in [
            ("1", 1),
            ("4999", 4999),
            ("5000", 5000),
            (" 5", 5),
            ("5 ", 5),
            ("+5", 5),
            ("05", 5),
            ("010", 10),
            ("1_0", 10),
        ] {
            let parsed = check(
                json!({"page": {"size": size, "number": "2"}}),
                ReadKind::List,
            )
            .unwrap();
            assert_eq!(parsed.page_size, Some(expected), "{size}");
            assert_eq!(parsed.page_number, Some(2));
        }
        for (size, message) in [
            ("0", "size must be greater than 0"),
            ("-1", "size must be greater than 0"),
            ("5001", "size must be less than 5000"),
            ("99999999999999999999999", "size must be less than 5000"),
            ("abc", "size must be an integer"),
            ("1.5", "size must be an integer"),
            ("1e2", "size must be an integer"),
            ("0x10", "size must be an integer"),
            ("1__0", "size must be an integer"),
            ("_1", "size must be an integer"),
            ("", "size must be an integer"),
        ] {
            assert_eq!(
                check(json!({"page": {"size": size}}), ReadKind::List).unwrap_err(),
                json!({"page": {"size": [message]}}),
                "{size}"
            );
        }
        assert_eq!(
            check(
                json!({"page": {"number": "0", "size": "0"}}),
                ReadKind::List
            )
            .unwrap_err(),
            json!({"page": {
                "size": ["size must be greater than 0"],
                "number": ["number must be greater than 0"],
            }})
        );
        assert_eq!(
            check(json!({"page": "5"}), ReadKind::List).unwrap_err(),
            json!({"page": ["page must be a hash"]})
        );
    }

    /// Truncate JSON fractions and reject non-numeric JSON page values in searches.
    #[test]
    fn search_page_values_coerce_json_numbers() {
        let parsed = check(
            json!({"page": {"size": 5000.9, "number": "2"}}),
            ReadKind::Search,
        )
        .unwrap();
        assert_eq!(
            (parsed.page_size, parsed.page_number),
            (Some(5000), Some(2))
        );
        assert_eq!(
            check(json!({"page": {"size": 1.5}}), ReadKind::Search)
                .unwrap()
                .page_size,
            Some(1)
        );
        for (size, message) in [
            (json!(-0.5), "size must be greater than 0"),
            (json!(true), "size must be an integer"),
            (json!(null), "size must be an integer"),
            (json!("1.5"), "size must be an integer"),
        ] {
            assert_eq!(
                check(json!({"page": {"size": size}}), ReadKind::Search).unwrap_err(),
                json!({"page": {"size": [message]}}),
            );
        }
    }

    /// Coerce option booleans and return_only values like the reference.
    #[test]
    fn options_follow_reference_coercion() {
        for (value, expected) in [
            (json!("true"), true),
            (json!("TRUE"), true),
            (json!("On"), true),
            (json!("y"), true),
            (json!("1"), true),
            (json!(1), true),
            (json!(true), true),
            (json!("False"), false),
            (json!("off"), false),
            (json!("N"), false),
            (json!("0"), false),
            (json!(0), false),
        ] {
            let parsed = check(
                json!({"options": {"include_archived_projects": value.clone(), "return_only": "retired"}}),
                ReadKind::Search,
            )
            .unwrap();
            assert_eq!(parsed.include_archived_projects, Some(expected), "{value}");
            assert_eq!(parsed.return_only.as_deref(), Some("retired"));
        }
        for (archived, return_only, expected) in [
            (
                json!("YeS"),
                json!("nope"),
                json!({
                    "include_archived_projects": ["include_archived_projects must be boolean"],
                    "return_only": ["return_only must be one of: active, retired"],
                }),
            ),
            (
                json!(""),
                json!(""),
                json!({
                    "include_archived_projects": ["include_archived_projects must be filled"],
                    "return_only": ["return_only must be filled"],
                }),
            ),
            (
                json!(null),
                json!(null),
                json!({
                    "include_archived_projects": ["include_archived_projects must be filled"],
                    "return_only": ["return_only must be filled"],
                }),
            ),
            (
                json!(2),
                json!(5),
                json!({
                    "include_archived_projects": ["include_archived_projects must be boolean"],
                    "return_only": ["return_only must be a string"],
                }),
            ),
        ] {
            assert_eq!(
                check(
                    json!({"options": {"include_archived_projects": archived, "return_only": return_only}}),
                    ReadKind::Search
                )
                .unwrap_err(),
                json!({"options": expected})
            );
        }
        assert!(check(json!({"options": {"bogus": 1}}), ReadKind::List).is_ok());
        assert_eq!(
            check(json!({"options": "5"}), ReadKind::List).unwrap_err(),
            json!("server error")
        );
        assert_eq!(
            check(json!({"fields": null}), ReadKind::Search).unwrap_err(),
            json!({"fields": ["fields must be filled"]})
        );
    }

    /// Validate one record route's parameters from a JSON object.
    fn record(params: Value, record_id: &str, route: RecordRoute) -> Result<RecordParams, Value> {
        let Value::Object(params) = params else {
            panic!("parameters must be a hash");
        };
        validate_record(&params, record_id, route).map_err(|error| match error {
            ParamError::Invalid(failures) => failures.into_error().source,
            ParamError::ServerError => json!("server error"),
        })
    }

    /// Single-record reads check `record_id`, fields, and options and ignore everything else.
    #[test]
    fn single_reads_validate_fields_and_options_only() {
        let parsed = record(
            json!({"fields": "code", "page": "x", "sort": "", "filter": "x", "alt": "x", "options": {"return_only": "retired"}}),
            "0001226",
            RecordRoute::Single,
        )
        .unwrap();
        assert_eq!(parsed.id, 1226);
        assert_eq!(parsed.read.fields.unwrap(), ["code"]);
        assert_eq!(parsed.read.return_only.as_deref(), Some("retired"));
        assert_eq!(
            (parsed.read.sort, parsed.read.page_size, parsed.read.filter),
            (None, None, None)
        );
        assert_eq!(
            record(
                json!({"fields": "", "options": {"return_only": "x"}, "sort": ""}),
                "0",
                RecordRoute::Single
            )
            .unwrap_err(),
            json!({
                "record_id": ["record_id must be greater than 0"],
                "fields": ["fields must be filled"],
                "options": {"return_only": ["return_only must be one of: active, retired"]},
            })
        );
        assert_eq!(
            record(json!({"options": "x"}), "1", RecordRoute::Single).unwrap_err(),
            json!("server error")
        );
    }

    /// Relationship reads ignore `fields`; file fields check `alt` and ignore options.
    #[test]
    fn record_routes_check_their_own_parameters() {
        let parsed = record(
            json!({"fields": "", "options": {"return_only": "retired"}}),
            "5",
            RecordRoute::Relationship,
        )
        .unwrap();
        assert_eq!(
            (parsed.read.fields, parsed.read.return_only.as_deref()),
            (None, Some("retired"))
        );
        assert_eq!(
            record(
                json!({"options": {"return_only": "x"}}),
                "5",
                RecordRoute::Relationship
            )
            .unwrap_err(),
            json!({"options": {"return_only": ["return_only must be one of: active, retired"]}})
        );
        assert_eq!(
            record(
                json!({"alt": "x", "options": {"return_only": "x"}}),
                "0",
                RecordRoute::File
            )
            .unwrap_err(),
            json!({
                "record_id": ["record_id must be greater than 0"],
                "alt": ["alt must be one of: original, thumbnail"],
            })
        );
        let parsed = record(
            json!({"alt": "thumbnail", "fields": ""}),
            "5",
            RecordRoute::File,
        )
        .unwrap();
        assert_eq!(
            (parsed.alt, parsed.read.fields),
            (Some(FileAlt::Thumbnail), None)
        );
    }

    /// Require `_search` filters before the other parameters and keep their value.
    #[test]
    fn search_filters_are_required_first() {
        let Value::Object(params) = json!({"fields": ""}) else {
            unreachable!();
        };
        assert_eq!(
            check_exact(params, ReadKind::Search).unwrap_err(),
            json!({"filters": ["filters is missing"], "fields": ["fields must be filled"]})
        );
        assert_eq!(
            check(json!({"filters": "x"}), ReadKind::Search).unwrap_err(),
            json!({"filters": ["filters must be an array or filters must be a hash"]})
        );
        for filters in [json!(null), json!([]), json!({"a": 1})] {
            let parsed = check(json!({"filters": filters}), ReadKind::Search).unwrap();
            assert_eq!(parsed.filters, Some(filters));
        }
        assert_eq!(
            check(json!({"filters": "x"}), ReadKind::List)
                .unwrap()
                .filters,
            None
        );
    }

    /// Require a hash of filters and keep it for later translation.
    #[test]
    fn filter_must_be_a_hash() {
        let parsed = check(json!({"filter": {"code": "x"}}), ReadKind::List).unwrap();
        assert_eq!(parsed.filter.unwrap()["code"], "x");
        assert_eq!(
            check(json!({"filter": "abc"}), ReadKind::List).unwrap_err(),
            json!({"filter": ["filter must be a hash"]})
        );
        assert_eq!(
            check(
                json!({"fields": "", "filter": ["3"], "sort": "", "page": {"size": "0", "number": "0"}}),
                ReadKind::List
            )
            .unwrap_err()
            .as_object()
            .unwrap()
            .keys()
            .collect::<Vec<_>>(),
            ["fields", "filter", "sort", "page"]
        );
    }

    /// Split simple filters on commas into AND-combined `is` and `in` conditions.
    #[test]
    fn simple_filters_split_like_ruby() {
        let filter = parse_query(
            "filter[code]=a+b&filter[id]=1,2&filter[x]=&filter[y]=,&filter[z]=1,,2&filter[w]=1,",
        )
        .remove("filter")
        .unwrap();
        let Value::Object(filter) = filter else {
            panic!("filter must parse as a hash");
        };
        assert_eq!(
            simple_filters(&filter).unwrap(),
            json!({"logical_operator": "and", "conditions": [
                {"path": "code", "relation": "is", "values": ["a b"]},
                {"path": "id", "relation": "in", "values": ["1", "2"]},
                {"path": "x", "relation": "is", "values": []},
                {"path": "y", "relation": "is", "values": []},
                {"path": "z", "relation": "in", "values": ["1", "", "2"]},
                {"path": "w", "relation": "is", "values": ["1"]},
            ]})
        );
        let nested = parse_query("filter[id][x]=3").remove("filter").unwrap();
        let Value::Object(nested) = nested else {
            panic!("filter must parse as a hash");
        };
        let error = simple_filters(&nested).unwrap_err();
        assert_eq!((error.status, error.code), (StatusCode::BAD_REQUEST, 103));
        assert_eq!(error.title, "Invalid filter");
        assert_eq!(error.source, Value::Null);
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
