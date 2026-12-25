//! Describe file and link field values the way Shotgun writes them in event `meta`.
//!
//! Reads return a URL field as an API hash (`url`, `name`, `link_type`, and so
//! on), but events hold the web app's own description of the linked Attachment.

use rusqlite::{OptionalExtension, Transaction};
use serde_json::{Map, Value, json};

use crate::schema::{self, Schema};
use crate::shotgun_api::{read::ReadError, url::link_name, write::generated_uuid};

/// Name the web app's icon for a file's content type.
///
/// Only exact, known types have their own icon, so `text/csv` or a type with
/// a charset gets the generic one, as on the source.
fn icon_class(content_type: Option<&str>) -> &'static str {
    match content_type.unwrap_or_default() {
        "text/plain" => "filetype_icon_text",
        "application/pdf" => "filetype_icon_pdf",
        "application/msword" | "text/rtf" | "application/rtf" => "filetype_icon_doc",
        "application/vnd.ms-excel" | "application/excel" => "filetype_icon_excel-csv",
        "image/png" | "image/jpeg" | "image/gif" => "filetype_icon_image",
        "audio/mpeg" => "filetype_icon_sound",
        "video/mpeg" | "video/quicktime" => "filetype_icon_movie",
        "video/x-ms-wmv" => "filetype_icon_wmv",
        _ => "filetype_icon_misc",
    }
}

/// Make a file name safe for a URL path by replacing punctuation and spaces.
pub(in crate::shotgun_api) fn path_name(name: &str) -> String {
    name.chars()
        .map(|c| {
            if c.is_alphanumeric() || matches!(c, '_' | '-' | '.') {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// Read one text column of an Attachment, or `None` when the site or record lacks it.
fn attachment_text(
    schema: &Schema,
    transaction: &Transaction<'_>,
    id: i64,
    field: &str,
) -> Result<Option<String>, ReadError> {
    let Some(column) = schema
        .entities
        .get("Attachment")
        .and_then(|entity| entity.fields.get(field))
        .and_then(|field| field.storage.scalar_column())
    else {
        return Ok(None);
    };
    Ok(transaction
        .query_row(
            &format!(
                "SELECT {} FROM \"Attachment\" WHERE id = ?1",
                schema::quote(column)
            ),
            [id],
            |row| row.get(0),
        )
        .optional()?
        .flatten())
}

/// Report whether an Attachment holds an uploaded file rather than a link.
///
/// Shotgun gives uploaded files no UUID, so references to them leave it out.
pub(super) fn is_uploaded_file(
    schema: &Schema,
    transaction: &rusqlite::Connection,
    id: i64,
) -> Result<bool, ReadError> {
    let Some(column) = schema
        .entities
        .get("Attachment")
        .and_then(|entity| entity.fields.get("this_file"))
        .and_then(|field| field.storage.scalar_column())
    else {
        return Ok(false);
    };
    Ok(transaction
        .query_row(
            &format!(
                "SELECT COALESCE(json_extract({}, '$.link_type') = 'upload', 0) FROM \"Attachment\" WHERE id = ?1",
                schema::quote(column)
            ),
            [id],
            |row| row.get(0),
        )
        .optional()?
        .unwrap_or(false))
}

/// Convert a stored URL field value to the description Shotgun logs in events.
pub(super) fn event_value(
    schema: &Schema,
    transaction: &Transaction<'_>,
    stored: &Value,
) -> Result<Value, ReadError> {
    let name = link_name(stored);
    let Some(stored) = stored.as_object() else {
        return Ok(Value::Null);
    };
    let text = |key: &str| stored.get(key).and_then(Value::as_str);
    let id = stored.get("id").and_then(Value::as_i64);
    let mut value = Map::new();
    let mut describe = |kind: &str, name: Option<&str>, icon: &str, class: &str| {
        value.insert("attachment_id".to_owned(), json!(id));
        value.insert("attachment_type".to_owned(), json!(kind));
        value.insert("display_name".to_owned(), json!(name));
        value.insert(
            "icon_url".to_owned(),
            json!(format!("/images/filetypes/{icon}.png")),
        );
        value.insert("icon_class".to_owned(), json!(class));
    };
    match text("link_type") {
        Some("upload") => {
            let icon = icon_class(text("content_type"));
            describe("uploaded_file", name, icon, icon);
            let id = id.unwrap_or_default();
            let original = attachment_text(schema, transaction, id, "original_fname")?
                .or_else(|| name.map(str::to_owned))
                .unwrap_or_default();
            value.insert(
                "url".to_owned(),
                json!(format!(
                    "/file_serve/attachment/{id}/{}",
                    path_name(&original)
                )),
            );
            if attachment_text(schema, transaction, id, "image")?.is_some() {
                value.insert(
                    "fullsize_thumbnail_url".to_owned(),
                    json!(format!("/thumbnail/full/Attachment/{id}")),
                );
            }
            value.insert("original_fname".to_owned(), json!(original));
            return Ok(Value::Object(value));
        }
        Some("local") => {
            let icon = icon_class(text("content_type"));
            describe("local_storage", name, icon, icon);
            value.insert(
                "local_storage_id".to_owned(),
                json!(stored.get("local_storage").and_then(|link| link.get("id"))),
            );
            value.insert("file_path".to_owned(), json!(text("relative_path")));
        }
        _ => {
            describe("http_url", name, "filetype_icon_misc", "icon_web");
            value.insert("url".to_owned(), json!(text("url")));
        }
    }
    value.insert(
        "attachment_uuid".to_owned(),
        json!(id.map(|id| generated_uuid("Attachment", id))),
    );
    Ok(Value::Object(value))
}

/// Return the name a new Attachment has before one is given: its URL or path.
pub(super) fn unnamed_display(
    schema: &Schema,
    transaction: &Transaction<'_>,
    id: i64,
) -> Result<Value, ReadError> {
    let stored = attachment_text(schema, transaction, id, "this_file")?
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .unwrap_or_default();
    let value = event_value(schema, transaction, &stored)?;
    Ok(value
        .get("file_path")
        .or_else(|| value.get("url"))
        .cloned()
        .unwrap_or_default())
}

#[cfg(test)]
mod tests {
    //! Check icon and file name rules observed on the reference server.

    use super::*;

    /// Give only exact, known content types their own icon.
    #[test]
    fn icons_follow_exact_content_types() {
        assert_eq!(icon_class(Some("image/gif")), "filetype_icon_image");
        for other in [
            Some("text/csv"),
            Some("text/plain; charset=utf-8"),
            Some("image/bmp"),
            None,
        ] {
            assert_eq!(icon_class(other), "filetype_icon_misc");
        }
    }

    /// Keep letters, digits, underscores, hyphens, and dots in served file names.
    #[test]
    fn served_names_replace_punctuation() {
        assert_eq!(path_name("a-b(1) é%&#x.txt"), "a-b_1__é___x.txt");
    }
}
