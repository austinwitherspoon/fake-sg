//! Store uploaded files and thumbnails, and their Attachment and image-field side effects, in one
//! write transaction.

use std::time::Duration;

use rusqlite::{OptionalExtension, Transaction, TransactionBehavior};
use serde_json::{Value, json};

use super::{attachment_project, create, fault, initialize_actor, touch_updated_at, update};
use crate::shotgun_api::{identity::Claim, read::ReadError};
use crate::{
    database::Database,
    file_storage::{Contents, FileStorage},
    schema::{self, FieldType, Schema},
};

/// Create an uploaded Attachment and its optional owner field atomically.
pub(crate) fn upload(
    schema: &Schema,
    database: &Database,
    upload: crate::shotgun_api::upload::Upload,
    claim: Option<&Claim>,
    storage: &FileStorage,
) -> Result<i64, ReadError> {
    let image = rendered_image(&upload)?;
    let preview = if (upload.entity_type.as_str(), upload.field_name.as_deref())
        == ("Version", Some("sg_uploaded_movie"))
    {
        Some(movie_preview(&upload, image.clone()))
    } else {
        None
    };
    let mut database = database.open_read_write()?;
    database.busy_timeout(Duration::from_secs(5))?;
    let transaction = database.transaction_with_behavior(TransactionBehavior::Immediate)?;
    crate::schema_clone::records::ensure_connection_constraints(schema, &transaction)?;
    initialize_actor(schema, &transaction, claim)?;
    let owner = schema
        .entities
        .get(&upload.entity_type)
        .filter(|entity| entity.official_schema.is_some())
        .ok_or_else(|| fault("Unknown upload entity type"))?;
    let exists: bool = transaction.query_row(
        &format!(
            "SELECT EXISTS(SELECT 1 FROM {} WHERE id = ?1)",
            schema::quote(&upload.entity_type)
        ),
        [upload.entity_id],
        |row| row.get(0),
    )?;
    if !exists {
        return Err(fault("Upload owner does not exist"));
    }
    let target_column = if let Some(name) = &upload.field_name {
        let field = owner
            .fields
            .get(name)
            .ok_or_else(|| fault("Upload field does not exist"))?;
        // Links to Attachments, such as a Note's `attachments`, need no write of their own.
        let links_files = match &field.data_type {
            FieldType::MultiEntity(metadata) => metadata
                .allowed_types()?
                .is_some_and(|types| types.contains(&"Attachment")),
            _ => false,
        };
        if !links_files && !matches!(field.data_type, FieldType::Url(_))
            || field
                .official_schema()
                .and_then(|schema| schema.get("editable"))
                .and_then(|editable| editable.get("value"))
                .and_then(Value::as_bool)
                == Some(false)
        {
            return Err(fault("Upload field is not an editable URL field"));
        }
        if links_files {
            None
        } else {
            Some((
                name.as_str(),
                field
                    .storage
                    .scalar_column()
                    .ok_or_else(|| fault("Upload field storage is unavailable"))?,
            ))
        }
    } else {
        None
    };
    let project = attachment_project(
        schema,
        &transaction,
        &upload.entity_type,
        upload.entity_id,
        &[],
    )?;
    let attachment = schema
        .entities
        .get("Attachment")
        .ok_or_else(|| fault("Attachment schema is unavailable"))?;
    let id = create_file_record(schema, &transaction, attachment)?;
    let file = NewFile {
        schema,
        transaction: &transaction,
        attachment,
        id,
    };
    let value = json!({
        "url": crate::shotgun_api::upload::stored_url(id), "name": upload.display_name,
        "content_type": upload.content_type, "link_type": "upload",
        "type": "Attachment", "id": id,
    })
    .to_string();
    let size = upload
        .contents
        .len()
        .map_err(|error| ReadError::Internal(error.into()))?;
    let size = i64::try_from(size).map_err(|_| fault("Upload file is too large"))?;
    let owner_link = json!([{"type": upload.entity_type, "id": upload.entity_id}]);
    // The legacy upload route and the REST API fill in an Attachment in different orders.
    if upload.rest {
        file.set("this_file", &value)?;
        file.name(&upload.filename)?;
        file.describe(&upload.filename, size)?;
        file.show_image(image.clone(), storage)?;
        file.name(&upload.display_name)?;
        if let Some(project) = &project {
            file.link("project", project)?;
        }
        file.link("attachment_links", &owner_link)?;
        file.log_name(&upload.filename, &upload.display_name)?;
        file.tag(&upload)?;
    } else {
        // Its tags come first, while it still has no name.
        file.tag(&upload)?;
        file.set("this_file", &value)?;
        file.name(&upload.display_name)?;
        if let Some(project) = &project {
            crate::shotgun_api::event_log::quietly(|| file.link("project", project))?;
        }
        file.link("attachment_links", &owner_link)?;
        file.describe(&upload.filename, size)?;
        file.show_image(image.clone(), storage)?;
        file.log_name(&upload.filename, &upload.display_name)?;
        if let Some(project) = &project {
            file.log_project(project)?;
        }
    }
    if let Some(created_at) = &upload.created_at {
        let column = attachment
            .fields
            .get("created_at")
            .and_then(|field| field.storage.scalar_column())
            .ok_or_else(|| fault("Attachment creation time storage is unavailable"))?;
        let (seconds, suffix) = created_at
            .split_at_checked(19)
            .ok_or_else(|| fault("Invalid upload creation time"))?;
        let suffix = if let Some(fraction) = suffix.strip_prefix('.') {
            let digits = fraction.bytes().take_while(u8::is_ascii_digit).count();
            if digits == 0 {
                return Err(fault("Invalid upload creation time"));
            }
            &fraction[digits..]
        } else {
            suffix
        };
        let value = format!("{seconds}{suffix}");
        let normalized: Option<String> = transaction.query_row(
            "SELECT strftime('%Y-%m-%dT%H:%M:%SZ', ?1)",
            [value],
            |row| row.get(0),
        )?;
        let normalized = normalized
            .filter(|value| crate::shotgun_api::read::valid_datetime(value))
            .ok_or_else(|| fault("Invalid upload creation time"))?;
        transaction.execute(
            &format!(
                "UPDATE \"Attachment\" SET {} = ?1 WHERE id = ?2",
                schema::quote(column)
            ),
            (normalized, id),
        )?;
    }
    if let Some(preview) = preview {
        show_movie_preview(
            schema,
            &transaction,
            owner,
            upload.entity_id,
            preview,
            storage,
        )?;
    }
    if let Some((field_name, column)) = target_column {
        let read = || {
            crate::shotgun_api::event_log::read_field_value(
                schema,
                &transaction,
                owner,
                &upload.entity_type,
                upload.entity_id,
                field_name,
            )
        };
        let before = read()?;
        transaction.execute(
            &format!(
                "UPDATE {} SET {} = ?1 WHERE id = ?2",
                schema::quote(&upload.entity_type),
                schema::quote(column)
            ),
            (&value, upload.entity_id),
        )?;
        crate::shotgun_api::event_log::log_attribute_change(
            schema,
            &transaction,
            &upload.entity_type,
            upload.entity_id,
            field_name,
            Some("url"),
            before,
            read()?,
            false,
        )?;
        touch_updated_at(owner, &transaction, &upload.entity_type, upload.entity_id)?;
    }
    storage.store_attachment(&transaction, id, &upload.content_type, upload.contents)?;
    transaction.commit()?;
    Ok(id)
}

/// Create the empty Attachment an upload fills in, logging only that it is new.
///
/// Unlike a link's Attachment, an uploaded file's status stays empty.
fn create_file_record(
    schema: &Schema,
    transaction: &Transaction<'_>,
    attachment: &schema::Entity,
) -> Result<i64, ReadError> {
    let mut params = json!({"type": "Attachment"});
    if attachment.fields.contains_key("sg_status_list") {
        params["fields"] = json!([{"field_name": "sg_status_list", "value": null}]);
    }
    create(schema, transaction, &params, false)?
        .get("id")
        .and_then(Value::as_i64)
        .ok_or_else(|| fault("Created Attachment has no ID"))
}

/// An uploaded file's new Attachment, filled in and logged one field at a time.
struct NewFile<'a> {
    schema: &'a Schema,
    transaction: &'a Transaction<'a>,
    attachment: &'a schema::Entity,
    id: i64,
}

impl NewFile<'_> {
    /// Store one scalar value without logging it, skipping fields this site lacks.
    fn set(&self, field: &str, value: impl rusqlite::ToSql) -> Result<(), ReadError> {
        if let Some(column) = self
            .attachment
            .fields
            .get(field)
            .and_then(|field| field.storage.scalar_column())
        {
            self.transaction.execute(
                &format!(
                    "UPDATE \"Attachment\" SET {} = ?1 WHERE id = ?2",
                    schema::quote(column)
                ),
                rusqlite::params![value, self.id],
            )?;
        }
        Ok(())
    }

    /// Log one field's change, if this site has the field and the value differs.
    fn log(&self, field: &str, old: Value, new: Value) -> Result<(), ReadError> {
        let Some(definition) = self.attachment.fields.get(field) else {
            return Ok(());
        };
        crate::shotgun_api::event_log::log_attribute_change(
            self.schema,
            self.transaction,
            "Attachment",
            self.id,
            field,
            crate::shotgun_api::event_log::field_data_type_name(&definition.data_type),
            old,
            new,
            false,
        )?;
        Ok(())
    }

    /// Store the name the Attachment is shown by.
    fn name(&self, name: &str) -> Result<(), ReadError> {
        self.set("display_name", name)?;
        self.set("cached_display_name", name)
    }

    /// Log a display name that differs from the file's own name.
    fn log_name(&self, filename: &str, display_name: &str) -> Result<(), ReadError> {
        self.log("display_name", json!(filename), json!(display_name))
    }

    /// Store and log the file's name, made safe for its URL, its size, and its original name.
    fn describe(&self, filename: &str, size: i64) -> Result<(), ReadError> {
        let served = crate::shotgun_api::event_log::urls::path_name(filename);
        self.set("filename", &served)?;
        self.log("filename", Value::Null, json!(served))?;
        self.set("file_size", size)?;
        self.log("file_size", Value::Null, json!(size))?;
        self.set("original_fname", filename)?;
        self.log("original_fname", Value::Null, json!(filename))
    }

    /// Give an image file its own rendered thumbnail.
    fn show_image(&self, image: Option<Vec<u8>>, storage: &FileStorage) -> Result<(), ReadError> {
        if image.is_none() || !self.attachment.fields.contains_key("image") {
            return Ok(());
        }
        let thumbnail = crate::shotgun_api::upload::Thumbnail {
            entity_type: "Attachment".to_owned(),
            entity_id: self.id,
            filmstrip: false,
            content_type: "image/jpeg".to_owned(),
            bytes: image,
        };
        save_thumbnail(self.schema, self.transaction, thumbnail, storage, false)?;
        Ok(())
    }

    /// Write and log one link field.
    fn link(&self, field: &str, value: &Value) -> Result<(), ReadError> {
        update(
            self.schema,
            self.transaction,
            &json!({
                "type": "Attachment", "id": self.id,
                "fields": [{"field_name": field, "value": value}],
            }),
            false,
            false,
        )?;
        Ok(())
    }

    /// Log a Project link that was stored earlier.
    fn log_project(&self, project: &Value) -> Result<(), ReadError> {
        let Some(id) = project.get("id").and_then(Value::as_i64) else {
            return Ok(());
        };
        let project = crate::shotgun_api::event_log::entity_ref_meta(
            self.schema,
            self.transaction,
            "Project",
            id,
        )?;
        self.log("project", Value::Null, project)
    }

    /// Link the upload's tags, creating any that are named but don't exist.
    fn tag(&self, upload: &crate::shotgun_api::upload::Upload) -> Result<(), ReadError> {
        let tags = match (&upload.tags, &upload.tag_list) {
            (Some(tags), _) => tags.clone(),
            (None, Some(names)) => upload_tags(self.schema, self.transaction, names)?,
            (None, None) => return Ok(()),
        };
        self.link("tags", &json!(tags))
    }
}

/// Render the thumbnail of an upload whose file name says it is an image.
fn rendered_image(
    upload: &crate::shotgun_api::upload::Upload,
) -> Result<Option<Vec<u8>>, ReadError> {
    let is_image = mime_guess::from_path(&upload.filename)
        .first()
        .is_some_and(|mime| mime.type_() == mime_guess::mime::IMAGE);
    if !is_image {
        return Ok(None);
    }
    Ok(match &upload.contents {
        Contents::Bytes(bytes) => crate::thumbnail::render(bytes),
        Contents::File(path) => crate::thumbnail::render(
            &std::fs::read(path).map_err(|error| ReadError::Internal(error.into()))?,
        ),
    })
}

/// What the source makes of a file uploaded to `Version.sg_uploaded_movie`.
enum MoviePreview {
    /// An image or movie, with its rendered picture when fake-sg can read one.
    Media(Option<Vec<u8>>),
    /// Any other file, which the source's transcoder gives up on.
    Unsupported,
}

/// Judge an uploaded movie by its file name; `image` is its picture if it is an image.
fn movie_preview(
    upload: &crate::shotgun_api::upload::Upload,
    image: Option<Vec<u8>>,
) -> MoviePreview {
    let kind = mime_guess::from_path(&upload.filename)
        .first()
        .map(|mime| mime.type_().as_str().to_owned());
    match kind.as_deref() {
        Some("image" | "video") => MoviePreview::Media(image),
        _ => MoviePreview::Unsupported,
    }
}

/// Give a Version the thumbnail and transcoding status its uploaded movie brings.
///
/// The status is 0 for media waiting to be transcoded, which fake-sg never
/// does, and 2 for files the source can't transcode.
fn show_movie_preview(
    schema: &Schema,
    transaction: &Transaction<'_>,
    version: &schema::Entity,
    id: i64,
    preview: MoviePreview,
    storage: &FileStorage,
) -> Result<(), ReadError> {
    let status = match preview {
        MoviePreview::Media(bytes) => {
            if version.fields.contains_key("image") {
                let thumbnail = crate::shotgun_api::upload::Thumbnail {
                    entity_type: "Version".to_owned(),
                    entity_id: id,
                    filmstrip: false,
                    content_type: "image/jpeg".to_owned(),
                    bytes,
                };
                save_thumbnail(schema, transaction, thumbnail, storage, true)?;
            }
            0
        }
        MoviePreview::Unsupported => 2,
    };
    let Some(column) = version
        .fields
        .get("sg_uploaded_movie_transcoding_status")
        .and_then(|field| field.storage.scalar_column())
        .map(schema::quote)
    else {
        return Ok(());
    };
    let before: Option<i64> = transaction.query_row(
        &format!("SELECT {column} FROM \"Version\" WHERE id = ?1"),
        [id],
        |row| row.get(0),
    )?;
    if before != Some(status) {
        transaction.execute(
            &format!("UPDATE \"Version\" SET {column} = ?1 WHERE id = ?2"),
            (status, id),
        )?;
        crate::shotgun_api::event_log::log_attribute_change(
            schema,
            transaction,
            "Version",
            id,
            "sg_uploaded_movie_transcoding_status",
            Some("number"),
            json!(before),
            json!(status),
            false,
        )?;
    }
    Ok(())
}

/// Store a thumbnail and atomically set its entity image field.
pub(crate) fn upload_thumbnail(
    schema: &Schema,
    database: &Database,
    thumbnail: crate::shotgun_api::upload::Thumbnail,
    claim: Option<&Claim>,
    storage: &FileStorage,
) -> Result<i64, ReadError> {
    let mut database = database.open_read_write()?;
    database.busy_timeout(Duration::from_secs(5))?;
    let transaction = database.transaction_with_behavior(TransactionBehavior::Immediate)?;
    crate::schema_clone::records::ensure_connection_constraints(schema, &transaction)?;
    initialize_actor(schema, &transaction, claim)?;
    let id = save_thumbnail(schema, &transaction, thumbnail, storage, false)?;
    transaction.commit()?;
    Ok(id)
}

/// Store a thumbnail inside an open transaction and point its owner's image field at it.
///
/// With `transient`, the change is logged as the placeholder the source shows
/// while it transcodes a movie.
fn save_thumbnail(
    schema: &Schema,
    transaction: &Transaction<'_>,
    thumbnail: crate::shotgun_api::upload::Thumbnail,
    storage: &FileStorage,
    transient: bool,
) -> Result<i64, ReadError> {
    let entity = schema
        .entities
        .get(&thumbnail.entity_type)
        .filter(|entity| entity.official_schema.is_some())
        .ok_or_else(|| fault("Unknown thumbnail entity type"))?;
    let name = if thumbnail.filmstrip {
        "filmstrip_image"
    } else {
        "image"
    };
    let field = entity
        .fields
        .get(name)
        .filter(|field| matches!(field.data_type, FieldType::Image(_)))
        .ok_or_else(|| fault("Thumbnail field is unavailable"))?;
    let column = field
        .storage
        .scalar_column()
        .ok_or_else(|| fault("Thumbnail storage is unavailable"))?;
    let exists: bool = transaction.query_row(
        &format!("SELECT EXISTS(SELECT 1 FROM {} e WHERE e.id = ?1 \
         AND NOT EXISTS (SELECT 1 FROM _fake_sg_retired_entities r WHERE r.entity_type = ?2 AND r.entity_id = e.id))",
         schema::quote(&thumbnail.entity_type)),
        (&thumbnail.entity_id, &thumbnail.entity_type),
        |row| row.get(0),
    )?;
    if !exists {
        return Err(fault("Thumbnail owner does not exist or is retired"));
    }
    let id = storage.store_thumbnail(
        transaction,
        None,
        (&thumbnail.entity_type, thumbnail.entity_id),
        thumbnail.filmstrip,
        &thumbnail.content_type,
        thumbnail.bytes.map(Contents::Bytes),
    )?;
    let old_url: Option<String> = transaction
        .query_row(
            &format!(
                "SELECT {} FROM {} WHERE id = ?1",
                schema::quote(column),
                schema::quote(&thumbnail.entity_type)
            ),
            [thumbnail.entity_id],
            |row| row.get(0),
        )
        .optional()?
        .flatten();
    let old_val = old_url
        .as_deref()
        .and_then(|u| u.rsplit('/').next())
        .and_then(|s| s.parse::<i64>().ok())
        .map_or(Value::Null, |v| json!(v));
    let url = crate::shotgun_api::upload::stored_thumbnail_url(
        id,
        &thumbnail.entity_type,
        thumbnail.entity_id,
        thumbnail.filmstrip,
    );
    transaction.execute(
        &format!(
            "UPDATE {} SET {} = ?1 WHERE id = ?2",
            schema::quote(&thumbnail.entity_type),
            schema::quote(column)
        ),
        (&url, thumbnail.entity_id),
    )?;
    touch_updated_at(
        entity,
        transaction,
        &thumbnail.entity_type,
        thumbnail.entity_id,
    )?;
    crate::shotgun_api::event_log::log_image_change(
        schema,
        transaction,
        &thumbnail.entity_type,
        thumbnail.entity_id,
        name,
        old_val,
        json!(id),
        old_url.as_deref().unwrap_or(""),
        if transient {
            "/images/status/transient/thumbnail_pending.png"
        } else {
            &url
        },
        transient,
    )?;
    Ok(id)
}

/// Find the image column for an active thumbnail owner.
fn thumbnail_owner<'a>(
    schema: &'a Schema,
    transaction: &Transaction<'_>,
    entity_type: &str,
    id: i64,
    filmstrip: bool,
) -> Result<(&'a schema::Entity, &'a str), ReadError> {
    let entity = schema
        .entities
        .get(entity_type)
        .filter(|entity| entity.official_schema.is_some())
        .ok_or_else(|| fault("Unknown thumbnail entity type"))?;
    let name = if filmstrip {
        "filmstrip_image"
    } else {
        "image"
    };
    let column = entity
        .fields
        .get(name)
        .filter(|field| matches!(field.data_type, FieldType::Image(_)))
        .and_then(|field| field.storage.scalar_column())
        .ok_or_else(|| fault("Thumbnail field is unavailable"))?;
    let exists: bool = transaction.query_row(
        &format!(
            "SELECT EXISTS(SELECT 1 FROM {} e WHERE e.id = ?1 \
             AND NOT EXISTS (SELECT 1 FROM _fake_sg_retired_entities r WHERE r.entity_type = ?2 AND r.entity_id = e.id))",
            schema::quote(entity_type)
        ),
        (id, entity_type),
        |row| row.get(0),
    )?;
    if !exists {
        return Err(fault("Thumbnail owner does not exist or is retired"));
    }
    Ok((entity, column))
}

/// Share a thumbnail atomically, retaining filmstrip bytes and the original thumbnail ID.
pub(in crate::shotgun_api) fn share_thumbnail(
    schema: &Schema,
    database: &Database,
    source: (String, i64),
    targets: Vec<(String, i64)>,
    filmstrip: bool,
    claim: Option<&Claim>,
    storage: &FileStorage,
) -> Result<Option<i64>, ReadError> {
    let mut database = database.open_read_write()?;
    database.busy_timeout(Duration::from_secs(5))?;
    let transaction = database.transaction_with_behavior(TransactionBehavior::Immediate)?;
    crate::schema_clone::records::ensure_connection_constraints(schema, &transaction)?;
    initialize_actor(schema, &transaction, claim)?;
    let (_, source_column) = thumbnail_owner(schema, &transaction, &source.0, source.1, filmstrip)?;
    let source_url: Option<String> = transaction.query_row(
        &format!(
            "SELECT {} FROM {} WHERE id = ?1",
            schema::quote(source_column),
            schema::quote(&source.0)
        ),
        [source.1],
        |row| row.get(0),
    )?;
    for (entity_type, id) in &targets {
        thumbnail_owner(schema, &transaction, entity_type, *id, filmstrip)?;
    }
    let mut film = None;
    let thumbnail_id = if source_url.is_none() {
        None
    } else if filmstrip {
        if source_url.as_deref()
            != Some(
                crate::shotgun_api::upload::stored_thumbnail_url(0, &source.0, source.1, true)
                    .as_str(),
            )
        {
            return Err(fault("Source filmstrip bytes are unavailable"));
        }
        let stored: bool = transaction.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = '_fake_sg_thumbnails')",
            [],
            |row| row.get(0),
        )?;
        if !stored {
            return Err(fault("Source filmstrip bytes are unavailable"));
        }
        transaction.execute_batch(
            "CREATE TABLE IF NOT EXISTS _fake_sg_shared_filmstrip_origins (
                thumbnail_id INTEGER PRIMARY KEY, source_thumbnail_id INTEGER NOT NULL
            )",
        )?;
        let value: Option<(i64, i64, String)> = transaction
            .query_row(
                "SELECT COALESCE(o.source_thumbnail_id, t.id), t.id, t.content_type \
                 FROM _fake_sg_thumbnails t LEFT JOIN _fake_sg_shared_filmstrip_origins o ON o.thumbnail_id = t.id \
                 WHERE t.entity_type = ?1 AND t.entity_id = ?2 AND t.filmstrip = 1 ORDER BY t.id DESC LIMIT 1",
                (&source.0, source.1),
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?;
        let (id, stored_id, content_type) =
            value.ok_or_else(|| fault("Source filmstrip bytes are unavailable"))?;
        let bytes = storage
            .thumbnail_bytes(&transaction, stored_id)?
            .ok_or_else(|| fault("Source filmstrip bytes are unavailable"))?;
        film = Some((content_type, bytes));
        Some(id)
    } else {
        let url = source_url
            .as_deref()
            .ok_or_else(|| fault("Source thumbnail is unavailable"))?;
        let id = url
            .split('?')
            .next()
            .and_then(|url| url.rsplit('/').next())
            .and_then(|id| id.parse::<i64>().ok())
            .filter(|id| *id > 0)
            .ok_or_else(|| fault("Source thumbnail ID is unavailable"))?;
        Some(id)
    };
    for (entity_type, id) in &targets {
        let (entity, column) = thumbnail_owner(schema, &transaction, entity_type, *id, filmstrip)?;
        let target_url = if let Some((content_type, bytes)) = &film {
            let stored_id = storage.store_thumbnail(
                &transaction,
                None,
                (entity_type, *id),
                true,
                content_type,
                Some(Contents::Bytes(bytes.clone())),
            )?;
            transaction.execute(
                "INSERT INTO _fake_sg_shared_filmstrip_origins (thumbnail_id, source_thumbnail_id) VALUES (?1, ?2)",
                (stored_id, thumbnail_id),
            )?;
            Some(crate::shotgun_api::upload::stored_thumbnail_url(
                stored_id,
                entity_type,
                *id,
                true,
            ))
        } else {
            source_url.clone()
        };
        transaction.execute(
            &format!(
                "UPDATE {} SET {} = ?1 WHERE id = ?2",
                schema::quote(entity_type),
                schema::quote(column)
            ),
            (&target_url, id),
        )?;
        touch_updated_at(entity, &transaction, entity_type, *id)?;
    }
    transaction.commit()?;
    Ok(thumbnail_id)
}

/// Find or create the active, case-insensitive tags named in an upload form.
fn upload_tags(
    schema: &Schema,
    transaction: &Transaction<'_>,
    tag_list: &str,
) -> Result<Vec<Value>, ReadError> {
    let tag = schema
        .entities
        .get("Tag")
        .ok_or_else(|| fault("Tag schema is unavailable"))?;
    let name_column = tag
        .fields
        .get("name")
        .and_then(|field| field.storage.scalar_column())
        .ok_or_else(|| fault("Tag name storage is unavailable"))?;
    let mut ids = std::collections::BTreeSet::new();
    let mut links = Vec::new();
    let mut names = Vec::<&str>::new();
    for name in tag_list
        .split(',')
        .map(str::trim)
        .filter(|name| !name.is_empty())
    {
        if let Some(previous) = names
            .iter_mut()
            .find(|previous| previous.eq_ignore_ascii_case(name))
        {
            *previous = name;
        } else {
            names.push(name);
        }
    }
    for name in names {
        let existing: Option<i64> = transaction.query_row(
            &format!(
                "SELECT t.id FROM \"Tag\" t WHERE t.{} = ?1 COLLATE NOCASE \
                 AND NOT EXISTS (SELECT 1 FROM _fake_sg_retired_entities r WHERE r.entity_type = 'Tag' AND r.entity_id = t.id) ORDER BY t.id LIMIT 1",
                schema::quote(name_column)
            ),
            [name],
            |row| row.get(0),
        ).optional()?;
        let id = if let Some(id) = existing {
            id
        } else {
            // The source logs a tag made this way as new and already named.
            let result = crate::shotgun_api::event_log::quietly(|| {
                create(
                    schema,
                    transaction,
                    &json!({
                        "type": "Tag", "fields": [{"field_name": "name", "value": name}]
                    }),
                    false,
                )
            })?;
            let id = result
                .get("id")
                .and_then(Value::as_i64)
                .ok_or_else(|| fault("Created Tag has no ID"))?;
            crate::shotgun_api::event_log::log_entity_new(schema, transaction, "Tag", id, None)?;
            id
        };
        if ids.insert(id) {
            links.push(json!({"type": "Tag", "id": id}));
        }
    }
    Ok(links)
}

/// Reject assigning one of this server's uploaded files through a URL mutation.
pub(super) fn reject_uploaded_urls(
    schema: &Schema,
    transaction: &Transaction<'_>,
    params: &Value,
    origin: Option<&str>,
) -> Result<(), ReadError> {
    let Some(entity) = params
        .get("type")
        .and_then(Value::as_str)
        .and_then(|name| schema.entities.get(name))
    else {
        return Ok(());
    };
    let Some(fields) = params.get("fields").and_then(Value::as_array) else {
        return Ok(());
    };
    let Some(origin) = origin.and_then(|origin| reqwest::Url::parse(origin).ok()) else {
        return Ok(());
    };
    for entry in fields {
        let Some(field) = entry
            .get("field_name")
            .and_then(Value::as_str)
            .and_then(|name| entity.fields.get(name))
        else {
            continue;
        };
        if !matches!(field.data_type, FieldType::Url(_)) {
            continue;
        }
        let Some(value) = entry.get("value") else {
            continue;
        };
        let Some(url) = value
            .get("url")
            .and_then(Value::as_str)
            .and_then(|url| reqwest::Url::parse(url).ok())
        else {
            continue;
        };
        if url.scheme() != origin.scheme()
            || url.host() != origin.host()
            || url.port_or_known_default() != origin.port_or_known_default()
        {
            continue;
        }
        let Some(id) = url
            .path()
            .strip_prefix("/file_serve/attachment/")
            .and_then(|path| path.split('/').next())
            .and_then(|id| id.parse::<i64>().ok())
        else {
            continue;
        };
        let has_uploads: bool = transaction.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = '_fake_sg_uploads')",
            [],
            |row| row.get(0),
        )?;
        if has_uploads
            && transaction.query_row(
                "SELECT EXISTS(SELECT 1 FROM _fake_sg_uploads WHERE attachment_id = ?1)",
                [id],
                |row| row.get::<_, bool>(0),
            )?
        {
            return Err(fault(format!(
                "API update() url hash string 'url' can't refer to an uploaded file:\n{}",
                crate::shotgun_api::read::ruby_value(value)
            )));
        }
    }
    Ok(())
}
