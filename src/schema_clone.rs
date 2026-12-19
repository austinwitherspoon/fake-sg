//! Copy Shotgun schema metadata and records into a new SQLite database.
//!
//! The official API supplies field definitions; the web application's schema
//! supplements them with hidden fields and relationship metadata.

use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet},
    error::Error,
    fmt, io,
    path::Path,
    time::Duration,
};

use chrono::{Datelike, Days, NaiveDate};
use reqwest::{Url, blocking::Client, header::COOKIE, redirect::Policy};
use serde_json::{Map, Value, json};

use crate::{
    credentials::AccountPasswords,
    permissions,
    preferences::SitePreferences,
    schema::{self, Entity, Field, FieldStorage, FieldType, Metadata, Schema},
};

pub(crate) mod connections;
mod files;
pub(crate) mod records;

/// Credentials for either of the authentication methods supported by Shotgun.
pub enum Credentials {
    Script {
        name: String,
        key: String,
        sudo_as_login: Option<String>,
    },
    User {
        login: String,
        password: String,
        sudo_as_login: Option<String>,
    },
}

impl Credentials {
    /// Return the optional `sudo_as_login` target for these credentials.
    fn sudo_as_login(&self) -> Option<&str> {
        match self {
            Self::Script { sudo_as_login, .. } | Self::User { sudo_as_login, .. } => {
                sudo_as_login.as_deref()
            }
        }
    }
}

/// Select one complete credential pair and reject empty, incomplete, or mixed pairs.
pub fn credentials(
    script_name: Option<String>,
    api_key: Option<String>,
    login: Option<String>,
    password: Option<String>,
    sudo_as_login: Option<String>,
) -> Result<Credentials, &'static str> {
    if sudo_as_login.as_deref() == Some("") {
        return Err("sudo_as_login must not be empty");
    }
    match (script_name, api_key, login, password) {
        (Some(name), Some(key), None, None) if !name.is_empty() && !key.is_empty() => {
            Ok(Credentials::Script {
                name,
                key,
                sudo_as_login,
            })
        }
        (None, None, Some(login), Some(password)) if !login.is_empty() && !password.is_empty() => {
            Ok(Credentials::User {
                login,
                password,
                sudo_as_login,
            })
        }
        _ => Err("provide either a script name and API key or a login and password"),
    }
}

/// Entity types excluded from default `--all-data` / `all_data=True` clones
/// unless explicitly requested via `--entity-type` / `entity_types` or
/// `--all-data-for-real` / `all_data_for_real=True`.
pub const DEFAULT_EXCLUDED_ENTITY_TYPES: &[&str] =
    &["EventLogEntry", "Page", "PageHit", "PageSetting"];

/// Maximum number of records requested per paginated `read` call during cloning.
const CLONE_READ_PAGE_SIZE: u64 = 5000;

/// Select whether to clone no records, all records, or records of specific entity types.
pub enum DataSelection {
    SchemaOnly,
    /// Copy all API-visible entity types except [`DEFAULT_EXCLUDED_ENTITY_TYPES`]
    /// and any additional `skipped` entity types.
    All {
        /// Additional entity types to skip alongside [`DEFAULT_EXCLUDED_ENTITY_TYPES`].
        skipped: BTreeSet<String>,
    },
    /// Copy all API-visible entity types including [`DEFAULT_EXCLUDED_ENTITY_TYPES`].
    AllIncludingExcluded,
    Entities(BTreeSet<String>),
}

impl DataSelection {
    /// Validate optional data-selection arguments before contacting the source site.
    pub fn from_options(
        all_data: bool,
        all_data_for_real: bool,
        entities: Option<Vec<String>>,
        skip_entities: Option<Vec<String>>,
    ) -> Result<Self, &'static str> {
        match (all_data, all_data_for_real, entities, skip_entities) {
            (true, true, _, _) => Err("all_data and all_data_for_real cannot be combined"),
            (true, false, Some(_), _) => Err("all_data and entity_types cannot be combined"),
            (false, true, Some(_), _) => {
                Err("all_data_for_real and entity_types cannot be combined")
            }
            (false, true, None, Some(_)) => {
                Err("all_data_for_real and skip_entity_types cannot be combined")
            }
            (false, false, _, Some(_)) => Err("skip_entity_types can only be used with all_data"),
            (true, false, None, None) => Ok(Self::All {
                skipped: BTreeSet::new(),
            }),
            (true, false, None, Some(skipped))
                if !skipped.is_empty() && skipped.iter().all(|e| !e.is_empty()) =>
            {
                Ok(Self::All {
                    skipped: skipped.into_iter().collect(),
                })
            }
            (true, false, None, Some(_)) => {
                Err("skip_entity_types must contain at least one nonempty entity type")
            }
            (false, true, None, None) => Ok(Self::AllIncludingExcluded),
            (false, false, None, None) => Ok(Self::SchemaOnly),
            (false, false, Some(entities), None)
                if !entities.is_empty() && entities.iter().all(|e| !e.is_empty()) =>
            {
                Ok(Self::Entities(entities.into_iter().collect()))
            }
            (false, false, Some(_), None) => {
                Err("entity_types must contain at least one nonempty entity type")
            }
        }
    }
}

/// Clone only the schema into a new file, returning warnings for unsupported fields.
///
/// The destination must not already exist. Network, authentication, schema,
/// and database errors are returned without leaving a partial destination file.
pub fn clone_schema(
    server: &str,
    output: &Path,
    credentials: &Credentials,
) -> Result<Vec<String>, Box<dyn Error + Send + Sync>> {
    clone_schema_with_data(
        server,
        output,
        credentials,
        &DataSelection::SchemaOnly,
        &AccountPasswords::default(),
    )
}

/// Clone schema and the requested records into a new file without publishing partial output.
///
/// Real passwords and script keys can't be read from the source, so copied
/// accounts have none and can't log in to a server with authentication on.
/// `account_passwords` stores salted hashes of replacement passwords for named
/// or all copied `HumanUser` and `ApiUser` records; unmatched names are warnings.
pub fn clone_schema_with_data(
    server: &str,
    output: &Path,
    credentials: &Credentials,
    selection: &DataSelection,
    account_passwords: &AccountPasswords,
) -> schema::Result<Vec<String>> {
    clone_schema_with_files(
        server,
        output,
        credentials,
        selection,
        false,
        account_passwords,
        false,
        None,
    )
}

/// Progress update emitted while cloning a Shotgun site.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CloneProgress {
    /// Reading a portion of the site schema or metadata from the source server.
    ReadingSchema {
        /// Plain-English description of the schema or metadata step being read.
        stage: &'static str,
    },
    /// Writing the schema tables and metadata to the SQLite database.
    WritingSchema {
        /// Total number of entity tables defined in the schema.
        table_count: usize,
    },
    /// Starting to copy records for an entity table.
    CopyingTable {
        /// Name of the entity type being copied.
        entity_type: String,
        /// 1-based index of this table among the tables being copied.
        table_index: usize,
        /// Total number of entity tables being copied.
        total_tables: usize,
    },
    /// Finished copying records for an entity table.
    CopiedTable {
        /// Name of the entity type that was copied.
        entity_type: String,
        /// Number of active rows copied for this entity type.
        active_rows: usize,
        /// Number of retired rows copied for this entity type.
        retired_rows: usize,
        /// 1-based index of this table among the tables being copied.
        table_index: usize,
        /// Total number of entity tables being copied.
        total_tables: usize,
    },
    /// Finished copying all requested entity tables.
    FinishedTables {
        /// Total number of entity tables copied.
        total_tables: usize,
    },
    /// Issuing an individual Shotgun `read` (`sg.find`) API call.
    FindCall {
        /// Entity type being queried.
        entity_type: String,
        /// Number of filter conditions in the query.
        filter_count: usize,
        /// Whether the query requests retired records instead of active records.
        retired_only: bool,
        /// 1-based page number requested.
        page: u64,
        /// Number of fields requested.
        field_count: usize,
        /// Name of the single requested field when isolating a field-level read fault.
        single_field: Option<String>,
    },
    /// Performing a post-table cloning step (such as retirement times, files, or passwords).
    Status {
        /// Plain-English status message for the current step.
        message: &'static str,
    },
    /// Non-fatal warning encountered while cloning (such as a permission denial).
    Warning {
        /// Plain-English warning message.
        message: String,
    },
    /// Row-specific warning emitted during fault recovery.
    ///
    /// This is intended for verbose progress output so users can inspect each
    /// affected row while still receiving aggregate warnings in all modes.
    RowWarning {
        /// Plain-English row warning message.
        message: String,
    },
}

/// Return whether an error is a Shotgun API permission denial on `read`.
pub(crate) fn is_permission_fault(error: &(dyn Error + Send + Sync + 'static)) -> bool {
    error.downcast_ref::<ApiFault>().is_some_and(|fault| {
        fault.code == Some(104)
            && (fault.message.starts_with("API read() CRUD ERROR #1:")
                || fault.message.contains("can not be accessed by this user")
                || fault.message.contains("PermissionRule"))
    })
}

/// Clone schema and records, optionally downloading their file fields.
///
/// Active records are copied by default; set `include_retired` to `true` to
/// also copy retired records. SQLite storage keeps files up to 64 MiB. A
/// storage directory removes that limit and must be new or empty so cloned
/// bytes cannot overwrite other files.
#[allow(clippy::too_many_arguments)]
pub fn clone_schema_with_files(
    server: &str,
    output: &Path,
    credentials: &Credentials,
    selection: &DataSelection,
    include_retired: bool,
    account_passwords: &AccountPasswords,
    download_files: bool,
    file_storage: Option<&Path>,
) -> schema::Result<Vec<String>> {
    clone_schema_with_progress(
        server,
        output,
        credentials,
        selection,
        include_retired,
        account_passwords,
        download_files,
        file_storage,
        None,
    )
}

/// Clone schema and records while reporting progress updates to an optional observer.
///
/// Behaves identically to [`clone_schema_with_files`], invoking `progress` as
/// schema metadata is read, the database schema is written, entity tables are
/// copied, and individual `read` (`sg.find`) API calls are issued.
#[allow(clippy::too_many_arguments)]
pub fn clone_schema_with_progress(
    server: &str,
    output: &Path,
    credentials: &Credentials,
    selection: &DataSelection,
    include_retired: bool,
    account_passwords: &AccountPasswords,
    download_files: bool,
    file_storage: Option<&Path>,
    progress: Option<&mut dyn FnMut(CloneProgress)>,
) -> schema::Result<Vec<String>> {
    if output.exists() {
        return Err(
            io::Error::new(io::ErrorKind::AlreadyExists, "output file already exists").into(),
        );
    }
    if file_storage.is_some() && !download_files {
        return Err(io::Error::other("file_storage requires download_files").into());
    }
    let file_storage = if let Some(path) = file_storage {
        if path.exists() {
            if !path.is_dir() {
                return Err(io::Error::other("file storage path is not a directory").into());
            }
            if std::fs::read_dir(path)?.next().is_some() {
                return Err(io::Error::other("clone file storage directory must be empty").into());
            }
        }
        Some(crate::file_storage::FileStorage::directory(path)?)
    } else if download_files {
        Some(crate::file_storage::FileStorage::default())
    } else {
        None
    };
    let source = Source::with_progress(server, credentials, progress)?;
    source.report(CloneProgress::ReadingSchema { stage: "schema" });
    let (schema, mut warnings) = source.fetch_schema()?;
    source.report(CloneProgress::ReadingSchema {
        stage: "REST metadata",
    });
    let rest_metadata = source.fetch_rest_metadata(&mut warnings);
    source.report(CloneProgress::ReadingSchema {
        stage: "site preferences",
    });
    let site_preferences = source.fetch_preferences(&mut warnings);
    let permission_data = if schema.entities.contains_key("PermissionRuleSet") {
        source.report(CloneProgress::ReadingSchema {
            stage: "permissions",
        });
        source.fetch_permissions(&mut warnings)
    } else {
        None
    };
    let permission_fields = permission_data
        .as_ref()
        .and_then(|data| source.fetch_permission_fields(data, &mut warnings));
    let rest_source_origin = source.base.origin().ascii_serialization();
    let hours_per_day = if schema.entities.get("Task").is_some_and(|entity| {
        ["start_date", "due_date", "duration"]
            .iter()
            .all(|name| entity.fields.contains_key(*name))
    }) {
        if let Some(hours) = site_preferences
            .as_ref()
            .and_then(SitePreferences::hours_per_day)
        {
            Some(hours)
        } else {
            let preferences = source.rpc(
                "preferences_read",
                Some(&json!({"prefs": ["hours_per_day"]})),
            )?;
            Some(
                preferences
                    .get("hours_per_day")
                    .and_then(Value::as_f64)
                    .filter(|hours| hours.is_finite() && *hours > 0.0)
                    .ok_or_else(|| {
                        io::Error::other("preferences_read returned invalid hours_per_day")
                    })?,
            )
        }
    } else {
        None
    };
    let global_workday_rules = if hours_per_day.is_some()
        && schema
            .entities
            .get("WorkDayRule")
            .is_some_and(|entity| entity.official_schema.is_some())
    {
        source.report(CloneProgress::ReadingSchema {
            stage: "workday rules",
        });
        match source.global_workday_rules() {
            Ok(rules) => Some(rules),
            Err(error) if is_permission_fault(error.as_ref()) => {
                let message = format!(
                    "WorkDayRule could not be read due to permissions ({error}); site-wide workday rules were skipped"
                );
                source.report(CloneProgress::Warning {
                    message: message.clone(),
                });
                warnings.push(message);
                None
            }
            Err(error) => return Err(error),
        }
    } else {
        None
    };
    let store_preferences = |database: &rusqlite::Transaction<'_>| -> schema::Result<()> {
        database.execute_batch(
            "CREATE TABLE _fake_sg_rest_metadata (
                path TEXT PRIMARY KEY,
                content_type TEXT NOT NULL,
                body TEXT NOT NULL,
                source_origin TEXT NOT NULL
            )",
        )?;
        for (path, content_type, body) in &rest_metadata {
            database.execute(
                "INSERT INTO _fake_sg_rest_metadata (path, content_type, body, source_origin) \
                 VALUES (?1, ?2, ?3, ?4)",
                rusqlite::params![path, content_type, body, rest_source_origin],
            )?;
        }
        if let Some(data) = &permission_data {
            permissions::store(database, data)?;
        }
        if let Some(data) = &permission_fields {
            permissions::store_fields(database, data)?;
        }
        if let Some(prefs) = &site_preferences {
            prefs.write_to_transaction(database)?;
        }
        if let Some(hours) = hours_per_day {
            database.execute_batch(
                "CREATE TABLE _fake_sg_site_preferences (name TEXT PRIMARY KEY, value REAL NOT NULL)",
            )?;
            database.execute(
                "INSERT INTO _fake_sg_site_preferences (name, value) VALUES ('hours_per_day', ?1)",
                [hours],
            )?;
        }
        if let Some(rules) = &global_workday_rules {
            database.execute_batch(
                "CREATE TABLE _fake_sg_global_workday_rules (
                    day_of_week INTEGER NOT NULL, working INTEGER NOT NULL,
                    start_date TEXT, end_date TEXT, precedence INTEGER NOT NULL,
                    description TEXT
                )",
            )?;
            for rule in rules {
                database.execute(
                    "INSERT INTO _fake_sg_global_workday_rules VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                    rusqlite::params![rule.0, rule.1, rule.2, rule.3, rule.4, rule.5],
                )?;
            }
        }
        Ok(())
    };
    let always_copied = always_copied_types(&schema, permission_data.is_some());
    match selection {
        DataSelection::SchemaOnly => {
            if !account_passwords.is_empty() {
                warnings
                    .push("account passwords were ignored because no records were copied".into());
            }
            source.report(CloneProgress::WritingSchema {
                table_count: schema.entities.len(),
            });
            schema.write_with(output, |database| {
                store_preferences(database)?;
                if !always_copied.is_empty() {
                    let no_exclusions = BTreeSet::new();
                    records::copy(
                        &source,
                        &schema,
                        database,
                        &mut warnings,
                        Some(&always_copied),
                        &no_exclusions,
                        include_retired,
                    )
                } else {
                    records::initialize_empty(&schema, database)
                }
            })?
        }
        DataSelection::All { .. } | DataSelection::AllIncludingExcluded => {
            let excluded = match selection {
                DataSelection::All { skipped } => {
                    let mut excluded: BTreeSet<String> = DEFAULT_EXCLUDED_ENTITY_TYPES
                        .iter()
                        .map(|name| (*name).to_owned())
                        .collect();
                    excluded.extend(skipped.iter().cloned());
                    excluded
                }
                DataSelection::AllIncludingExcluded => BTreeSet::new(),
                _ => unreachable!(),
            };
            source.report(CloneProgress::WritingSchema {
                table_count: schema.entities.len(),
            });
            schema.write_with(output, |database| {
                store_preferences(database)?;
                records::copy(
                    &source,
                    &schema,
                    database,
                    &mut warnings,
                    None,
                    &excluded,
                    include_retired,
                )?;
                if let Some(storage) = &file_storage {
                    source.report(CloneProgress::Status {
                        message: "Downloading files...",
                    });
                    warnings.extend(files::download(&source, &schema, database, storage)?);
                }
                if !account_passwords.is_empty() {
                    source.report(CloneProgress::Status {
                        message: "Applying account passwords...",
                    });
                }
                warnings.extend(account_passwords.apply(&schema, database)?);
                Ok(())
            })?
        }
        DataSelection::Entities(entities) => {
            if entities.is_empty() || entities.iter().any(|name| name.is_empty()) {
                return Err(io::Error::other("entity types must not be empty").into());
            }
            for name in entities {
                if !schema
                    .entities
                    .get(name)
                    .is_some_and(|entity| entity.official_schema.is_some())
                {
                    return Err(io::Error::other(format!(
                        "entity type {name:?} is not available through the official API"
                    ))
                    .into());
                }
            }
            let mut entities_to_copy = entities.clone();
            entities_to_copy.extend(always_copied.iter().cloned());
            source.report(CloneProgress::WritingSchema {
                table_count: schema.entities.len(),
            });
            schema.write_with(output, |database| {
                store_preferences(database)?;
                let no_exclusions = BTreeSet::new();
                records::copy(
                    &source,
                    &schema,
                    database,
                    &mut warnings,
                    Some(&entities_to_copy),
                    &no_exclusions,
                    include_retired,
                )?;
                if let Some(storage) = &file_storage {
                    source.report(CloneProgress::Status {
                        message: "Downloading files...",
                    });
                    warnings.extend(files::download(&source, &schema, database, storage)?);
                }
                if !account_passwords.is_empty() {
                    source.report(CloneProgress::Status {
                        message: "Applying account passwords...",
                    });
                }
                warnings.extend(account_passwords.apply(&schema, database)?);
                Ok(())
            })?;
        }
    }
    Ok(warnings)
}

/// Return the entity types schema-only and selected-type clones copy anyway.
///
/// `Status` records give status fields their names and colors. When the
/// permission catalogs were cloned, `PermissionRuleSet` records are copied too
/// so copied users' and scripts' `permission_rule_set` links survive instead of
/// being cleared as links to uncopied records. Only types the official API
/// exposes are included.
fn always_copied_types(schema: &Schema, permissions_cloned: bool) -> BTreeSet<String> {
    let mut types = vec!["Status"];
    if permissions_cloned {
        types.push("PermissionRuleSet");
    }
    types
        .into_iter()
        .filter(|name| {
            schema
                .entities
                .get(*name)
                .is_some_and(|entity| entity.official_schema.is_some())
        })
        .map(str::to_owned)
        .collect()
}

/// Fetch and infer the complete schema in memory without creating a database.
///
/// Return the schema and warnings; authentication, transport, and malformed
/// schema failures are reported without exposing supplied credentials.
pub fn fetch_schema(
    server: &str,
    credentials: &Credentials,
) -> schema::Result<(Schema, Vec<String>)> {
    Source::new(server, credentials)?.fetch_schema()
}

/// Authenticated HTTP client used only for cloning a Shotgun site.
struct Source<'a> {
    client: Client,
    base: Url,
    api_url: Url,
    auth: Value,
    progress: RefCell<Option<&'a mut dyn FnMut(CloneProgress)>>,
}

/// Calendar information needed to evaluate a single global workday rule.
type GlobalWorkdayRule = (
    i64,
    bool,
    Option<String>,
    Option<String>,
    i64,
    Option<String>,
);

/// Choose an applicable date for a recurring exception, if its range contains one.
fn recurring_exception_date(rule: &GlobalWorkdayRule) -> schema::Result<Option<String>> {
    if rule.4 != 1 || matches!((&rule.2, &rule.3), (Some(start), Some(end)) if start == end) {
        return Ok(None);
    }
    let parse = |value: &Option<String>| -> schema::Result<Option<NaiveDate>> {
        value
            .as_ref()
            .map(|date| {
                NaiveDate::parse_from_str(date, "%Y-%m-%d")
                    .map_err(|_| io::Error::other("WorkDayRule has invalid date").into())
            })
            .transpose()
    };
    let start = parse(&rule.2)?;
    let end = parse(&rule.3)?;
    if start.zip(end).is_some_and(|(start, end)| start > end) {
        return Ok(None);
    }
    let anchor = NaiveDate::from_ymd_opt(2000, 1, 2)
        .ok_or_else(|| io::Error::other("Could not construct calendar probe date"))?;
    let weekday = |date: NaiveDate| i64::from(date.weekday().num_days_from_sunday());
    let date = if let Some(start) = start {
        start.checked_add_days(Days::new((rule.0 - weekday(start)).rem_euclid(7) as u64))
    } else if let Some(end) = end.filter(|end| *end < anchor) {
        end.checked_sub_days(Days::new((weekday(end) - rule.0).rem_euclid(7) as u64))
    } else {
        anchor.checked_add_days(Days::new((rule.0 - weekday(anchor)).rem_euclid(7) as u64))
    };
    Ok(date
        .filter(|date| start.is_none_or(|start| *date >= start))
        .filter(|date| end.is_none_or(|end| *date <= end))
        .map(|date| date.format("%Y-%m-%d").to_string()))
}

/// An API fault with redacted text and its machine-readable error code.
#[derive(Debug)]
struct ApiFault {
    method: String,
    code: Option<i64>,
    message: String,
}

impl fmt::Display for ApiFault {
    /// Render the server's fault without including credentials.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let code = self
            .code
            .map(|code| code.to_string())
            .unwrap_or_else(|| "unknown".into());
        write!(
            formatter,
            "{} returned a Shotgun API fault (code {code}): {}",
            self.method, self.message
        )
    }
}

impl Error for ApiFault {}

impl<'a> Source<'a> {
    /// Emit a progress update to the configured observer, if any.
    fn report(&self, event: CloneProgress) {
        if let Some(observer) = self.progress.borrow_mut().as_deref_mut() {
            observer(event);
        }
    }

    /// Report an individual Shotgun `read` RPC call as a `CloneProgress::FindCall`.
    fn report_find_call(&self, params: &Value) {
        let entity_type = params
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("unknown")
            .to_owned();
        let filter_count = params
            .get("filters")
            .and_then(|filters| filters.get("conditions"))
            .and_then(Value::as_array)
            .map_or(0, Vec::len);
        let retired_only = params
            .get("return_only")
            .and_then(Value::as_str)
            .is_some_and(|value| value == "retired");
        let page = params
            .get("paging")
            .and_then(|paging| paging.get("current_page"))
            .and_then(Value::as_u64)
            .unwrap_or(1);
        let fields = params.get("return_fields").and_then(Value::as_array);
        let field_count = fields.map_or(0, Vec::len);
        let single_field = fields
            .filter(|list| list.len() == 1)
            .and_then(|list| list[0].as_str())
            .map(str::to_owned);
        self.report(CloneProgress::FindCall {
            entity_type,
            filter_count,
            retired_only,
            page,
            field_count,
            single_field,
        });
    }

    /// Read every page of an API `read` request whose `paging` this adds.
    fn read_all(&self, request: &Value, what: &str) -> schema::Result<Vec<Value>> {
        let mut records = Vec::new();
        let mut page = 1u64;
        loop {
            let mut params = request.clone();
            params["paging"] =
                json!({"entities_per_page": CLONE_READ_PAGE_SIZE, "current_page": page});
            params["return_paging_info"] = json!(true);
            let result = self.rpc("read", Some(&params))?;
            let entities = result
                .get("entities")
                .and_then(Value::as_array)
                .ok_or_else(|| io::Error::other(format!("{what} read is missing entities")))?;
            records.extend(entities.iter().cloned());
            let paging = result.get("paging_info").ok_or_else(|| {
                io::Error::other(format!("{what} read is missing paging information"))
            })?;
            let current = paging.get("current_page").and_then(Value::as_u64);
            let count = paging.get("page_count").and_then(Value::as_u64);
            if page == 1 && count == Some(0) && current == Some(0) && entities.is_empty() {
                break;
            }
            let count = count.filter(|_| current == Some(page)).ok_or_else(|| {
                io::Error::other(format!("{what} read has invalid paging information"))
            })?;
            if page >= count {
                break;
            }
            page += 1;
        }
        Ok(records)
    }

    /// Find site-wide-looking rules whose event log shows a project or user owner.
    ///
    /// Fetch only site-wide calendar settings, including them even in schema-only clones.
    fn global_workday_rules(&self) -> schema::Result<Vec<GlobalWorkdayRule>> {
        let mut rules = Vec::new();
        let records = self.read_all(
            &json!({
                "type": "WorkDayRule",
                "return_fields": ["day_of_week", "working", "start_date", "end_date", "precedence", "description"],
                "filters": {"logical_operator": "and", "conditions": [
                    {"path": "project", "relation": "is", "values": [null]},
                    {"path": "user", "relation": "is", "values": [null]}
                ]},
                "return_only": "active"
            }),
            "WorkDayRule",
        )?;
        for rule in &records {
            let day = rule
                .get("day_of_week")
                .and_then(Value::as_i64)
                .filter(|day| (0..=6).contains(day))
                .ok_or_else(|| io::Error::other("WorkDayRule has invalid day_of_week"))?;
            let working = rule
                .get("working")
                .and_then(Value::as_bool)
                .ok_or_else(|| io::Error::other("WorkDayRule has invalid working value"))?;
            let parse_date = |name| -> schema::Result<Option<String>> {
                match rule.get(name) {
                    Some(Value::Null) => Ok(None),
                    Some(Value::String(value)) => Ok(Some(value.clone())),
                    _ => Err(io::Error::other(format!("WorkDayRule has invalid {name}")).into()),
                }
            };
            let description = match rule.get("description") {
                None | Some(Value::Null) => None,
                Some(Value::String(value)) => Some(value.clone()),
                _ => return Err(io::Error::other("WorkDayRule has invalid description").into()),
            };
            let precedence = rule
                .get("precedence")
                .and_then(Value::as_i64)
                .ok_or_else(|| io::Error::other("WorkDayRule has invalid precedence"))?;
            rules.push((
                day,
                working,
                parse_date("start_date")?,
                parse_date("end_date")?,
                precedence,
                description,
            ));
        }
        // A retired owner can read as null, making its scoped rule look site-wide.
        // Verify exception dates against the source site-wide calendar and omit
        // rules that do not match it.
        let recurring_dates = rules
            .iter()
            .map(recurring_exception_date)
            .collect::<schema::Result<Vec<_>>>()?;
        let mut dates: BTreeSet<_> = rules
            .iter()
            .filter_map(|rule| match (&rule.2, &rule.3) {
                (Some(start), Some(end)) if start == end => Some(start.clone()),
                _ => None,
            })
            .collect();
        dates.extend(recurring_dates.iter().flatten().cloned());
        let mut exceptions = BTreeMap::new();
        for date in dates {
            let result = self.rpc(
                "work_schedule_read",
                Some(&json!({"start_date": date, "end_date": date, "project": null, "user": null})),
            )?;
            let entry = result.get(&date).ok_or_else(|| {
                io::Error::other("work_schedule_read is missing a requested date")
            })?;
            let working = entry
                .get("working")
                .and_then(Value::as_bool)
                .ok_or_else(|| io::Error::other("work_schedule_read has invalid working value"))?;
            let description = match entry.get("description") {
                None => None,
                Some(Value::Null) => Some(None),
                Some(Value::String(text)) => Some(Some(text.clone())),
                _ => {
                    return Err(io::Error::other(
                        "work_schedule_read has invalid description value",
                    )
                    .into());
                }
            };
            let effective = match entry.get("reason") {
                Some(Value::String(reason)) if reason == "STUDIO_WORK_WEEK" => Some(None),
                Some(Value::String(reason)) if reason == "STUDIO_EXCEPTION" => {
                    Some(Some((working, description)))
                }
                Some(Value::Number(reason)) if reason.as_i64() == Some(0) => {
                    eprintln!(
                        "Warning: source calendar returned an unclassified rule reason; retaining ambiguous rules"
                    );
                    None
                }
                _ => {
                    return Err(io::Error::other(
                        "work_schedule_read has invalid site-wide reason",
                    )
                    .into());
                }
            };
            exceptions.insert(date, effective);
        }
        rules = rules
            .into_iter()
            .zip(recurring_dates)
            .filter_map(|(rule, recurring)| {
                let keep = match (&rule.2, &rule.3) {
                    (Some(start), Some(end)) if start == end => {
                        exceptions.get(start).is_some_and(|value| {
                            value.as_ref().is_none_or(|value| {
                                value.as_ref().is_some_and(|(working, description)| {
                                    *working == rule.1
                                        && description
                                            .as_ref()
                                            .is_none_or(|description| *description == rule.5)
                                })
                            })
                        })
                    }
                    _ => recurring
                        .as_ref()
                        .is_none_or(|date| !matches!(exceptions.get(date), Some(Some(None)))),
                };
                keep.then_some(rule)
            })
            .collect();
        Ok(rules)
    }

    /// Validate the URL and prepare a client without exposing credentials in errors.
    fn new(server: &str, credentials: &Credentials) -> schema::Result<Self> {
        Self::with_progress(server, credentials, None)
    }

    /// Validate the URL and prepare a client with an optional progress observer.
    fn with_progress(
        server: &str,
        credentials: &Credentials,
        progress: Option<&'a mut dyn FnMut(CloneProgress)>,
    ) -> schema::Result<Self> {
        let mut base = Url::parse(server).map_err(|error| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("server URL is invalid: {error}"),
            )
        })?;
        if !matches!(base.scheme(), "http" | "https")
            || base.host_str().is_none()
            || !base.username().is_empty()
            || base.password().is_some()
            || base.query().is_some()
            || base.fragment().is_some()
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "server URL must be an HTTP(S) URL without credentials, query, or fragment",
            )
            .into());
        }
        if !base.path().ends_with('/') {
            base.set_path(&format!("{}/", base.path()));
        }
        let client = Client::builder()
            .redirect(Policy::none())
            .timeout(Duration::from_secs(120))
            .build()?;
        let mut auth = match credentials {
            Credentials::Script { name, key, .. } => {
                json!({"script_name": name, "script_key": key})
            }
            Credentials::User {
                login, password, ..
            } => {
                json!({"user_login": login, "user_password": password})
            }
        };
        if let Some(sudo_as_login) = credentials.sudo_as_login()
            && let Some(object) = auth.as_object_mut()
        {
            object.insert(
                "sudo_as_login".to_owned(),
                Value::String(sudo_as_login.to_owned()),
            );
        }
        let api_url = base.join("api3/json")?;
        Ok(Self {
            client,
            base,
            api_url,
            auth,
            progress: RefCell::new(progress),
        })
    }

    /// Read both schemas and construct their unified in-memory model.
    fn fetch_schema(&self) -> schema::Result<(Schema, Vec<String>)> {
        let official = self.rpc("schema_read", None)?;
        let entities = self.rpc("schema_entity_read", None)?;
        let token_result = self.rpc("get_session_token", None)?;
        let token = token_result
            .get("session_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| io::Error::other("get_session_token did not return a session_id"))?;
        let response = self
            .client
            .get(self.base.join("page/reload_schema")?)
            .header(COOKIE, format!("_session_id={token}"))
            .send()
            .map_err(reqwest::Error::without_url)?;
        if !response.status().is_success() {
            return Err(io::Error::other(format!(
                "reload_schema failed with HTTP {}",
                response.status()
            ))
            .into());
        }
        let javascript: Value = response.json().map_err(reqwest::Error::without_url)?;
        let schema = javascript
            .get("schema")
            .ok_or_else(|| io::Error::other("reload_schema response is missing schema"))?;

        parse_schema(&official, &entities, schema)
    }

    /// Fetch public REST specifications and API metadata, warning when unavailable.
    fn fetch_rest_metadata(&self, warnings: &mut Vec<String>) -> Vec<(String, String, String)> {
        let mut documents = Vec::new();
        for path in ["spec.json", "spec.yaml", "api/v1.1/"] {
            let response = self
                .base
                .join(path)
                .map_err(|error| error.to_string())
                .and_then(|url| {
                    self.client
                        .get(url)
                        .send()
                        .map_err(reqwest::Error::without_url)
                        .map_err(|error| error.to_string())
                });
            match response {
                Ok(response) if response.status().is_success() => {
                    let content_type = response
                        .headers()
                        .get(reqwest::header::CONTENT_TYPE)
                        .and_then(|value| value.to_str().ok())
                        .unwrap_or("application/octet-stream")
                        .to_owned();
                    match response.text().map_err(reqwest::Error::without_url) {
                        Ok(body) => documents.push((path.to_owned(), content_type, body)),
                        Err(error) => warnings
                            .push(format!("REST metadata {path} could not be read: {error}")),
                    }
                }
                Ok(response) => warnings.push(format!(
                    "REST metadata {path} returned HTTP {}",
                    response.status()
                )),
                Err(error) => {
                    warnings.push(format!("REST metadata {path} request failed: {error}"))
                }
            }
        }
        documents
    }

    /// Fetch the site preferences fake-sg uses from `/preferences/get_prefs`
    /// (see `preferences::CLONED_PREFERENCES`),
    /// falling back to `preferences_read` with a warning when web preference
    /// access is unavailable (for example, non-admin credentials).
    fn fetch_preferences(&self, warnings: &mut Vec<String>) -> Option<SitePreferences> {
        let session_result = self.rpc("get_session_token", None);
        if let Ok(token_result) = session_result
            && let Some(token) = token_result
                .get("session_id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            && let Ok(url) = self.base.join("preferences/get_prefs")
            && let Ok(response) = self
                .client
                .get(url)
                .header(COOKIE, format!("_session_id={token}"))
                .send()
            && response.status().is_success()
            && let Ok(payload) = response.json::<Value>()
            && let Ok(sanitized) = SitePreferences::from_get_prefs_sanitized(&payload)
        {
            return Some(sanitized);
        }

        // Fall back to official API `preferences_read` when web preferences cannot be read.
        match self.rpc("preferences_read", Some(&json!({"prefs": []}))) {
            Ok(Value::Object(map)) => {
                warnings.push(
                    "Could not fetch full site preferences from /preferences/get_prefs; \
                     cloned only API-visible preferences via preferences_read"
                        .to_owned(),
                );
                Some(SitePreferences::from_preferences_read_fallback(&map))
            }
            _ => {
                warnings.push(
                    "Could not fetch site preferences from /preferences/get_prefs or preferences_read"
                        .to_owned(),
                );
                None
            }
        }
    }

    /// Fetch both permission-page responses, or warn when the source denies access.
    fn fetch_permissions(&self, warnings: &mut Vec<String>) -> Option<Vec<(&'static str, Value)>> {
        let result = (|| -> schema::Result<Vec<(&'static str, Value)>> {
            let token_result = self.rpc("get_session_token", None)?;
            let token = token_result
                .get("session_id")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
                .ok_or_else(|| io::Error::other("get_session_token did not return a session_id"))?;
            let mut data = Vec::new();
            for entity_type in ["HumanUser", "ApiUser"] {
                let response = self
                    .client
                    .get(self.base.join(&format!("permissions/data/{entity_type}"))?)
                    .header(COOKIE, format!("_session_id={token}"))
                    .send()
                    .map_err(reqwest::Error::without_url)?;
                if !response.status().is_success() {
                    return Err(io::Error::other(format!(
                        "permissions data returned HTTP {}",
                        response.status()
                    ))
                    .into());
                }
                let payload: Value = response.json().map_err(reqwest::Error::without_url)?;
                permissions::validate(&payload)?;
                data.push((entity_type, payload));
            }
            Ok(data)
        })();
        match result {
            Ok(data) => Some(data),
            Err(error) => {
                warnings.push(format!(
                    "Could not clone site permission data; administrator access may be required: {error}"
                ));
                None
            }
        }
    }

    /// Fetch field permission summaries for the cloned active and default roles.
    fn fetch_permission_fields(
        &self,
        catalogs: &[(&'static str, Value)],
        warnings: &mut Vec<String>,
    ) -> Option<Vec<(&'static str, Value)>> {
        let result = (|| -> schema::Result<Vec<(&'static str, Value)>> {
            let token_result = self.rpc("get_session_token", None)?;
            let token = token_result
                .get("session_id")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
                .ok_or_else(|| io::Error::other("get_session_token did not return a session_id"))?;
            let mut snapshots = Vec::new();
            for (kind, data) in catalogs {
                let roles = data
                    .get("permission_rule_sets")
                    .and_then(Value::as_object)
                    .ok_or_else(|| io::Error::other("invalid permission roles"))?;
                let defaults = data
                    .get("reset_to_default")
                    .and_then(Value::as_array)
                    .ok_or_else(|| io::Error::other("invalid default permission roles"))?;
                let role_ids = roles
                    .values()
                    .chain(defaults.iter())
                    .map(|role| -> Result<_, io::Error> {
                        let id = role
                            .get("set_id")
                            .and_then(Value::as_i64)
                            .ok_or_else(|| io::Error::other("permission role ID is missing"))?;
                        let code = role
                            .get("code")
                            .and_then(Value::as_str)
                            .ok_or_else(|| io::Error::other("permission role code is missing"))?;
                        Ok((id, code))
                    })
                    .collect::<Result<Vec<_>, _>>()?;
                if role_ids.is_empty() {
                    snapshots.push((*kind, json!({})));
                    continue;
                }
                let mut url = self.base.join(&format!("permissions/fields_data/{kind}"))?;
                {
                    let mut query = url.query_pairs_mut();
                    for (id, _) in &role_ids {
                        query.append_pair("rs_ids[]", &id.to_string());
                    }
                }
                let response = self
                    .client
                    .get(url)
                    .header(COOKIE, format!("_session_id={token}"))
                    .send()
                    .map_err(reqwest::Error::without_url)?;
                if !response.status().is_success() {
                    return Err(io::Error::other(format!(
                        "field permissions returned HTTP {}",
                        response.status()
                    ))
                    .into());
                }
                let payload: Value = response.json().map_err(reqwest::Error::without_url)?;
                if !payload.is_object()
                    || role_ids
                        .iter()
                        .any(|(_, code)| payload.get(*code).is_none())
                {
                    return Err(io::Error::other("invalid field permission data").into());
                }
                snapshots.push((*kind, payload));
            }
            Ok(snapshots)
        })();
        match result {
            Ok(data) => Some(data),
            Err(error) => {
                warnings.push(format!(
                    "Could not clone field permission summaries: {error}"
                ));
                None
            }
        }
    }

    /// Send an authenticated JSON-RPC call and report HTTP or API faults explicitly.
    fn rpc(&self, method: &str, params: Option<&Value>) -> schema::Result<Value> {
        if method == "read"
            && let Some(params) = params
        {
            self.report_find_call(params);
        }
        let mut arguments = vec![self.auth.clone()];
        if let Some(params) = params {
            arguments.push(params.clone());
        }
        let response = self
            .client
            .post(self.api_url.clone())
            .json(&json!({"method_name": method, "params": arguments}))
            .send()
            .map_err(reqwest::Error::without_url)?;
        if !response.status().is_success() {
            return Err(io::Error::other(format!(
                "{method} failed with HTTP {}",
                response.status()
            ))
            .into());
        }
        let response: Value = response.json().map_err(reqwest::Error::without_url)?;
        if response
            .get("exception")
            .is_some_and(|value| !value.is_null() && value != false)
        {
            let code = response.get("error_code").and_then(Value::as_i64);
            let mut message = response
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("no message supplied")
                .to_owned();
            if let Some(values) = self.auth.as_object() {
                for value in values
                    .values()
                    .filter_map(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    message = message.replace(value, "[redacted]");
                }
            }
            return Err(Box::new(ApiFault {
                method: method.to_owned(),
                code,
                message,
            }));
        }
        if let Some(result) = response.get("results") {
            Ok(result.clone())
        } else if (method == "get_session_token" && response.get("session_id").is_some())
            || (method == "preferences_read" && response.is_object())
        {
            Ok(response)
        } else {
            Err(io::Error::other(format!("{method} response is missing results")).into())
        }
    }
}

/// Read a JSON object or reject malformed server responses rather than dropping fields.
fn object<'a>(value: &'a Value, label: &str) -> Result<&'a Map<String, Value>, io::Error> {
    value
        .as_object()
        .ok_or_else(|| io::Error::other(format!("{label} must be an object")))
}

/// Return the official wrapped value, if one is present.
fn official_value<'a>(field: &'a Value, name: &str) -> Option<&'a Value> {
    field.get(name)?.get("value")
}

/// Find a unique physical column name even when server field names differ only by case.
fn column_name(preferred: &str, used: &mut BTreeSet<String>) -> String {
    let mut name = preferred.to_owned();
    while !used.insert(name.to_ascii_lowercase()) {
        name.push('_');
    }
    name
}

/// Identify query fields that clones still store and copy.
///
/// A Task's `time_logs_sum` has a TimeLog query, but Shotgun stores it and
/// keeps it current as TimeLogs change, and fake-sg does the same.
fn is_stored_query_field(entity_type: &str, field_name: &str) -> bool {
    entity_type == "Task" && field_name == "time_logs_sum"
}

/// Identify fields whose values are computed rather than stored.
///
/// URL template fields are filled from their record's other fields on every
/// read, so clones keep only their metadata. Image fields are never computed:
/// a thumbnail query only chooses what reads show over the stored upload.
fn is_computed(data_type: &FieldType, javascript: Option<&Value>) -> bool {
    // An image field always stores the record's own upload, even when a
    // thumbnail query (`render_method` `use_image_query`) picks what it shows.
    if matches!(data_type, FieldType::Image(_)) {
        return false;
    }
    matches!(
        data_type,
        FieldType::Summary(_)
            | FieldType::Calculated(_)
            | FieldType::PivotColumn(_)
            | FieldType::UrlTemplate(_)
    ) || javascript.is_some_and(|v| {
        v.get("query").is_some_and(|q| !q.is_null())
            || v.get("is_derived").and_then(Value::as_bool) == Some(true)
            || v.get("is_aggregate").and_then(Value::as_bool) == Some(true)
    })
}

/// Build a complete in-memory schema from both server metadata sources.
fn parse_schema(
    official: &Value,
    official_entities: &Value,
    javascript: &Value,
) -> schema::Result<(Schema, Vec<String>)> {
    let official = object(official, "schema_read result")?;
    let official_entities = object(official_entities, "schema_entity_read result")?;
    let js_entities = object(
        javascript
            .get("entity_types")
            .ok_or_else(|| io::Error::other("JavaScript schema is missing entity_types"))?,
        "JavaScript entity_types",
    )?;
    let js_fields = object(
        javascript
            .get("entity_fields")
            .ok_or_else(|| io::Error::other("JavaScript schema is missing entity_fields"))?,
        "JavaScript entity_fields",
    )?;
    if official.is_empty()
        || official_entities.is_empty()
        || js_entities.is_empty()
        || js_fields.is_empty()
    {
        return Err(io::Error::other("server returned an empty schema").into());
    }
    let all_entities: BTreeSet<&str> = official
        .keys()
        .chain(official_entities.keys())
        .chain(js_entities.keys())
        .chain(js_fields.keys())
        .map(String::as_str)
        .collect();
    let mut warnings = Vec::new();
    let mut schema = Schema::default();
    let mut table_names = BTreeSet::from([
        "_fake_sg_entities".to_owned(),
        "_fake_sg_display_columns".to_owned(),
        "_fake_sg_permission_data".to_owned(),
        "_fake_sg_permission_fields".to_owned(),
        "_fake_sg_permission_roles".to_owned(),
        "_fake_sg_permission_rules".to_owned(),
        "_fake_sg_permission_rule_types".to_owned(),
        "_fake_sg_retired_entities".to_owned(),
    ]);
    for entity in all_entities {
        if entity.is_empty()
            || entity.to_ascii_lowercase().starts_with("sqlite_")
            || !table_names.insert(entity.to_ascii_lowercase())
        {
            return Err(io::Error::other(format!(
                "entity name {entity:?} conflicts with SQLite or internal tables"
            ))
            .into());
        }
        let official_fields = match official.get(entity) {
            Some(value) => object(value, "official entity fields")?,
            None => &Map::new(),
        };
        let js_entity_fields = match js_fields.get(entity) {
            Some(value) => object(value, "JavaScript entity fields")?,
            None => &Map::new(),
        };
        let mut entity_schema = Entity {
            official_schema: official_entities.get(entity).cloned(),
            javascript_schema: js_entities.get(entity).cloned(),
            ..Entity::default()
        };
        let names: BTreeSet<&str> = official_fields
            .keys()
            .chain(js_entity_fields.keys())
            .map(String::as_str)
            .collect();
        let mut used = BTreeSet::from(["id".to_owned()]);
        let mut parsed_fields = Vec::with_capacity(names.len());
        for name in names {
            let api = official_fields.get(name);
            let js = js_entity_fields.get(name);
            if let Some(value) = api {
                object(value, "official field")?;
            }
            if let Some(value) = js {
                object(value, "JavaScript field")?;
            }
            let data_type = api
                .and_then(|v| official_value(v, "data_type"))
                .and_then(Value::as_str)
                .or_else(|| js.and_then(|v| v.get("data_type")).and_then(Value::as_str))
                .ok_or_else(|| {
                    io::Error::other(format!("field {entity}.{name} has no data type"))
                })?;
            // Store whether anyone could edit the field, not whether the
            // cloning user's role lets them; schema reads apply each caller's role.
            let mut api = api.cloned();
            if let Some(official) = &mut api {
                let source = official.pointer("/editable/value").and_then(Value::as_bool);
                let editable = schema::inherently_editable(entity, name, data_type, js, source);
                schema::set_editable(official, editable);
            }
            let api = api.as_ref();
            let field_type =
                FieldType::new(data_type, Metadata::new(api.cloned(), js.cloned(), None))?;
            let computed = is_computed(&field_type, js) && !is_stored_query_field(entity, name);
            let storage = if name.eq_ignore_ascii_case("id") {
                FieldStorage::Scalar("id".to_owned())
            } else if computed {
                FieldStorage::None
            } else {
                match &field_type {
                    FieldType::Entity(_) | FieldType::MultiEntity(_) => FieldStorage::None,
                    _ => {
                        if schema::scalar_type(&field_type).is_none() {
                            let label = if matches!(field_type, FieldType::Unknown(_)) {
                                "unknown"
                            } else {
                                "unsupported"
                            };
                            warnings.push(format!(
                                "{entity}.{name} has {label} type {data_type}; stored as TEXT"
                            ));
                        }
                        FieldStorage::Scalar(column_name(name, &mut used))
                    }
                }
            };
            let display_name = api
                .and_then(|v| official_value(v, "name"))
                .and_then(Value::as_str)
                .or_else(|| {
                    js.and_then(|v| v.get("display_name"))
                        .and_then(Value::as_str)
                });
            let description = api
                .and_then(|v| official_value(v, "description"))
                .and_then(Value::as_str)
                .or_else(|| {
                    js.and_then(|v| v.get("description"))
                        .and_then(Value::as_str)
                });
            parsed_fields.push((
                name,
                computed,
                Field {
                    display_column_id: js.and_then(|v| v.get("id")).and_then(Value::as_i64),
                    data_type: field_type,
                    display_name: display_name.map(str::to_owned),
                    description: description.map(str::to_owned),
                    storage,
                },
            ));
        }
        // Assign suffixed entity-reference columns after reserving all scalar columns.
        for (name, computed, mut field) in parsed_fields {
            if !name.eq_ignore_ascii_case("id")
                && !computed
                && matches!(field.data_type, FieldType::Entity(_))
            {
                let type_column = column_name(&format!("{name}__type"), &mut used);
                let id_column = column_name(&format!("{name}__id"), &mut used);
                field.storage = FieldStorage::EntityRef {
                    type_column,
                    id_column,
                };
            }
            entity_schema.fields.insert(name.to_owned(), field);
        }
        // Record the source's field order: official fields as listed, then JavaScript-only ones.
        let mut source_order: Vec<String> = official_fields.keys().cloned().collect();
        source_order.extend(
            js_entity_fields
                .keys()
                .filter(|name| !official_fields.contains_key(*name))
                .cloned(),
        );
        schema.field_order.insert(entity.to_owned(), source_order);
        schema.entities.insert(entity.to_owned(), entity_schema);
    }
    schema.javascript_order = js_entities.keys().cloned().collect();
    connections::create_hidden_connections(&mut schema, &mut warnings, None)?;
    connections::route_exposed_connections(&mut schema)?;
    // Complete each order with inferred fields so it matches what a reload reads back.
    schema.field_order = schema
        .entities
        .iter()
        .filter(|(_, entity)| !entity.fields.is_empty())
        .map(|(name, _)| {
            let order = schema
                .ordered_fields(name)
                .into_iter()
                .map(str::to_owned)
                .collect();
            (name.clone(), order)
        })
        .collect();
    Ok((schema, warnings))
}

#[cfg(test)]
mod tests {
    //! Verify that the clone's in-memory schema survives SQLite round trips.

    use super::*;
    use rusqlite::Connection;
    use std::collections::HashSet;

    /// Build a small schema with raw metadata, inferred links, and computed fields.
    fn sample_schema() -> Schema {
        let official = json!({
            "Project": {
                "id": {"data_type": {"value": "number"}},
                "name": {"data_type": {"value": "text"}, "description": {"value": "Example"}},
                "members": {"data_type": {"value": "multi_entity"}},
                "owner": {"data_type": {"value": "entity"}},
                "summary": {"data_type": {"value": "summary"}}
            }
        });
        let entities = json!({"Project": {"name": {"value": "Project"}}});
        let javascript = json!({
            "entity_types": {"Project": {"name": "Project"}, "Hidden": {"name": "Hidden"}},
            "entity_fields": {
                "Project": {
                    "members": {"id": 8, "data_type": "multi_entity", "allowed_entity_types": ["Hidden"], "custom": {"nested": [null, true, 1.5]}},
                    "owner": {"id": 9, "data_type": "entity", "allowed_entity_types": ["Hidden"]}
                },
                "Hidden": {}
            }
        });
        let (schema, warnings) = parse_schema(&official, &entities, &javascript).unwrap();
        // Computed fields are expected to have no column, so they are not warned about.
        assert!(!warnings.iter().any(|warning| warning.contains("summary")));
        schema
    }

    /// Compare the pre-write model with a freshly loaded model, including inferred metadata.
    #[test]
    fn schema_round_trips_through_sqlite() {
        let schema = sample_schema();
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("schema.sqlite");
        let before = format!("{schema:#?}");
        schema.write(&path).unwrap();
        let loaded = Schema::load(&path).unwrap();
        assert_eq!(schema, loaded);
        assert_eq!(before, format!("{loaded:#?}"));
        // The source's JavaScript entity order survives, not the alphabetical one.
        assert_eq!(loaded.javascript_order, ["Project", "Hidden"]);
        assert!(
            loaded
                .entities
                .keys()
                .any(|name| name.starts_with("FakeSg_Project_members_"))
        );
    }

    /// Clones store whether anyone could edit a field, not the cloning user's permission.
    ///
    /// A read-only cloning user sees `editable: false` everywhere; only
    /// read-only, create-only, computed, and listed fields stay read only.
    #[test]
    fn clones_store_caller_independent_editability() {
        let locked = json!({"editable": false, "value": false});
        let official = json!({
            "Shot": {
                "code": {"data_type": {"value": "text"}, "editable": locked},
                "id": {"data_type": {"value": "number"}, "editable": locked},
                "created_at": {"data_type": {"value": "date_time"}, "editable": locked},
                "open_notes_count": {"data_type": {"value": "summary"}, "editable": locked},
                "smart_cut_in": {"data_type": {"value": "number"}, "editable": locked},
                "smart_working_duration": {"data_type": {"value": "number"}, "editable": locked}
            }
        });
        let entities = json!({"Shot": {"name": {"value": "Shot"}}});
        let javascript = json!({
            "entity_types": {"Shot": {"name": "Shot"}},
            "entity_fields": {"Shot": {
                "code": {"data_type": "text"},
                "id": {"data_type": "number", "read_only": true},
                "created_at": {"data_type": "date_time", "create_only": true},
                "open_notes_count": {"data_type": "summary"}
            }}
        });
        let (schema, _) = parse_schema(&official, &entities, &javascript).unwrap();
        let editable = |name: &str| {
            schema.entities["Shot"].fields[name]
                .official_schema()
                .unwrap()
                .pointer("/editable/value")
                .cloned()
        };
        assert_eq!(editable("code"), Some(json!(true)));
        assert_eq!(editable("smart_cut_in"), Some(json!(true)));
        for name in [
            "id",
            "created_at",
            "open_notes_count",
            "smart_working_duration",
        ] {
            assert_eq!(editable(name), Some(json!(false)), "{name}");
        }
    }

    /// Store image fields whose thumbnail comes from a query.
    ///
    /// Shot thumbnails default to a saved Version query, but uploads still
    /// land in the Shot's own column, so the field needs storage.
    #[test]
    fn query_thumbnails_keep_stored_uploads() {
        let official = json!({
            "Shot": {
                "id": {"data_type": {"value": "number"}},
                "image": {"data_type": {"value": "image"}, "properties": {
                    "render_method": {"value": "use_image_query"},
                }}
            }
        });
        let entities = json!({"Shot": {"name": {"value": "Shot"}}});
        let javascript = json!({
            "entity_types": {"Shot": {"name": "Shot"}},
            "entity_fields": {"Shot": {
                "id": {"data_type": "number"},
                "image": {
                    "data_type": "image",
                    "render_method": "use_image_query",
                    "query": {"entity_type": "Version", "filters": {
                        "logical_operator": "and", "conditions": [],
                    }},
                }
            }}
        });
        let (schema, _) = parse_schema(&official, &entities, &javascript).unwrap();
        assert_eq!(
            schema.entities["Shot"].fields["image"]
                .storage
                .scalar_column(),
            Some("image")
        );
    }

    /// Keep every source's JSON unchanged while exposing type-specific metadata.
    #[test]
    fn typed_metadata_preserves_source_json_across_sqlite_round_trips() {
        let mut official_fields = json!({
            "id": {"data_type": {"value": "number"}, "properties": {"default_value": {"value": 7, "editable": false}}},
            "choices": {
                "data_type": {"value": "list"},
                "properties": {
                    "valid_values": {"value": ["one", "two"], "editable": true, "extra": null},
                    "default_value": {"value": "one"}
                },
                "unknown": {"nested": [true, null, {"value": 1.25}]}
            },
            "status": {
                "data_type": {"value": "status_list"},
                "properties": {
                    "valid_values": {"value": ["ip", "fin"]},
                    "display_values": {"value": {"ip": "In progress", "fin": "Finished"}},
                    "hidden_values": {"value": ["fin"]},
                    "default_value": {"value": "ip"}
                }
            },
            "owners": {
                "data_type": {"value": "multi_entity"},
                "properties": {"valid_types": {"value": ["User", "Group"]}}
            },
            "formula": {
                "data_type": {"value": "calculated"},
                "properties": {
                    "calculated_function": {"value": "YEAR({created_at})"},
                    "renderer": {"value": "text"}
                }
            },
            "total": {
                "data_type": {"value": "summary"},
                "properties": {"summary_field": {"value": "amount"}, "query": {"value": {"filters": [1, null]}}}
            },
            "future": {"data_type": {"value": "future_type"}, "custom": [null, {"x": "y"}]}
        });
        official_fields["choices"]["precise"] = serde_json::from_str(
            r#"{"large":123456789012345678901234567890,"decimal":1.2345678901234567890123456789}"#,
        )
        .unwrap();
        let js_fields = json!({
            "choices": {"data_type": "list", "values": ["other"], "unknown": [3, null]},
            "owners": {"data_type": "multi_entity", "allowed_entity_types": ["User"]},
            "formula": {"data_type": "calculated", "calculated_function": "OTHER()", "renderer": "number"},
            "total": {"data_type": "summary", "query": {"filters": ["different"]}},
            "pivot": {"data_type": "pivot_column", "query": {"entity_type": "Task", "sorts": []}},
            "future": {"data_type": "future_type", "extension": {"x": null}}
        });
        let official = json!({"Example": official_fields});
        let entities = json!({"Example": {"name": {"value": "Example"}, "extra": [null]}});
        let javascript = json!({
            "entity_types": {"Example": {"name": "Example", "custom": {"x": true}}},
            "entity_fields": {"Example": js_fields}
        });
        let (schema, _) = parse_schema(&official, &entities, &javascript).unwrap();
        let fields = &schema.entities["Example"].fields;

        let FieldType::Number(number) = &fields["id"].data_type else {
            panic!("expected number")
        };
        assert_eq!(number.default_value().unwrap(), Some(7));
        let FieldType::List(list) = &fields["choices"].data_type else {
            panic!("expected list")
        };
        assert_eq!(list.valid_values().unwrap().unwrap(), ["one", "two"]);
        assert_eq!(list.javascript_values().unwrap().unwrap(), ["other"]);
        assert_eq!(list.default_value().unwrap(), Some("one"));
        let FieldType::StatusList(status) = &fields["status"].data_type else {
            panic!("expected status")
        };
        assert_eq!(status.hidden_values().unwrap().unwrap(), ["fin"]);
        assert_eq!(
            status.display_values().unwrap().unwrap()["ip"],
            "In progress"
        );
        let FieldType::MultiEntity(owners) = &fields["owners"].data_type else {
            panic!("expected multi-entity")
        };
        assert_eq!(owners.valid_types().unwrap().unwrap(), ["User", "Group"]);
        assert_eq!(owners.allowed_types().unwrap().unwrap(), ["User"]);
        assert!(owners.inferred_connection().unwrap().is_some());
        let FieldType::Calculated(formula) = &fields["formula"].data_type else {
            panic!("expected calculated")
        };
        assert_eq!(formula.function().unwrap(), Some("YEAR({created_at})"));
        let FieldType::Summary(total) = &fields["total"].data_type else {
            panic!("expected summary")
        };
        assert_eq!(total.summary_field().unwrap(), Some("amount"));
        assert_eq!(total.query().unwrap().unwrap()["filters"], json!([1, null]));
        let FieldType::PivotColumn(pivot) = &fields["pivot"].data_type else {
            panic!("expected pivot")
        };
        assert_eq!(pivot.query().unwrap().unwrap()["entity_type"], "Task");
        assert!(matches!(&fields["future"].data_type, FieldType::Unknown(_)));
        for (name, value) in official["Example"].as_object().unwrap() {
            assert_eq!(fields[name].official_schema(), Some(value));
        }
        for (name, value) in javascript["entity_fields"]["Example"].as_object().unwrap() {
            assert_eq!(fields[name].javascript_schema(), Some(value));
        }

        let directory = tempfile::tempdir().unwrap();
        let first = directory.path().join("first.sqlite");
        let second = directory.path().join("second.sqlite");
        schema.write(&first).unwrap();
        let loaded = Schema::load(&first).unwrap();
        assert_eq!(schema, loaded);
        loaded.write(&second).unwrap();
        assert_eq!(stored_metadata(&first), stored_metadata(&second));
        let database = Connection::open(&second).unwrap();
        let saved: String = database
            .query_row(
                "SELECT official_schema FROM _fake_sg_display_columns WHERE entity_type='Example' AND name='choices'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(saved.contains("123456789012345678901234567890"));
        assert!(saved.contains("1.2345678901234567890123456789"));
    }

    /// Read all catalog JSON values for a content-level comparison between databases.
    fn stored_metadata(path: &Path) -> Vec<(String, Vec<Option<Value>>)> {
        let db = Connection::open(path).unwrap();
        let mut result = Vec::new();
        for (sql, count) in [
            (
                "SELECT name, official_schema, javascript_schema, inferred_schema FROM _fake_sg_entities ORDER BY name",
                3,
            ),
            (
                "SELECT entity_type || '.' || name, official_schema, javascript_schema, inferred_schema FROM _fake_sg_display_columns ORDER BY entity_type, name",
                3,
            ),
        ] {
            let mut query = db.prepare(sql).unwrap();
            let mut rows = query.query([]).unwrap();
            while let Some(row) = rows.next().unwrap() {
                let values = (1..=count)
                    .map(|column| {
                        row.get::<_, Option<String>>(column)
                            .unwrap()
                            .map(|value| serde_json::from_str(&value).unwrap())
                    })
                    .collect();
                result.push((row.get(0).unwrap(), values));
            }
        }
        result
    }

    /// Preserve unfamiliar types and reject malformed typed properties without changing JSON.
    #[test]
    fn typed_accessors_validate_values_and_keep_unknown_types() {
        let original = json!({"properties": {"valid_values": {"value": ["valid", 5]}}});
        let list =
            FieldType::new("list", Metadata::new(Some(original.clone()), None, None)).unwrap();
        let FieldType::List(value) = &list else {
            panic!("expected list")
        };
        assert!(value.valid_values().is_err());
        assert_eq!(list.metadata().official.as_ref(), Some(&original));
        let js_only = FieldType::new(
            "calculated",
            Metadata::new(
                None,
                Some(json!({"calculated_function": "X + 1", "renderer": "number"})),
                None,
            ),
        )
        .unwrap();
        let FieldType::Calculated(value) = &js_only else {
            panic!("expected calculated")
        };
        assert_eq!(value.function().unwrap(), Some("X + 1"));
        assert_eq!(value.renderer().unwrap(), Some("number"));
        let js_list = FieldType::new(
            "list",
            Metadata::new(None, Some(json!({"values": ["alpha", "beta"]})), None),
        )
        .unwrap();
        let FieldType::List(value) = &js_list else {
            panic!("expected list")
        };
        assert_eq!(value.valid_values().unwrap().unwrap(), ["alpha", "beta"]);
        assert!(value.official_valid_values().unwrap().is_none());
        let unknown = FieldType::new(
            "new_type",
            Metadata::new(None, None, Some(json!({"extra": 1}))),
        )
        .unwrap();
        let FieldType::Unknown(value) = unknown else {
            panic!("expected unknown")
        };
        assert_eq!(value.name(), "new_type");
        assert_eq!(value.metadata().inferred, Some(json!({"extra": 1})));
    }

    /// Recognize every documented or observed data type instead of treating it as unknown.
    #[test]
    fn known_field_types_have_distinct_variants() {
        let names = [
            "number",
            "checkbox",
            "duration",
            "float",
            "percent",
            "currency",
            "text",
            "date",
            "date_time",
            "image",
            "list",
            "status_list",
            "url",
            "serializable",
            "entity_type",
            "color",
            "uuid",
            "password",
            "jsonb",
            "timecode",
            "entity",
            "multi_entity",
            "addressing",
            "tag_list",
            "footage",
            "system_task_type",
            "calculated",
            "summary",
            "pivot_column",
            "url_template",
        ];
        let mut variants = HashSet::new();
        for name in names {
            let kind = FieldType::new(name, Metadata::default()).unwrap();
            assert!(!matches!(kind, FieldType::Unknown(_)), "{name}");
            variants.insert(std::mem::discriminant(&kind));
        }
        assert_eq!(variants.len(), names.len());
        assert!(FieldType::new("", Metadata::default()).is_err());
    }

    /// Reject malformed stored metadata and entity tables instead of loading partial schemas.
    #[test]
    fn schema_loading_rejects_corruption_without_creating_files() {
        let directory = tempfile::tempdir().unwrap();
        let missing = directory.path().join("missing.sqlite");
        assert!(Schema::load(&missing).is_err());
        assert!(!missing.exists());
        let path = directory.path().join("schema.sqlite");
        sample_schema().write(&path).unwrap();
        let database = Connection::open(&path).unwrap();
        database.execute("UPDATE _fake_sg_display_columns SET javascript_schema='not json' WHERE entity_type='Project' AND name='owner'", []).unwrap();
        assert!(Schema::load(&path).is_err());
        database.execute("UPDATE _fake_sg_display_columns SET javascript_schema=NULL WHERE entity_type='Project' AND name='owner'", []).unwrap();
        database
            .execute_batch("ALTER TABLE Project RENAME COLUMN owner__id TO missing_owner")
            .unwrap();
        assert!(Schema::load(&path).is_err());
    }

    /// Assign unique SQLite columns when scalar field names differ only by ASCII case.
    #[test]
    fn case_colliding_scalar_fields_get_distinct_columns() {
        let official = json!({
            "Asset": {
                "id": {"data_type": {"value": "number"}},
                "sg_Code": {"data_type": {"value": "text"}},
                "sg_code": {"data_type": {"value": "text"}}
            }
        });
        let entities = json!({"Asset": {"name": {"value": "Asset"}}});
        let javascript = json!({
            "entity_types": {"Asset": {"name": "Asset"}},
            "entity_fields": {"Asset": {}}
        });
        let (schema, _) = parse_schema(&official, &entities, &javascript).unwrap();
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("schema.sqlite");
        schema.write(&path).unwrap();
        let loaded = Schema::load(&path).unwrap();
        assert_eq!(schema, loaded);
    }

    /// Reject catalog rows that specify both scalar and entity-reference storage columns.
    #[test]
    fn schema_loading_rejects_dual_storage_field_columns() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("schema.sqlite");
        sample_schema().write(&path).unwrap();
        let database = Connection::open(&path).unwrap();
        database
            .execute_batch(
                "ALTER TABLE Project ADD COLUMN bogus TEXT;
                 UPDATE _fake_sg_display_columns
                    SET value_column = 'bogus'
                  WHERE entity_type = 'Project' AND name = 'owner';",
            )
            .unwrap();
        assert!(Schema::load(&path).is_err());
    }

    /// Distinguish read permission denials from other API faults.
    #[test]
    fn recognizes_read_permission_faults() {
        let denied: Box<dyn Error + Send + Sync> = Box::new(ApiFault {
            method: "read".to_owned(),
            code: Some(104),
            message: "API read() CRUD ERROR #1: Entity of type CustomNonProjectEntity42 can not be accessed by this user. Rule: API Admin -- PermissionRule 23679: DENY see_entity FOR entity_type => CustomNonProjectEntity42".to_owned(),
        });
        assert!(is_permission_fault(denied.as_ref()));

        let read_crud_10: Box<dyn Error + Send + Sync> = Box::new(ApiFault {
            method: "read".to_owned(),
            code: Some(104),
            message: "API read() CRUD ERROR #10: Read failed".to_owned(),
        });
        assert!(!is_permission_fault(read_crud_10.as_ref()));

        let generic_103: Box<dyn Error + Send + Sync> = Box::new(ApiFault {
            method: "read".to_owned(),
            code: Some(103),
            message: "Read denied".to_owned(),
        });
        assert!(!is_permission_fault(generic_103.as_ref()));
    }

    /// Validate `DataSelection::from_options` combinations for `skip_entity_types`.
    #[test]
    fn validates_skip_entity_types_selection_options() {
        let selection = DataSelection::from_options(
            true,
            false,
            None,
            Some(vec!["Version".to_owned(), "Note".to_owned()]),
        )
        .unwrap();
        assert!(matches!(
            selection,
            DataSelection::All { ref skipped }
                if skipped == &BTreeSet::from(["Note".to_owned(), "Version".to_owned()])
        ));

        assert!(
            DataSelection::from_options(false, true, None, Some(vec!["Version".to_owned()]))
                .is_err()
        );
        assert!(
            DataSelection::from_options(false, false, None, Some(vec!["Version".to_owned()]))
                .is_err()
        );
        assert!(
            DataSelection::from_options(
                false,
                false,
                Some(vec!["Project".to_owned()]),
                Some(vec!["Version".to_owned()]),
            )
            .is_err()
        );
        assert!(DataSelection::from_options(true, false, None, Some(vec![])).is_err());
        assert!(DataSelection::from_options(true, false, None, Some(vec![String::new()])).is_err());
    }
}
