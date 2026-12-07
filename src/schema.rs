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
    /// Entity type names in the source JavaScript schema's order, which Shotgun
    /// uses when it lists valid entity types in faults.
    pub javascript_order: Vec<String>,
    /// Field names per entity type in the source's own order.
    ///
    /// Shotgun lists fields (in `schema_read` and REST records) in an internal
    /// order, not alphabetically. Clones record it here, and it survives
    /// SQLite round trips as the catalog's row order. An entity type without
    /// an entry, or fields missing from its entry, fall back to alphabetical
    /// order; see [`Schema::ordered_fields`].
    pub field_order: BTreeMap<String, Vec<String>>,
}

impl Schema {
    /// Return an entity type's field names in the source's order.
    ///
    /// Fields recorded in [`Schema::field_order`] come first, in that order;
    /// any other fields, such as ones created later, follow alphabetically.
    /// Names in the recorded order that no longer exist are skipped. Unknown
    /// entity types have no fields.
    pub fn ordered_fields(&self, entity_type: &str) -> Vec<&str> {
        let Some(entity) = self.entities.get(entity_type) else {
            return Vec::new();
        };
        let mut seen = std::collections::BTreeSet::new();
        let mut ordered = Vec::with_capacity(entity.fields.len());
        for name in self.field_order.get(entity_type).into_iter().flatten() {
            if let Some((name, _)) = entity.fields.get_key_value(name)
                && seen.insert(name.as_str())
            {
                ordered.push(name.as_str());
            }
        }
        for name in entity.fields.keys() {
            if seen.insert(name.as_str()) {
                ordered.push(name.as_str());
            }
        }
        ordered
    }
}

/// Entity metadata and fields, including any inferred Connection entities.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Entity {
    pub official_schema: Option<Value>,
    pub javascript_schema: Option<Value>,
    pub inferred_schema: Option<Value>,
    pub fields: BTreeMap<String, Field>,
}

impl Entity {
    /// Return the singular underscored name (`asset`) from the JavaScript schema.
    ///
    /// The REST API uses it for links such as a created field's `self` link.
    /// It is `None` when the clone has no JavaScript metadata for the type.
    pub fn name_underscored(&self) -> Option<&str> {
        self.javascript_name("name_underscored")
    }

    /// Return the plural underscored name (`assets`) from the JavaScript schema.
    ///
    /// The REST API builds record and `related` links with it. Reading the
    /// clone's value keeps irregular and custom-entity plurals exact.
    pub fn name_pluralized_underscored(&self) -> Option<&str> {
        self.javascript_name("name_pluralized_underscored")
    }

    /// Read one string property of the JavaScript schema without modifying it.
    fn javascript_name(&self, key: &str) -> Option<&str> {
        self.javascript_schema.as_ref()?.get(key)?.as_str()
    }
}

#[cfg(test)]
mod entity_tests {
    //! Check typed accessors over raw JavaScript entity metadata.

    use super::*;

    /// Read both REST names and tolerate missing or non-string metadata.
    #[test]
    fn javascript_names_are_read_from_metadata() {
        let entity = Entity {
            javascript_schema: Some(serde_json::json!({
                "name_underscored": "event_log_entry",
                "name_pluralized_underscored": "event_log_entries",
            })),
            ..Entity::default()
        };
        assert_eq!(entity.name_underscored(), Some("event_log_entry"));
        assert_eq!(
            entity.name_pluralized_underscored(),
            Some("event_log_entries")
        );
        assert_eq!(Entity::default().name_underscored(), None);
        let malformed = Entity {
            javascript_schema: Some(serde_json::json!({"name_underscored": 1})),
            ..Entity::default()
        };
        assert_eq!(malformed.name_underscored(), None);
    }

    /// List recorded fields first, then unrecorded ones alphabetically, skipping stale names.
    #[test]
    fn ordered_fields_prefer_the_recorded_order() {
        let field = || Field {
            display_column_id: None,
            data_type: FieldType::new("text", Metadata::default()).unwrap(),
            display_name: None,
            description: None,
            storage: FieldStorage::None,
        };
        let mut entity = Entity::default();
        for name in ["code", "id", "zeta", "alpha"] {
            entity.fields.insert(name.into(), field());
        }
        let mut schema = Schema::default();
        schema.entities.insert("Asset".into(), entity);
        assert_eq!(
            schema.ordered_fields("Asset"),
            ["alpha", "code", "id", "zeta"]
        );
        schema.field_order.insert(
            "Asset".into(),
            vec!["zeta".into(), "gone".into(), "code".into(), "zeta".into()],
        );
        assert_eq!(
            schema.ordered_fields("Asset"),
            ["zeta", "code", "alpha", "id"]
        );
        assert!(schema.ordered_fields("Missing").is_empty());
    }
}

/// Physical SQLite column layout for a field, preventing incomplete or conflicting storage.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum FieldStorage {
    /// No stored columns on the owning entity table (computed or connection-backed fields).
    #[default]
    None,
    /// A single scalar or JSON-serialized column on the owning entity table.
    Scalar(String),
    /// A pair of type and ID columns for a single-entity reference.
    EntityRef {
        type_column: String,
        id_column: String,
    },
}

impl FieldStorage {
    /// Return the single stored column name for scalar fields, if any.
    pub fn scalar_column(&self) -> Option<&str> {
        match self {
            Self::Scalar(column) => Some(column),
            Self::None | Self::EntityRef { .. } => None,
        }
    }

    /// Return the type and ID column names for single-entity reference fields, if any.
    pub fn entity_columns(&self) -> Option<(&str, &str)> {
        match self {
            Self::EntityRef {
                type_column,
                id_column,
            } => Some((type_column, id_column)),
            Self::None | Self::Scalar(_) => None,
        }
    }

    /// Build a validated storage layout from catalog columns, rejecting mixed or half-populated shapes.
    pub(crate) fn from_columns(
        field_name: &str,
        value_column: Option<String>,
        entity_type_column: Option<String>,
        entity_id_column: Option<String>,
    ) -> Result<Self> {
        match (value_column, entity_type_column, entity_id_column) {
            (None, None, None) => Ok(Self::None),
            (Some(column), None, None) => Ok(Self::Scalar(column)),
            (None, Some(type_column), Some(id_column)) => Ok(Self::EntityRef {
                type_column,
                id_column,
            }),
            _ => Err(io::Error::other(format!(
                "field {field_name:?} has invalid or conflicting storage columns"
            ))
            .into()),
        }
    }

    /// Split this storage layout into its three SQLite catalog column values.
    pub(crate) fn to_columns(&self) -> (Option<&str>, Option<&str>, Option<&str>) {
        match self {
            Self::None => (None, None, None),
            Self::Scalar(column) => (Some(column), None, None),
            Self::EntityRef {
                type_column,
                id_column,
            } => (None, Some(type_column), Some(id_column)),
        }
    }
}

/// A field's metadata and physical SQLite column mappings.
#[derive(Clone, Debug, PartialEq)]
pub struct Field {
    pub display_column_id: Option<i64>,
    pub data_type: FieldType,
    pub display_name: Option<String>,
    pub description: Option<String>,
    pub storage: FieldStorage,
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
pub(crate) fn scalar_type(data_type: &FieldType) -> Option<&'static str> {
    match data_type {
        FieldType::Number(_)
        | FieldType::Checkbox(_)
        | FieldType::Duration(_)
        | FieldType::Timecode(_)
        | FieldType::Footage(_) => Some("INTEGER"),
        FieldType::Float(_) | FieldType::Percent(_) | FieldType::Currency(_) => Some("REAL"),
        FieldType::Text(_)
        | FieldType::Date(_)
        | FieldType::DateTime(_)
        | FieldType::Image(_)
        | FieldType::List(_)
        | FieldType::StatusList(_)
        | FieldType::Url(_)
        | FieldType::Serializable(_)
        | FieldType::EntityType(_)
        | FieldType::Color(_)
        | FieldType::Uuid(_)
        | FieldType::Password(_)
        | FieldType::Jsonb(_)
        | FieldType::SystemTaskType(_) => Some("TEXT"),
        FieldType::Entity(_)
        | FieldType::MultiEntity(_)
        | FieldType::Addressing(_)
        | FieldType::TagList(_)
        | FieldType::Calculated(_)
        | FieldType::Summary(_)
        | FieldType::PivotColumn(_)
        | FieldType::Unknown(_) => None,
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
        let storage_columns: Vec<(&str, &'static str)> = match &field.storage {
            FieldStorage::None => Vec::new(),
            FieldStorage::Scalar(name) => {
                vec![(
                    name.as_str(),
                    scalar_type(&field.data_type).unwrap_or("TEXT"),
                )]
            }
            FieldStorage::EntityRef {
                type_column,
                id_column,
            } => vec![
                (type_column.as_str(), "TEXT"),
                (id_column.as_str(), "INTEGER"),
            ],
        };
        for (name, data_type) in storage_columns {
            if name.eq_ignore_ascii_case("id")
                && field_name.eq_ignore_ascii_case("id")
                && data_type == "INTEGER"
            {
                continue;
            }
            if name.is_empty()
                || names
                    .insert(name.to_ascii_lowercase(), name.to_owned())
                    .is_some()
            {
                return Err(io::Error::other(format!("duplicate or empty column {name:?}")).into());
            }
            columns.insert(name.to_owned(), data_type);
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
                name TEXT PRIMARY KEY, official_schema TEXT, javascript_schema TEXT, inferred_schema TEXT,
                javascript_position INTEGER UNIQUE
            );
            CREATE TABLE _fake_sg_display_columns (
                entity_type TEXT NOT NULL, name TEXT NOT NULL, display_column_id INTEGER,
                data_type TEXT NOT NULL, display_name TEXT, description TEXT,
                value_column TEXT, entity_type_column TEXT, entity_id_column TEXT,
                official_schema TEXT, javascript_schema TEXT, inferred_schema TEXT,
                PRIMARY KEY (entity_type, name)
            );",
        )?;
        let positions: BTreeMap<&str, usize> = self
            .javascript_order
            .iter()
            .enumerate()
            .map(|(position, name)| (name.as_str(), position))
            .collect();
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
                "INSERT INTO _fake_sg_entities (name, official_schema, javascript_schema, inferred_schema, javascript_position) VALUES (?1, ?2, ?3, ?4, ?5)",
                params![name, entity.official_schema.as_ref().map(Value::to_string), entity.javascript_schema.as_ref().map(Value::to_string), entity.inferred_schema.as_ref().map(Value::to_string), positions.get(name.as_str()).map(|position| *position as i64)],
            )?;
            // Row order records the source's field order for `load`.
            for field_name in self.ordered_fields(name) {
                let field = &entity.fields[field_name];
                let (value_column, entity_type_column, entity_id_column) =
                    field.storage.to_columns();
                transaction.execute(
                    "INSERT INTO _fake_sg_display_columns (entity_type, name, display_column_id, data_type, display_name, description, value_column, entity_type_column, entity_id_column, official_schema, javascript_schema, inferred_schema) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
                    params![name, field_name, field.display_column_id, field.data_type.as_str(), field.display_name, field.description, value_column, entity_type_column, entity_id_column, field.official_schema().map(Value::to_string), field.javascript_schema().map(Value::to_string), field.inferred_schema().map(Value::to_string)],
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
        let mut javascript_order = Vec::new();
        let mut field_order: BTreeMap<String, Vec<String>> = BTreeMap::new();
        {
            let mut statement = transaction.prepare("SELECT name, official_schema, javascript_schema, inferred_schema, javascript_position FROM _fake_sg_entities ORDER BY javascript_position, name")?;
            let rows = statement.query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, Option<String>>(3)?,
                    row.get::<_, Option<i64>>(4)?,
                ))
            })?;
            for row in rows {
                let (name, official, javascript, inferred, position) = row?;
                if position.is_some() {
                    javascript_order.push(name.clone());
                }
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
                "SELECT entity_type, name, display_column_id, data_type, display_name, description, value_column, entity_type_column, entity_id_column, official_schema, javascript_schema, inferred_schema FROM _fake_sg_display_columns ORDER BY rowid",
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
                    storage: FieldStorage::from_columns(
                        &field_name,
                        row.get(6)?,
                        row.get(7)?,
                        row.get(8)?,
                    )?,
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
                field_order.entry(entity_name).or_default().push(field_name);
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
        Ok(Self {
            entities,
            javascript_order,
            field_order,
        })
    }
}
