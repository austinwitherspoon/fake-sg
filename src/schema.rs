//! In-memory Shotgun schema and its lossless SQLite representation.
//!
//! Entity and field maps are ordered for deterministic inspection. Raw official,
//! JavaScript, and inferred metadata remain separate so callers can distinguish
//! observed schema from fake-sg's inferred relationship structures.

use std::{collections::BTreeMap, error::Error, io, path::Path};

use rusqlite::{Connection, OpenFlags, Transaction, params};
use serde_json::Value;

mod field_type;
pub use field_type::*;

/// A schema operation can fail on malformed metadata, filesystem errors, or SQLite errors.
pub type Result<T> = std::result::Result<T, Box<dyn Error + Send + Sync>>;

/// The complete schema, indexed by entity type and then field name.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Schema {
    pub entities: BTreeMap<String, Entity>,
}

/// Entity metadata and fields, including any inferred Connection entities.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Entity {
    pub official_schema: Option<Value>,
    pub javascript_schema: Option<Value>,
    pub inferred_schema: Option<Value>,
    pub fields: BTreeMap<String, Field>,
}

/// A field's metadata and physical SQLite column mappings.
#[derive(Clone, Debug, PartialEq)]
pub struct Field {
    pub display_column_id: Option<i64>,
    pub data_type: FieldType,
    pub display_name: Option<String>,
    pub description: Option<String>,
    pub value_column: Option<String>,
    pub entity_type_column: Option<String>,
    pub entity_id_column: Option<String>,
}

impl Field {
    /// Return the unchanged official field metadata, if it was supplied.
    pub fn official_schema(&self) -> Option<&Value> {
        self.data_type.metadata().official.as_ref()
    }

    /// Return the unchanged JavaScript field metadata, if it was supplied.
    pub fn javascript_schema(&self) -> Option<&Value> {
        self.data_type.metadata().javascript.as_ref()
    }

    /// Return inferred field metadata independently of the source metadata.
    pub fn inferred_schema(&self) -> Option<&Value> {
        self.data_type.metadata().inferred.as_ref()
    }

    /// Set generated routing without modifying the server's original metadata.
    pub(crate) fn set_inferred_schema(&mut self, metadata: Value) {
        self.data_type.metadata_mut().inferred = Some(metadata);
    }
}

/// Quote identifiers because remote schema names are not trusted SQL.
pub(crate) fn quote(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// Choose the existing SQLite storage affinity for a stored scalar field.
pub(crate) fn scalar_type(data_type: &str) -> Option<&'static str> {
    match data_type {
        "number" | "checkbox" | "duration" => Some("INTEGER"),
        "float" | "percent" | "currency" => Some("REAL"),
        "text" | "date" | "date_time" | "image" | "list" | "status_list" | "url"
        | "serializable" | "entity_type" | "color" | "uuid" | "password" | "jsonb" | "timecode" => {
            Some("TEXT")
        }
        _ => None,
    }
}

/// Parse optional JSON metadata while reporting malformed stored data.
fn parse_metadata(value: Option<String>) -> Result<Option<Value>> {
    Ok(value
        .map(|value| serde_json::from_str(&value))
        .transpose()?)
}

/// Build the physical columns described by an entity's fields.
fn columns(entity: &Entity) -> Result<BTreeMap<String, &'static str>> {
    let mut columns = BTreeMap::from([("id".to_owned(), "INTEGER")]);
    let mut names = BTreeMap::from([("id".to_owned(), "id".to_owned())]);
    for (field_name, field) in &entity.fields {
        if field.data_type.as_str().is_empty() {
            return Err(io::Error::other(format!("field {field_name:?} has no data type")).into());
        }
        if field.entity_type_column.is_some() != field.entity_id_column.is_some() {
            return Err(io::Error::other(format!(
                "field {field_name:?} has an incomplete entity reference"
            ))
            .into());
        }
        for (name, data_type) in [
            (
                field.value_column.as_ref(),
                scalar_type(field.data_type.as_str()).unwrap_or("TEXT"),
            ),
            (field.entity_type_column.as_ref(), "TEXT"),
            (field.entity_id_column.as_ref(), "INTEGER"),
        ] {
            let Some(name) = name else { continue };
            if name.eq_ignore_ascii_case("id")
                && field_name.eq_ignore_ascii_case("id")
                && data_type == "INTEGER"
            {
                continue;
            }
            if name.is_empty()
                || names
                    .insert(name.to_ascii_lowercase(), name.clone())
                    .is_some()
            {
                return Err(io::Error::other(format!("duplicate or empty column {name:?}")).into());
            }
            columns.insert(name.clone(), data_type);
        }
    }
    Ok(columns)
}

impl Schema {
    /// Write a new database atomically, preserving metadata and creating empty entity tables.
    ///
    /// Existing destinations are never overwritten, and failures leave no partial output.
    pub fn write(&self, output: &Path) -> Result<()> {
        self.write_with(output, |_| Ok(()))
    }

    /// Create the schema and additional contents in one atomic database publication.
    pub(crate) fn write_with(
        &self,
        output: &Path,
        populate: impl FnOnce(&Transaction<'_>) -> Result<()>,
    ) -> Result<()> {
        if output.exists() {
            return Err(
                io::Error::new(io::ErrorKind::AlreadyExists, "output file already exists").into(),
            );
        }
        if self.entities.is_empty() {
            return Err(io::Error::other("cannot write an empty schema").into());
        }
        let parent = output
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let temporary = tempfile::Builder::new()
            .prefix(".fake-sg-schema-")
            .tempfile_in(parent)?
            .into_temp_path();
        let mut database = Connection::open(&temporary)?;
        let transaction = database.transaction()?;
        transaction.execute_batch(
            "CREATE TABLE _fake_sg_entities (
                name TEXT PRIMARY KEY, official_schema TEXT, javascript_schema TEXT, inferred_schema TEXT
            );
            CREATE TABLE _fake_sg_display_columns (
                entity_type TEXT NOT NULL, name TEXT NOT NULL, display_column_id INTEGER,
                data_type TEXT NOT NULL, display_name TEXT, description TEXT,
                value_column TEXT, entity_type_column TEXT, entity_id_column TEXT,
                official_schema TEXT, javascript_schema TEXT, inferred_schema TEXT,
                PRIMARY KEY (entity_type, name)
            );",
        )?;
        for (name, entity) in &self.entities {
            let fields = columns(entity)?;
            let definitions = fields
                .iter()
                .map(|(column, data_type)| {
                    if column == "id" {
                        "\"id\" INTEGER PRIMARY KEY".to_owned()
                    } else {
                        format!("{} {data_type}", quote(column))
                    }
                })
                .collect::<Vec<_>>();
            transaction.execute_batch(&format!(
                "CREATE TABLE {} ({})",
                quote(name),
                definitions.join(", ")
            ))?;
            transaction.execute(
                "INSERT INTO _fake_sg_entities (name, official_schema, javascript_schema, inferred_schema) VALUES (?1, ?2, ?3, ?4)",
                params![name, entity.official_schema.as_ref().map(Value::to_string), entity.javascript_schema.as_ref().map(Value::to_string), entity.inferred_schema.as_ref().map(Value::to_string)],
            )?;
            for (field_name, field) in &entity.fields {
                transaction.execute(
                    "INSERT INTO _fake_sg_display_columns (entity_type, name, display_column_id, data_type, display_name, description, value_column, entity_type_column, entity_id_column, official_schema, javascript_schema, inferred_schema) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
                    params![name, field_name, field.display_column_id, field.data_type.as_str(), field.display_name, field.description, field.value_column, field.entity_type_column, field.entity_id_column, field.official_schema().map(Value::to_string), field.javascript_schema().map(Value::to_string), field.inferred_schema().map(Value::to_string)],
                )?;
            }
        }
        populate(&transaction)?;
        transaction.commit()?;
        database.close().map_err(|(_, error)| error)?;
        temporary.persist_noclobber(output)?;
        Ok(())
    }

    /// Load and validate a schema from an existing SQLite file without creating or changing it.
    ///
    /// Missing catalogs, malformed metadata, orphan fields, and mismatched entity
    /// tables are errors rather than incomplete in-memory schemas.
    pub fn load(path: &Path) -> Result<Self> {
        let mut database = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        let transaction = database.transaction()?;
        let mut entities = BTreeMap::new();
        {
            let mut statement = transaction.prepare("SELECT name, official_schema, javascript_schema, inferred_schema FROM _fake_sg_entities")?;
            let rows = statement.query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, Option<String>>(3)?,
                ))
            })?;
            for row in rows {
                let (name, official, javascript, inferred) = row?;
                entities.insert(
                    name,
                    Entity {
                        official_schema: parse_metadata(official)?,
                        javascript_schema: parse_metadata(javascript)?,
                        inferred_schema: parse_metadata(inferred)?,
                        fields: BTreeMap::new(),
                    },
                );
            }
        }
        if entities.is_empty() {
            return Err(io::Error::other("database contains an empty schema").into());
        }
        {
            let mut statement = transaction.prepare(
                "SELECT entity_type, name, display_column_id, data_type, display_name, description, value_column, entity_type_column, entity_id_column, official_schema, javascript_schema, inferred_schema FROM _fake_sg_display_columns",
            )?;
            let mut rows = statement.query([])?;
            while let Some(row) = rows.next()? {
                let entity_name: String = row.get(0)?;
                let field_name: String = row.get(1)?;
                let field = Field {
                    display_column_id: row.get(2)?,
                    data_type: FieldType::new(
                        &row.get::<_, String>(3)?,
                        Metadata::new(
                            parse_metadata(row.get(9)?)?,
                            parse_metadata(row.get(10)?)?,
                            parse_metadata(row.get(11)?)?,
                        ),
                    )?,
                    display_name: row.get(4)?,
                    description: row.get(5)?,
                    value_column: row.get(6)?,
                    entity_type_column: row.get(7)?,
                    entity_id_column: row.get(8)?,
                };
                let entity = entities.get_mut(&entity_name).ok_or_else(|| {
                    io::Error::other(format!("field {entity_name}.{field_name} has no entity"))
                })?;
                if entity.fields.insert(field_name.clone(), field).is_some() {
                    return Err(io::Error::other(format!(
                        "duplicate field {entity_name}.{field_name}"
                    ))
                    .into());
                }
            }
        }
        for (name, entity) in &entities {
            let expected = columns(entity)?;
            let mut statement =
                transaction.prepare(&format!("PRAGMA table_info({})", quote(name)))?;
            let mut actual = BTreeMap::new();
            let mut id_is_primary = false;
            for row in statement.query_map([], |row| {
                Ok((
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, i64>(5)?,
                ))
            })? {
                let (column, data_type, primary_key) = row?;
                if column == "id" && primary_key == 1 {
                    id_is_primary = true;
                }
                actual.insert(column, data_type.to_ascii_uppercase());
            }
            if !id_is_primary
                || expected.len() != actual.len()
                || expected.iter().any(|(column, data_type)| {
                    actual.get(column).map(String::as_str) != Some(*data_type)
                })
            {
                return Err(io::Error::other(format!(
                    "entity table {name:?} does not match schema metadata"
                ))
                .into());
            }
        }
        transaction.commit()?;
        Ok(Self { entities })
    }
}
