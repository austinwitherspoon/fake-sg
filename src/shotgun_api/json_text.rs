//! Text fields that the reference server treats as JSON documents.
//!
//! The schema reports `PageSetting.settings_json` as `text`, but the server
//! parses every write with the Ruby Oj library and keeps the parsed document:
//! writes accept only a JSON string or null, reads return the decoded value,
//! and `update` returns the document re-serialized as compact JSON text. This
//! module stores those values, reproduces the parse faults Oj reported for
//! malformed text on the reference server, and formats values the way Oj
//! writes them.

use rusqlite::types::Value as SqlValue;
use serde_json::Value;

use super::read::ReadError;

/// Return whether a field stores a JSON document behind a `text` schema type.
pub(crate) fn is_json_text_field(entity: &str, field: &str) -> bool {
    (entity, field) == ("PageSetting", "settings_json")
}

/// Return whether a returned field name (possibly dotted) ends at a JSON text field.
///
/// Reads only know the leaf name. `settings_json` exists only on PageSetting,
/// and site-defined fields always start with `sg_`, so the leaf is enough.
pub(super) fn is_json_text_leaf(field_name: &str) -> bool {
    field_name.rsplit('.').next() == Some("settings_json")
}

/// Parse a written JSON text value into its stored SQLite form.
///
/// Null and blank strings store null. Other strings must be JSON documents,
/// including bare scalars such as `5`; they are stored as compact JSON text.
/// Values that are not strings must already have been rejected by the
/// `[String, NilClass]` class check. Malformed text faults with Oj's message.
pub(super) fn stored_value(
    creating: bool,
    entity: &str,
    field: &str,
    value: &Value,
) -> Result<SqlValue, ReadError> {
    let Some(text) = value.as_str() else {
        return Ok(SqlValue::Null);
    };
    if text.chars().all(is_json_whitespace) {
        return Ok(SqlValue::Null);
    }
    match serde_json::from_str::<Value>(text) {
        Ok(document) => Ok(SqlValue::Text(dump(&document))),
        Err(error) => {
            let detail = describe_parse_error(text).unwrap_or_else(|| {
                OjError {
                    message: "unexpected character".to_owned(),
                    path: String::new(),
                    line: error.line(),
                    column: error.column(),
                    source_line: 762,
                }
                .render(text)
            });
            Err(if creating {
                super::fault::crud_failure(
                    "create",
                    6,
                    format!(
                        "Invalid field value, update failed [5 - Update failed for [{entity}.{field}]: {detail}]"
                    ),
                )
            } else {
                super::fault::crud_failure(
                    "update",
                    5,
                    format!("Update failed for [{entity}.{field}]: {detail}"),
                )
            })
        }
    }
}

/// Return the value `update` reports for a JSON text field after a write.
///
/// The reference server returns the stored document as compact JSON text, so
/// a blank string, which stores null, comes back as the text `null`. An
/// explicit null write returns null.
pub(super) fn update_result(written: &Value, stored: &Value) -> Value {
    if written.is_null() {
        Value::Null
    } else {
        Value::String(dump(stored))
    }
}

/// Decode stored JSON text into the document reads return.
pub(super) fn decode(text: &str) -> Option<Value> {
    serde_json::from_str(text).ok()
}

/// Serialize a document as compact JSON the way Oj writes it: non-ASCII
/// characters escaped and floats in Ruby's `Float#to_s` form, so `1e3` is
/// written `1000.0`.
pub(super) fn dump(value: &Value) -> String {
    let mut output = String::new();
    write_value(&mut output, value);
    output
}

/// Append one value of [`dump`]'s output.
fn write_value(output: &mut String, value: &Value) {
    match value {
        Value::Number(number) if !super::ruby::is_integer(number) => {
            match number.as_f64().filter(|value| value.is_finite()) {
                Some(value) => output.push_str(&super::ruby::inspect_float(value)),
                None => output.push_str(&number.to_string()),
            }
        }
        Value::String(text) => write_string(output, text),
        Value::Array(items) => {
            output.push('[');
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    output.push(',');
                }
                write_value(output, item);
            }
            output.push(']');
        }
        Value::Object(object) => {
            output.push('{');
            for (index, (key, item)) in object.iter().enumerate() {
                if index > 0 {
                    output.push(',');
                }
                write_string(output, key);
                output.push(':');
                write_value(output, item);
            }
            output.push('}');
        }
        Value::Null | Value::Bool(_) | Value::Number(_) => output.push_str(&value.to_string()),
    }
}

/// Append a JSON string literal with every non-ASCII character as a `\u` escape.
fn write_string(output: &mut String, text: &str) {
    let mut units = [0_u16; 2];
    for character in Value::String(text.to_owned()).to_string().chars() {
        if character.is_ascii() {
            output.push(character);
        } else {
            for unit in character.encode_utf16(&mut units) {
                output.push_str(&format!("\\u{unit:04x}"));
            }
        }
    }
}

/// Whitespace that Oj skips between JSON tokens.
fn is_json_whitespace(character: char) -> bool {
    matches!(character, ' ' | '\t' | '\r' | '\n')
}

/// One Oj parse error: its message, the document path where it happened, its
/// position, and the `parse.c` line Oj names.
#[derive(Debug, PartialEq)]
struct OjError {
    message: String,
    path: String,
    line: usize,
    column: usize,
    source_line: u32,
}

impl OjError {
    /// Format the error as the reference server includes it in a fault.
    ///
    /// The message ends with the whole input after an unclosed quote, as the
    /// source does.
    fn render(&self, text: &str) -> String {
        format!(
            "{} (after {}) at line {}, column {} [parse.c:{}] in '{text}",
            self.message, self.path, self.line, self.column, self.source_line
        )
    }
}

/// What a container on the parse stack expects next. The names are Oj's.
#[derive(Clone, Copy)]
enum Expect {
    ArrayNew,
    ArrayElement,
    ArrayComma,
    HashNew,
    HashKey,
    HashColon,
    HashValue,
    HashComma,
}

impl Expect {
    /// Describe the expected token the way Oj's messages do.
    fn name(self) -> &'static str {
        match self {
            Expect::ArrayNew => "array element or close",
            Expect::ArrayElement => "array element",
            Expect::ArrayComma | Expect::HashComma => "comma",
            Expect::HashNew => "hash pair or close",
            Expect::HashKey => "hash key",
            Expect::HashColon => "colon",
            Expect::HashValue => "hash value",
        }
    }
}

/// An open array or hash: what it expects next, its element count or current
/// key, used for Oj's `(after a.b[1])` paths.
struct Frame {
    expect: Expect,
    length: usize,
    key: Option<String>,
}

/// Describe malformed JSON text the way the reference server's faults do.
///
/// Returns `None` for text the scan accepts (see [`scan`]).
fn describe_parse_error(text: &str) -> Option<String> {
    scan(text, false).map(|error| match error {
        ParseError::Oj(error) => error.render(text),
        ParseError::InvalidFloat => "Invalid float".to_owned(),
    })
}

/// A malformed request body or a float conversion failure in the JSON middleware.
pub(crate) enum RequestParseError {
    InvalidJson(String),
    InvalidFloat,
}

/// Describe an error from the request JSON middleware, without Oj's source location.
pub(crate) fn request_parse_error(text: &str) -> Option<RequestParseError> {
    if serde_json::from_str::<Value>(text).is_ok() {
        return None;
    }
    scan(text, true).map(|error| match error {
        ParseError::Oj(mut error) => {
            let rest = text.strip_prefix('-');
            if rest.is_some_and(|rest| {
                !rest.starts_with(|character: char| character.is_ascii_digit())
                    && !rest.starts_with("Infinity")
            }) {
                error.line = error.line.saturating_sub(1);
                if error.message == "unexpected characters after the JSON document" {
                    error.column += 1;
                }
            }
            RequestParseError::InvalidJson(format!(
                "{} (after {}) at line {}, column {} ",
                error.message, error.path, error.line, error.column
            ))
        }
        ParseError::InvalidFloat => RequestParseError::InvalidFloat,
    })
}

/// Describe errors from the later body parser when no JSON media type was supplied.
pub(crate) fn body_parse_error(text: &str) -> Option<RequestParseError> {
    let error = scan_mode(text, false, true)?;
    Some(match error {
        ParseError::Oj(error) => RequestParseError::InvalidJson(format!(
            "{} (after {}) at line {}, column {} in '{text}",
            error.message, error.path, error.line, error.column
        )),
        ParseError::InvalidFloat => RequestParseError::InvalidFloat,
    })
}

/// A parse failure: an Oj parser error, or Ruby's float conversion error for
/// an exponent without digits inside a container, which has no position.
#[derive(Debug, PartialEq)]
enum ParseError {
    Oj(OjError),
    InvalidFloat,
}

/// Scan malformed JSON text the way Oj's parser does and find its first error.
///
/// This follows Oj's flat parsing loop: a stack of open containers, each
/// expecting a particular next token. Messages, positions, and `parse.c` lines
/// come from faults observed on the reference server. Oj reports most errors
/// before any container is open as `Empty input`, at the same position.
/// Returns `None` for text this scan accepts; Oj itself is lenient about a few
/// forms (`NaN`, a bare `-`, unknown escapes) that are reported generically.
fn scan(text: &str, request: bool) -> Option<ParseError> {
    scan_mode(text, request, request)
}

/// Scan using the selected diagnostic style and lenient request token rules.
fn scan_mode(text: &str, request: bool, lenient_tokens: bool) -> Option<ParseError> {
    let chars: Vec<char> = text.chars().collect();
    let mut stack: Vec<Frame> = Vec::new();
    let mut complete = false;
    let mut index = 0;
    let error = |stack: &[Frame], message: &str, offset: usize, source_line: u32| {
        let (line, column) = position(&chars, offset);
        ParseError::Oj(OjError {
            message: message.to_owned(),
            path: path(stack),
            line,
            column,
            source_line,
        })
    };
    // Before any value is complete, Oj reports most errors as empty input.
    let top_level = |stack: &[Frame], complete: bool, error: ParseError| match error {
        ParseError::Oj(error) if stack.is_empty() && !complete => ParseError::Oj(OjError {
            message: "Empty input".to_owned(),
            path: String::new(),
            line: 1,
            source_line: 1062,
            ..error
        }),
        error => error,
    };
    loop {
        while chars.get(index).copied().is_some_and(is_json_whitespace) {
            index += 1;
        }
        let Some(&character) = chars.get(index) else {
            break;
        };
        let lenient = lenient_tokens
            .then(|| {
                ["-Infinity", "Infinity", "NaN", "nan"]
                    .into_iter()
                    .find(|token| {
                        chars[index..]
                            .iter()
                            .copied()
                            .take(token.len())
                            .eq(token.chars())
                    })
            })
            .flatten();
        if let Some(token) = lenient {
            if stack.is_empty() && complete {
                return Some(error(
                    &stack,
                    "unexpected characters after the JSON document",
                    index.saturating_sub(1),
                    696,
                ));
            }
            if let Some(frame) = stack.last()
                && !matches!(
                    frame.expect,
                    Expect::ArrayNew | Expect::ArrayElement | Expect::HashValue
                )
            {
                return Some(error(
                    &stack,
                    &format!("expected {}", frame.expect.name()),
                    index,
                    595,
                ));
            }
            index += token.len();
            complete_value(&mut stack, &mut complete, request);
            continue;
        }
        match character {
            '{' | '[' | '"' | 't' | 'f' | 'n' | '-' | '0'..='9' => {
                let string = character == '"';
                let key_slot = string
                    && stack.last().is_some_and(|frame| {
                        matches!(frame.expect, Expect::HashNew | Expect::HashKey)
                    });
                if !key_slot {
                    if stack.is_empty() && complete {
                        return Some(error(
                            &stack,
                            "unexpected characters after the JSON document",
                            index.saturating_sub(1),
                            696,
                        ));
                    }
                    if let Some(frame) = stack.last()
                        && !matches!(
                            frame.expect,
                            Expect::ArrayNew | Expect::ArrayElement | Expect::HashValue
                        )
                    {
                        return Some(if string {
                            error(
                                &stack,
                                &format!("expected {}, not a string", frame.expect.name()),
                                index + 1,
                                416,
                            )
                        } else {
                            error(
                                &stack,
                                &format!("expected {}", frame.expect.name()),
                                index,
                                595,
                            )
                        });
                    }
                }
                match character {
                    '{' => {
                        stack.push(Frame {
                            expect: Expect::HashNew,
                            length: 0,
                            key: None,
                        });
                        index += 1;
                        continue;
                    }
                    '[' => {
                        stack.push(Frame {
                            expect: Expect::ArrayNew,
                            length: 0,
                            key: None,
                        });
                        index += 1;
                        continue;
                    }
                    '"' => {
                        let start = index + 1;
                        let mut end = start;
                        while end < chars.len() && chars[end] != '"' {
                            end += if chars[end] == '\\' { 2 } else { 1 };
                        }
                        if end >= chars.len() {
                            let error =
                                error(&stack, "quoted string not terminated", chars.len() - 1, 367);
                            return Some(top_level(&stack, complete, error));
                        }
                        index = end + 1;
                        if key_slot && let Some(frame) = stack.last_mut() {
                            frame.key = Some(chars[start..end].iter().collect());
                            frame.expect = Expect::HashColon;
                            continue;
                        }
                    }
                    't' | 'f' => {
                        let (word, source_line) = if character == 't' {
                            ("true", 121)
                        } else {
                            ("false", 129)
                        };
                        if let Some(mismatch) = word
                            .chars()
                            .enumerate()
                            .find(|(offset, letter)| chars.get(index + offset) != Some(letter))
                            .map(|(offset, _)| index + offset)
                        {
                            let error =
                                error(&stack, &format!("expected {word}"), mismatch, source_line);
                            return Some(top_level(&stack, complete, error));
                        }
                        index += word.len();
                    }
                    'n' => match chars.get(index + 1) {
                        Some('u') => {
                            if let Some(mismatch) = "null"
                                .chars()
                                .enumerate()
                                .find(|(offset, letter)| chars.get(index + offset) != Some(letter))
                                .map(|(offset, _)| index + offset)
                            {
                                // Oj's read_null sits just before read_true and read_false.
                                let error = error(&stack, "expected null", mismatch, 113);
                                return Some(top_level(&stack, complete, error));
                            }
                            index += 4;
                        }
                        Some('a') => return None,
                        // Oj reports this error at the start of the text.
                        _ if request => {
                            let offset = (index + 1).min(chars.len().saturating_sub(1));
                            let error = error(&stack, "invalid token", offset, 470);
                            return Some(top_level(&stack, complete, error));
                        }
                        _ => return Some(error(&stack, "not a number or other value", 0, 470)),
                    },
                    _ => {
                        let start = index;
                        if chars[index] == '-' {
                            index += 1;
                        }
                        let digits = index;
                        while chars.get(index).is_some_and(char::is_ascii_digit) {
                            index += 1;
                        }
                        if index == digits {
                            // Oj reads a bare minus sign as zero.
                            if lenient_tokens {
                                complete_value(&mut stack, &mut complete, request);
                                continue;
                            }
                            return None;
                        }
                        if chars[digits] == '0' && index > digits + 1 {
                            let error = error(&stack, "not a number", digits + 1, 493);
                            return Some(top_level(&stack, complete, error));
                        }
                        if chars.get(index) == Some(&'.') {
                            if !chars.get(index + 1).is_some_and(char::is_ascii_digit) {
                                let error = error(&stack, "not a number", index, 512);
                                return Some(top_level(&stack, complete, error));
                            }
                            index += 1;
                            while chars.get(index).is_some_and(char::is_ascii_digit) {
                                index += 1;
                            }
                        }
                        if matches!(chars.get(index), Some('e' | 'E')) {
                            let mut exponent = index + 1;
                            if matches!(chars.get(exponent), Some('+' | '-')) {
                                exponent += 1;
                            }
                            if !chars.get(exponent).is_some_and(char::is_ascii_digit) {
                                if stack.is_empty() {
                                    let error = error(&stack, "not a number", index, 0);
                                    return Some(top_level(&stack, complete, error));
                                }
                                // Inside a container Ruby's float conversion raises instead.
                                return Some(ParseError::InvalidFloat);
                            }
                            index = exponent;
                            while chars.get(index).is_some_and(char::is_ascii_digit) {
                                index += 1;
                            }
                        }
                        debug_assert!(index > start);
                    }
                }
                complete_value(&mut stack, &mut complete, request);
            }
            '}' | ']' => {
                let hash = character == '}';
                let Some(frame) = stack.last() else {
                    return Some(if hash {
                        error(&stack, "unexpected hash close", index, 638)
                    } else {
                        error(&stack, "unexpected array close", index, 613)
                    });
                };
                let closes = if hash {
                    matches!(frame.expect, Expect::HashNew | Expect::HashComma)
                } else {
                    matches!(frame.expect, Expect::ArrayNew | Expect::ArrayComma)
                };
                if !closes {
                    let expected = frame.expect.name();
                    return Some(if hash {
                        error(
                            &stack,
                            &format!("expected {expected}, not a hash close"),
                            index,
                            643,
                        )
                    } else {
                        // Oj pops the array before it reports the error.
                        stack.pop();
                        error(
                            &stack,
                            &format!("expected {expected}, not an array close"),
                            index,
                            618,
                        )
                    });
                }
                stack.pop();
                index += 1;
                complete_value(&mut stack, &mut complete, request);
            }
            ',' | ':' => {
                let next = match (stack.last().map(|frame| frame.expect), character) {
                    (Some(Expect::ArrayComma), ',') => Expect::ArrayElement,
                    (Some(Expect::HashComma), ',') => Expect::HashKey,
                    (Some(Expect::HashColon), ':') => Expect::HashValue,
                    _ => {
                        let name = if character == ',' { "comma" } else { "colon" };
                        let error = error(&stack, &format!("unexpected {name}"), index, 762);
                        return Some(top_level(&stack, complete, error));
                    }
                };
                if let Some(frame) = stack.last_mut() {
                    frame.expect = next;
                }
                index += 1;
            }
            _ => {
                let message = if request && (!stack.is_empty() || complete) {
                    format!(
                        "unexpected character '{character}' [0x{:02x}]",
                        character as u32
                    )
                } else {
                    "unexpected character".to_owned()
                };
                let error = error(&stack, &message, index, 762);
                return Some(top_level(&stack, complete, error));
            }
        }
    }
    if stack.is_empty() {
        if request && !complete {
            if chars.last() == Some(&'\n') {
                return Some(ParseError::Oj(OjError {
                    message: "Empty input".to_owned(),
                    path: String::new(),
                    line: chars.iter().filter(|character| **character == '\n').count() + 1,
                    column: 1,
                    source_line: 1062,
                }));
            }
            return Some(error(
                &stack,
                "Empty input",
                chars.len().saturating_sub(1),
                1062,
            ));
        }
        return None;
    }
    let message = if request {
        match stack.last().map(|frame| frame.expect) {
            Some(Expect::ArrayNew | Expect::ArrayElement | Expect::ArrayComma) => {
                "Array not terminated"
            }
            _ => "Hash/Object not terminated",
        }
    } else {
        "unexpected character"
    };
    Some(error(&stack, message, chars.len().saturating_sub(1), 703))
}

/// Record a finished value in its parent container, or mark the document complete.
fn complete_value(stack: &mut [Frame], complete: &mut bool, request: bool) {
    match stack.last_mut() {
        None => *complete = true,
        Some(frame) => match frame.expect {
            Expect::HashValue => {
                frame.expect = Expect::HashComma;
                if request {
                    frame.key = None;
                }
            }
            _ => {
                frame.length += 1;
                frame.expect = Expect::ArrayComma;
            }
        },
    }
}

/// Build Oj's path to the current parse position, such as `a.b[1].c`.
///
/// Arrays show their count of finished elements; hashes show the last key read.
fn path(stack: &[Frame]) -> String {
    let mut path = String::new();
    for frame in stack {
        match frame.expect {
            Expect::ArrayNew | Expect::ArrayElement | Expect::ArrayComma => {
                path.push_str(&format!("[{}]", frame.length));
            }
            _ => {
                if let Some(key) = &frame.key {
                    if !path.is_empty() {
                        path.push('.');
                    }
                    path.push_str(key);
                }
            }
        }
    }
    path
}

/// Return Oj's 1-based line and column for a character offset.
///
/// Oj counts columns on later lines from the newline character itself, so
/// they are one higher than an editor would show.
fn position(chars: &[char], offset: usize) -> (usize, usize) {
    let before = &chars[..offset.min(chars.len())];
    match before.iter().rposition(|character| *character == '\n') {
        None => (1, offset + 1),
        Some(newline) => (
            1 + before
                .iter()
                .filter(|character| **character == '\n')
                .count(),
            offset - newline + 1,
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Keep the JSON text parser's RPC prefix separate from its REST title.
    #[test]
    fn invalid_document_has_transport_specific_fault() {
        let error = stored_value(
            false,
            "PageSetting",
            "settings_json",
            &Value::from("not json"),
        )
        .unwrap_err();
        let ReadError::Structured(error) = error else {
            panic!("expected a structured fault");
        };
        let summary = "Update failed for [PageSetting.settings_json]: not a number or other value (after ) at line 1, column 1 [parse.c:470] in 'not json";
        assert_eq!(
            error.message,
            format!("API update() CRUD ERROR #5: {summary}")
        );
        assert_eq!(error.summary.as_deref(), Some(summary));
    }

    /// Reproduce every Oj parse fault observed on the reference server.
    #[test]
    fn parse_errors_match_reference_faults() {
        let cases = [
            (
                "not json",
                "not a number or other value (after ) at line 1, column 1 [parse.c:470] in 'not json",
            ),
            (
                r#"{"a": "#,
                "unexpected character (after a) at line 1, column 6 [parse.c:703] in '{\"a\": ",
            ),
            (
                "[1, 2] x",
                "unexpected character (after ) at line 1, column 8 [parse.c:762] in '[1, 2] x",
            ),
            (
                "x",
                "Empty input (after ) at line 1, column 1 [parse.c:1062] in 'x",
            ),
            (
                r#"{"a": {"b": "#,
                "unexpected character (after a.b) at line 1, column 12 [parse.c:703] in '{\"a\": {\"b\": ",
            ),
            (
                "[1, ",
                "unexpected character (after [1]) at line 1, column 4 [parse.c:703] in '[1, ",
            ),
            (
                r#"{"a": [1, "#,
                "unexpected character (after a[1]) at line 1, column 10 [parse.c:703] in '{\"a\": [1, ",
            ),
            (
                r#"{"a": 1, "#,
                "unexpected character (after a) at line 1, column 9 [parse.c:703] in '{\"a\": 1, ",
            ),
            (
                r#"{"a" 1}"#,
                "expected colon (after a) at line 1, column 6 [parse.c:595] in '{\"a\" 1}",
            ),
            (
                "[1 2]",
                "expected comma (after [1]) at line 1, column 4 [parse.c:595] in '[1 2]",
            ),
            (
                "nul",
                "Empty input (after ) at line 1, column 4 [parse.c:1062] in 'nul",
            ),
            (
                "tru",
                "Empty input (after ) at line 1, column 4 [parse.c:1062] in 'tru",
            ),
            (
                "fals",
                "Empty input (after ) at line 1, column 5 [parse.c:1062] in 'fals",
            ),
            (
                "\"abc",
                "Empty input (after ) at line 1, column 4 [parse.c:1062] in '\"abc",
            ),
            (
                "{",
                "unexpected character (after ) at line 1, column 1 [parse.c:703] in '{",
            ),
            (
                "1.",
                "Empty input (after ) at line 1, column 2 [parse.c:1062] in '1.",
            ),
            (
                " x",
                "Empty input (after ) at line 1, column 2 [parse.c:1062] in ' x",
            ),
            (
                "\nx",
                "Empty input (after ) at line 1, column 2 [parse.c:1062] in '\nx",
            ),
            (
                "{\"a\":\n x}",
                "unexpected character (after a) at line 2, column 3 [parse.c:762] in '{\"a\":\n x}",
            ),
            (
                "[1,]",
                "expected array element, not an array close (after ) at line 1, column 4 [parse.c:618] in '[1,]",
            ),
            (
                r#"{"a":1,}"#,
                "expected hash key, not a hash close (after a) at line 1, column 8 [parse.c:643] in '{\"a\":1,}",
            ),
            (
                "{'a':1}",
                "unexpected character (after ) at line 1, column 2 [parse.c:762] in '{'a':1}",
            ),
            (
                "01",
                "Empty input (after ) at line 1, column 2 [parse.c:1062] in '01",
            ),
            (
                "1e",
                "Empty input (after ) at line 1, column 2 [parse.c:1062] in '1e",
            ),
            (
                "[1] [2]",
                "unexpected characters after the JSON document (after ) at line 1, column 4 [parse.c:696] in '[1] [2]",
            ),
            (
                r#"{"a": {"b": [1, {"c": x}]}}"#,
                "unexpected character (after a.b[1].c) at line 1, column 23 [parse.c:762] in '{\"a\": {\"b\": [1, {\"c\": x}]}}",
            ),
            (
                r#"{"a": [x]}"#,
                "unexpected character (after a[0]) at line 1, column 8 [parse.c:762] in '{\"a\": [x]}",
            ),
            (
                "[[x]]",
                "unexpected character (after [0][0]) at line 1, column 3 [parse.c:762] in '[[x]]",
            ),
            (
                "[1, x]",
                "unexpected character (after [1]) at line 1, column 5 [parse.c:762] in '[1, x]",
            ),
            (
                r#"{"a": tx}"#,
                "expected true (after a) at line 1, column 8 [parse.c:121] in '{\"a\": tx}",
            ),
            (
                "abc def",
                "Empty input (after ) at line 1, column 1 [parse.c:1062] in 'abc def",
            ),
            (
                "[fx]",
                "expected false (after [0]) at line 1, column 3 [parse.c:129] in '[fx]",
            ),
            (
                "[nx]",
                "not a number or other value (after [0]) at line 1, column 1 [parse.c:470] in '[nx]",
            ),
            (
                "[\"abc",
                "quoted string not terminated (after [0]) at line 1, column 5 [parse.c:367] in '[\"abc",
            ),
            (
                "[1.]",
                "not a number (after [0]) at line 1, column 3 [parse.c:512] in '[1.]",
            ),
            (
                "[01]",
                "not a number (after [0]) at line 1, column 3 [parse.c:493] in '[01]",
            ),
            (
                "[1x]",
                "unexpected character (after [1]) at line 1, column 3 [parse.c:762] in '[1x]",
            ),
            (
                r#"{"a""#,
                "unexpected character (after a) at line 1, column 4 [parse.c:703] in '{\"a\"",
            ),
            (
                r#"{"a":"#,
                "unexpected character (after a) at line 1, column 5 [parse.c:703] in '{\"a\":",
            ),
            (
                "{1:2}",
                "expected hash pair or close (after ) at line 1, column 2 [parse.c:595] in '{1:2}",
            ),
            (
                "[1",
                "unexpected character (after [1]) at line 1, column 2 [parse.c:703] in '[1",
            ),
            (
                r#"{"a":1"#,
                "unexpected character (after a) at line 1, column 6 [parse.c:703] in '{\"a\":1",
            ),
            (
                "[1]]",
                "unexpected array close (after ) at line 1, column 4 [parse.c:613] in '[1]]",
            ),
            (
                r#"{"a":1}}"#,
                "unexpected hash close (after ) at line 1, column 8 [parse.c:638] in '{\"a\":1}}",
            ),
            (
                "true x",
                "unexpected character (after ) at line 1, column 6 [parse.c:762] in 'true x",
            ),
            (
                r#""a" "b""#,
                "unexpected characters after the JSON document (after ) at line 1, column 4 [parse.c:696] in '\"a\" \"b\"",
            ),
            (
                "[t]",
                "expected true (after [0]) at line 1, column 3 [parse.c:121] in '[t]",
            ),
            (
                "[tr",
                "expected true (after [0]) at line 1, column 4 [parse.c:121] in '[tr",
            ),
            (
                r#"{"a":{"b":1}"#,
                "unexpected character (after a) at line 1, column 12 [parse.c:703] in '{\"a\":{\"b\":1}",
            ),
            (
                r#"[{"a":1},"#,
                "unexpected character (after [1]) at line 1, column 9 [parse.c:703] in '[{\"a\":1},",
            ),
            (
                "1 2",
                "unexpected characters after the JSON document (after ) at line 1, column 2 [parse.c:696] in '1 2",
            ),
            (
                r#"{"a":1 "b":2}"#,
                "expected comma, not a string (after a) at line 1, column 9 [parse.c:416] in '{\"a\":1 \"b\":2}",
            ),
            (
                r#"{"a":1,"b"}"#,
                "expected colon, not a hash close (after b) at line 1, column 11 [parse.c:643] in '{\"a\":1,\"b\"}",
            ),
        ];
        for (text, expected) in cases {
            assert_eq!(
                describe_parse_error(text).as_deref(),
                Some(expected),
                "{text:?}"
            );
        }
        assert_eq!(scan("[1e]", false), Some(ParseError::InvalidFloat));
    }

    /// Valid documents produce no Oj error and dump as compact, ASCII-only JSON.
    #[test]
    fn valid_documents_dump_like_oj() {
        for text in [
            r#"{"a": [1, 2.5, "x"], "b": null}"#,
            "5",
            "\"hi\"",
            "[]",
            "true",
        ] {
            assert_eq!(scan(text, false), None, "{text}");
        }
        let value: Value = serde_json::from_str(r#"{"n": "é😀", "f": 1.0, "e": 1e3}"#).unwrap();
        assert_eq!(
            dump(&value),
            r#"{"n":"\u00e9\ud83d\ude00","f":1.0,"e":1000.0}"#
        );
    }
}
