//! On-read evaluation for Shotgun `url_template` fields.
//!
//! A URL template field stores no value. Its JavaScript schema holds a template
//! such as `https://example.com/{code}?id={id}`, and every read fills each
//! `{field}` token from the same record. The reference server renders each
//! value the way PostgreSQL prints the column as text (floats with six
//! decimals, currency with two, checkboxes as `t`/`f`, UTC date-times as
//! `YYYY-MM-DD HH:MM:SS`), HTML-escapes it like Rack, and renders null values
//! as an empty string. A token naming anything other than a plain value field
//! (links, images, URLs, summaries, pivots, passwords, other URL templates,
//! dotted paths, or unknown names) makes the whole value null. Text outside
//! tokens, including braces that don't form a token, is copied unchanged.

use rusqlite::{Connection, OptionalExtension, types::Value as SqlValue};
use serde_json::Value;

use crate::schema::{self, Entity, FieldType, Schema, UrlTemplateMetadata};

use super::read::{ReadResult, scalar_column};

/// Fill a record's URL template, or return null when the template can't be rendered.
///
/// `clock`, `has_retired_table`, and `include_archived_projects` are passed
/// through to calculated fields named by the template. A missing record or a
/// field without a template also reads as null.
#[allow(clippy::too_many_arguments)]
pub(super) fn evaluate(
    schema: &Schema,
    transaction: &Connection,
    entity_name: &str,
    entity: &Entity,
    record_id: i64,
    metadata: &UrlTemplateMetadata,
    clock: &str,
    has_retired_table: bool,
    include_archived_projects: bool,
) -> ReadResult<Value> {
    let Some(template) = metadata.template()? else {
        return Ok(Value::Null);
    };
    let pieces = parse(template);
    let mut rendered = String::with_capacity(template.len());
    for piece in pieces {
        match piece {
            Piece::Text(text) => rendered.push_str(text),
            Piece::Token(name) => {
                let Some(text) = token_text(
                    schema,
                    transaction,
                    entity_name,
                    entity,
                    record_id,
                    name,
                    clock,
                    has_retired_table,
                    include_archived_projects,
                )?
                else {
                    return Ok(Value::Null);
                };
                rendered.push_str(&escape_html(&text.unwrap_or_default()));
            }
        }
    }
    Ok(Value::String(rendered))
}

/// One part of a parsed template: literal text or a field token.
#[derive(Debug, PartialEq)]
enum Piece<'a> {
    Text(&'a str),
    Token(&'a str),
}

/// Split a template into literal text and `{name}` tokens.
///
/// A token is a brace pair around one or more ASCII letters, digits,
/// underscores, or dots, matching the reference server: `{{code}}` holds the
/// token `code` inside literal braces, while `{ code }`, `{code-x}`, and `{}`
/// stay literal text.
fn parse(template: &str) -> Vec<Piece<'_>> {
    let bytes = template.as_bytes();
    let mut pieces = Vec::new();
    let mut literal_start = 0;
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'{' {
            let name_start = index + 1;
            let name_end = name_start
                + bytes[name_start..]
                    .iter()
                    .take_while(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.'))
                    .count();
            if name_end > name_start && bytes.get(name_end) == Some(&b'}') {
                if literal_start < index {
                    pieces.push(Piece::Text(&template[literal_start..index]));
                }
                pieces.push(Piece::Token(&template[name_start..name_end]));
                index = name_end + 1;
                literal_start = index;
                continue;
            }
        }
        index += 1;
    }
    if literal_start < bytes.len() {
        pieces.push(Piece::Text(&template[literal_start..]));
    }
    pieces
}

/// Render one token's value as text.
///
/// Returns `None` when the token can't be used, which nulls the whole
/// template, and `Some(None)` for a usable field whose value is null.
#[allow(clippy::too_many_arguments)]
fn token_text(
    schema: &Schema,
    transaction: &Connection,
    entity_name: &str,
    entity: &Entity,
    record_id: i64,
    name: &str,
    clock: &str,
    has_retired_table: bool,
    include_archived_projects: bool,
) -> ReadResult<Option<Option<String>>> {
    if name == "id" {
        return Ok(Some(Some(record_id.to_string())));
    }
    let Some(field) = entity.fields.get(name) else {
        return Ok(None);
    };
    if let FieldType::Calculated(metadata) = &field.data_type {
        let value = super::computed::evaluate_calculated(
            schema,
            transaction,
            entity_name,
            entity,
            record_id,
            name,
            metadata,
            clock,
            has_retired_table,
            include_archived_projects,
        )?;
        return Ok(Some(json_text(&value)));
    }
    if !renders_as_text(&field.data_type) {
        return Ok(None);
    }
    let Ok(column) = scalar_column(entity, name) else {
        return Ok(None);
    };
    let stored: Option<SqlValue> = transaction
        .query_row(
            &format!(
                "SELECT {} FROM {} WHERE id = ?1",
                schema::quote(column),
                schema::quote(entity_name)
            ),
            [record_id],
            |row| row.get(0),
        )
        .optional()?;
    Ok(Some(
        stored.and_then(|stored| stored_text(&field.data_type, stored)),
    ))
}

/// Report whether a stored field type can fill a template token.
///
/// The reference server only substitutes plain column values. System task
/// types were not seen on the reference site and are treated as text.
fn renders_as_text(data_type: &FieldType) -> bool {
    match data_type {
        FieldType::Number(_)
        | FieldType::Checkbox(_)
        | FieldType::Duration(_)
        | FieldType::Float(_)
        | FieldType::Percent(_)
        | FieldType::Currency(_)
        | FieldType::Text(_)
        | FieldType::Date(_)
        | FieldType::DateTime(_)
        | FieldType::List(_)
        | FieldType::StatusList(_)
        | FieldType::Serializable(_)
        | FieldType::EntityType(_)
        | FieldType::Color(_)
        | FieldType::Uuid(_)
        | FieldType::Jsonb(_)
        | FieldType::Timecode(_)
        | FieldType::Footage(_)
        | FieldType::SystemTaskType(_)
        | FieldType::Calculated(_) => true,
        FieldType::Image(_)
        | FieldType::Url(_)
        | FieldType::Password(_)
        | FieldType::Entity(_)
        | FieldType::MultiEntity(_)
        | FieldType::Addressing(_)
        | FieldType::TagList(_)
        | FieldType::Summary(_)
        | FieldType::PivotColumn(_)
        | FieldType::UrlTemplate(_)
        | FieldType::Unknown(_) => false,
    }
}

/// Print a stored SQLite value the way PostgreSQL prints the source column as text.
fn stored_text(data_type: &FieldType, stored: SqlValue) -> Option<String> {
    match (data_type, stored) {
        (_, SqlValue::Null) => None,
        (FieldType::Checkbox(_), SqlValue::Integer(value)) => {
            Some(if value == 0 { "f" } else { "t" }.to_owned())
        }
        (FieldType::Float(_), value) => real(value).map(|value| fixed(value, 6)),
        (FieldType::Currency(_), value) => real(value).map(|value| fixed(value, 2)),
        (FieldType::Percent(_), SqlValue::Real(value)) if value.fract() == 0.0 => {
            Some(format!("{value:.0}"))
        }
        (FieldType::DateTime(_), SqlValue::Text(value)) => Some(postgres_timestamp(&value)),
        (FieldType::Jsonb(_), SqlValue::Text(value)) => Some(
            serde_json::from_str::<Value>(&value)
                .map(|value| postgres_jsonb(&value))
                .unwrap_or(value),
        ),
        (_, SqlValue::Integer(value)) => Some(value.to_string()),
        (_, SqlValue::Real(value)) => Some(value.to_string()),
        (_, SqlValue::Text(value)) => Some(value),
        (_, SqlValue::Blob(_)) => None,
    }
}

/// Read a numeric SQLite value as a float.
fn real(value: SqlValue) -> Option<f64> {
    match value {
        SqlValue::Integer(value) => Some(value as f64),
        SqlValue::Real(value) if value.is_finite() => Some(value),
        _ => None,
    }
}

/// Print a decimal column with a fixed scale and no negative zero, as PostgreSQL `numeric` does.
fn fixed(value: f64, scale: usize) -> String {
    let text = format!("{value:.scale$}");
    match text.strip_prefix('-') {
        Some(magnitude) if magnitude.bytes().all(|byte| matches!(byte, b'0' | b'.')) => {
            magnitude.to_owned()
        }
        _ => text,
    }
}

/// Convert stored `YYYY-MM-DDTHH:MM:SS[.ffffff]Z` text to PostgreSQL's `timestamp` output.
///
/// PostgreSQL separates the date and time with a space, drops the zone, and
/// trims trailing zeros from fractional seconds.
fn postgres_timestamp(stored: &str) -> String {
    let text = stored
        .strip_suffix('Z')
        .unwrap_or(stored)
        .replacen('T', " ", 1);
    match text.split_once('.') {
        Some((seconds, fraction)) => {
            let fraction = fraction.trim_end_matches('0');
            if fraction.is_empty() {
                seconds.to_owned()
            } else {
                format!("{seconds}.{fraction}")
            }
        }
        None => text,
    }
}

/// Print a stored `jsonb` value in PostgreSQL's text form.
///
/// The value is already in PostgreSQL's key order and number spelling, so
/// only the separators differ from compact JSON: `", "` between items and
/// `": "` after keys.
fn postgres_jsonb(value: &Value) -> String {
    match value {
        Value::Array(items) => format!(
            "[{}]",
            items
                .iter()
                .map(postgres_jsonb)
                .collect::<Vec<_>>()
                .join(", ")
        ),
        Value::Object(entries) => format!(
            "{{{}}}",
            entries
                .iter()
                .map(|(key, item)| format!(
                    "{}: {}",
                    Value::String(key.clone()),
                    postgres_jsonb(item)
                ))
                .collect::<Vec<_>>()
                .join(", ")
        ),
        other => other.to_string(),
    }
}

/// Print a calculated field's JSON value as template text.
fn json_text(value: &Value) -> Option<String> {
    match value {
        Value::Null => None,
        Value::Bool(value) => Some(if *value { "t" } else { "f" }.to_owned()),
        Value::String(value) => Some(value.clone()),
        other => Some(other.to_string()),
    }
}

/// Escape HTML special characters like Rack's `escape_html`.
///
/// The reference escapes `&`, `<`, `>`, `"`, and `'` (as `&#x27;`) in
/// substituted values. `shotgun_api3` turns `&lt;` back into `<` when it
/// reads results, so RPC callers see an unescaped `<`.
fn escape_html(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for character in text.chars() {
        match character {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&#x27;"),
            other => escaped.push(other),
        }
    }
    escaped
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    /// Find tokens only where braces surround letters, digits, underscores, or dots.
    #[test]
    fn parse_matches_reference_token_rules() {
        assert_eq!(
            parse("{{code}}"),
            [Piece::Text("{"), Piece::Token("code"), Piece::Text("}")]
        );
        assert_eq!(parse("{code}{"), [Piece::Token("code"), Piece::Text("{")]);
        assert_eq!(parse("{{code}"), [Piece::Text("{"), Piece::Token("code")]);
        assert_eq!(parse("{code.x}"), [Piece::Token("code.x")]);
        assert_eq!(parse("{_}"), [Piece::Token("_")]);
        for literal in [
            "{ code }",
            "{code-x}",
            "{code:x}",
            "{}",
            "{code|id}",
            "%7Bcode%7D",
            "",
        ] {
            assert!(
                parse(literal)
                    .iter()
                    .all(|piece| matches!(piece, Piece::Text(_))),
                "{literal}"
            );
        }
    }

    /// Escape the same characters as the reference and leave the rest alone.
    #[test]
    fn escape_matches_rack() {
        assert_eq!(
            escape_html("a&b<c>\"d'e/f?g#h%i+ü"),
            "a&amp;b&lt;c&gt;&quot;d&#x27;e/f?g#h%i+ü"
        );
        assert_eq!(escape_html("&lt;"), "&amp;lt;");
    }

    /// Print numeric, checkbox, and timestamp columns as PostgreSQL text.
    #[test]
    fn stored_values_follow_postgres_text_output() {
        let float = FieldType::new("float", Default::default()).unwrap();
        let currency = FieldType::new("currency", Default::default()).unwrap();
        let checkbox = FieldType::new("checkbox", Default::default()).unwrap();
        let percent = FieldType::new("percent", Default::default()).unwrap();
        let datetime = FieldType::new("date_time", Default::default()).unwrap();
        assert_eq!(
            stored_text(&float, SqlValue::Real(1.5)).unwrap(),
            "1.500000"
        );
        assert_eq!(
            stored_text(&float, SqlValue::Real(123456.123457)).unwrap(),
            "123456.123457"
        );
        assert_eq!(
            stored_text(&float, SqlValue::Real(-0.0)).unwrap(),
            "0.000000"
        );
        assert_eq!(
            stored_text(&currency, SqlValue::Real(1e10)).unwrap(),
            "10000000000.00"
        );
        assert_eq!(
            stored_text(&currency, SqlValue::Real(-1.5)).unwrap(),
            "-1.50"
        );
        assert_eq!(stored_text(&checkbox, SqlValue::Integer(1)).unwrap(), "t");
        assert_eq!(stored_text(&checkbox, SqlValue::Integer(0)).unwrap(), "f");
        assert_eq!(stored_text(&percent, SqlValue::Real(-3.0)).unwrap(), "-3");
        assert_eq!(
            stored_text(&datetime, SqlValue::Text("2024-02-03T04:05:06Z".into())).unwrap(),
            "2024-02-03 04:05:06"
        );
        assert_eq!(
            postgres_timestamp("2026-12-08T02:09:02.005070Z"),
            "2026-12-08 02:09:02.00507"
        );
        assert_eq!(stored_text(&checkbox, SqlValue::Null), None);
    }

    /// Print jsonb with PostgreSQL's separators and calculated values as text.
    #[test]
    fn jsonb_and_calculated_values_print_as_text() {
        let stored = json!({"a": "x'y", "c": {"x": 1.0, "z": true}, "bb": [1, 2.5, null]});
        assert_eq!(
            postgres_jsonb(&stored),
            r#"{"a": "x'y", "c": {"x": 1.0, "z": true}, "bb": [1, 2.5, null]}"#
        );
        assert_eq!(json_text(&json!(600)).unwrap(), "600");
        assert_eq!(json_text(&json!(0.625)).unwrap(), "0.625");
        assert_eq!(json_text(&json!(false)).unwrap(), "f");
        assert_eq!(json_text(&Value::Null), None);
    }
}
