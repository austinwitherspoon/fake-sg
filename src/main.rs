//! Standalone entry point for running the server or cloning a Shotgun site.
//!
//! Start the shared Axum server on port 3000 with a cloned SQLite schema, or
//! with the bundled empty site when no database is given.

use std::{
    error::Error,
    fmt,
    io::{self, Write},
    path::{Path, PathBuf},
    process::ExitCode,
    sync::{Arc, RwLock},
};

use clap::{Parser, Subcommand};
use fake_sg_core::{
    ServerOptions, app, credentials::AccountPasswords, database::Database, default_site,
    file_storage::FileStorage, schema::Schema, schema_clone,
};

/// Parse the optional standalone command without changing the default server behavior.
#[derive(Parser)]
#[command(about = "Run a fake-sg server or clone a Shotgun site's schema and records")]
struct Arguments {
    /// Existing SQLite schema database to load for the server (default: an
    /// empty in-memory site whose only account is the `fake-sg` script with
    /// key `secret`).
    database: Option<PathBuf>,
    /// Check passwords and script keys against the stored salted hashes
    /// (default: accept any password or key).
    #[arg(long)]
    authentication: bool,
    /// Directory for uploaded files and thumbnails (no per-file size limit).
    #[arg(long)]
    file_storage: Option<PathBuf>,
    /// Store user subscriptions locally (default: fail with `Not Found`, like
    /// a site without subscription management).
    #[arg(long)]
    user_subscriptions: bool,
    /// Reject `id` in creates as read only, like the reference server
    /// (default: a create may choose an unused `id`).
    #[arg(long = "no-create-with-ids", action = clap::ArgAction::SetFalse)]
    create_with_ids: bool,
    /// Load the database into an ephemeral in-memory copy without writing to the on-disk file.
    #[arg(long)]
    in_memory: bool,
    #[command(subcommand)]
    command: Option<Command>,
}

/// Define the schema-cloning command and its authentication options.
#[derive(Subcommand)]
enum Command {
    /// Create a new SQLite database with schema and optionally records.
    CloneSchema {
        /// Shotgun server base URL.
        #[arg(long, env = "SHOTGUN_SERVER")]
        server: String,
        /// New SQLite file to create. If the file exists, prompt before overwriting.
        #[arg(long)]
        output: PathBuf,
        /// Overwrite an existing output file without prompting.
        #[arg(short = 'y', long = "yes")]
        yes: bool,
        /// Shotgun script name.
        #[arg(long, env = "SHOTGUN_SCRIPT_NAME")]
        script_name: Option<String>,
        /// Shotgun script API key.
        #[arg(long, env = "SHOTGUN_API_KEY", hide_env_values = true)]
        api_key: Option<String>,
        /// Shotgun user login.
        #[arg(long, env = "SHOTGUN_LOGIN")]
        login: Option<String>,
        /// Shotgun user password.
        #[arg(long, env = "SHOTGUN_PASSWORD", hide_env_values = true)]
        password: Option<String>,
        /// Act as this Shotgun user login when authenticating to the source server.
        #[arg(long, env = "SHOTGUN_SUDO_AS_LOGIN")]
        sudo_as_login: Option<String>,
        /// Copy all API-visible entity records except default-excluded types (EventLogEntry, Page, PageHit, PageSetting).
        #[arg(long, conflicts_with_all = ["all_data_for_real", "entity_types"])]
        all_data: bool,
        /// Copy all API-visible entity records including default-excluded types (EventLogEntry, Page, PageHit, PageSetting).
        #[arg(long, conflicts_with_all = ["all_data", "entity_types", "skip_entity_types"])]
        all_data_for_real: bool,
        /// Skip copying records for this entity type when using `--all-data` (adds to default-excluded types); repeat for more types.
        #[arg(
            long = "skip-entity-type",
            requires = "all_data",
            conflicts_with_all = ["all_data_for_real", "entity_types"]
        )]
        skip_entity_types: Vec<String>,
        /// Copy records for this entity type; repeat for more types (default: schema only).
        #[arg(long = "entity-type")]
        entity_types: Vec<String>,
        /// Also copy retired entity records (default: active records only).
        #[arg(long)]
        include_retired: bool,
        /// Download Attachment files, thumbnails, and filmstrips into SQLite.
        #[arg(long, conflicts_with = "file_storage")]
        download_files: bool,
        /// Download files into this new or empty directory instead of SQLite.
        #[arg(long, conflicts_with = "download_files")]
        file_storage: Option<PathBuf>,
        /// Store a login password or script key as ACCOUNT=PASSWORD; repeat for
        /// more accounts. ACCOUNT is a HumanUser login or ApiUser script name,
        /// or `*` for every copied account. Clones otherwise have no passwords.
        #[arg(long = "account-password", value_name = "ACCOUNT=PASSWORD")]
        account_passwords: Vec<String>,
        /// Print individual `sg.find()` calls and row counts copied per entity type.
        #[arg(short, long)]
        verbose: bool,
    },
}

/// Calculate a whole-number completion percentage from completed and total table counts.
fn progress_percent(completed: usize, total: usize) -> usize {
    if total == 0 {
        return 100;
    }
    (completed * 100) / total
}

/// Format and write one clone progress update to `writer`.
///
/// In default mode, schema stages, table copy progress with a rough percentage,
/// and post-table status lines are written. In verbose mode, individual
/// `sg.find()` calls and per-entity row totals are also written.
fn write_clone_progress(
    writer: &mut impl Write,
    event: &schema_clone::CloneProgress,
    verbose: bool,
) -> io::Result<()> {
    match event {
        schema_clone::CloneProgress::ReadingSchema { stage } => {
            writeln!(writer, "Reading {stage}...")?;
        }
        schema_clone::CloneProgress::WritingSchema { table_count } => {
            let noun = if *table_count == 1 { "table" } else { "tables" };
            writeln!(writer, "Writing schema ({table_count} {noun})...")?;
        }
        schema_clone::CloneProgress::CopyingTable {
            entity_type,
            table_index,
            total_tables,
        } => {
            let percent = progress_percent(table_index.saturating_sub(1), *total_tables);
            writeln!(
                writer,
                "[{percent:3}%] Copying {entity_type} ({table_index}/{total_tables})..."
            )?;
        }
        schema_clone::CloneProgress::CopiedTable {
            entity_type,
            active_rows,
            retired_rows,
            ..
        } => {
            if verbose {
                let total_rows = active_rows + retired_rows;
                let noun = if total_rows == 1 { "row" } else { "rows" };
                if *retired_rows > 0 {
                    writeln!(
                        writer,
                        "  Copied {entity_type}: {total_rows} {noun} ({active_rows} active, {retired_rows} retired)"
                    )?;
                } else {
                    writeln!(writer, "  Copied {entity_type}: {total_rows} {noun}")?;
                }
            }
        }
        schema_clone::CloneProgress::FinishedTables { total_tables } => {
            let noun = if *total_tables == 1 {
                "table"
            } else {
                "tables"
            };
            writeln!(writer, "[100%] Copied {total_tables} {noun}.")?;
        }
        schema_clone::CloneProgress::FindCall {
            entity_type,
            filter_count,
            retired_only,
            page,
            field_count,
            single_field,
        } => {
            if verbose {
                let retired_literal = if *retired_only { "True" } else { "False" };
                let fields_display = match single_field {
                    Some(field) => format!("[\"{field}\"]"),
                    None => field_count.to_string(),
                };
                if *filter_count > 0 {
                    writeln!(
                        writer,
                        "  sg.find(\"{entity_type}\", filters={filter_count}, retired_only={retired_literal}, page={page}, fields={fields_display})"
                    )?;
                } else {
                    writeln!(
                        writer,
                        "  sg.find(\"{entity_type}\", retired_only={retired_literal}, page={page}, fields={fields_display})"
                    )?;
                }
            }
        }
        schema_clone::CloneProgress::Status { message } => {
            writeln!(writer, "{message}")?;
        }
        schema_clone::CloneProgress::Warning { message } => {
            writeln!(writer, "Warning: {message}")?;
        }
        schema_clone::CloneProgress::RowWarning { message } => {
            if verbose {
                writeln!(writer, "Warning: {message}")?;
            }
        }
    }
    writer.flush()
}

/// Ask whether an existing clone output file should be overwritten.
fn confirm_output_overwrite(output: &Path) -> io::Result<bool> {
    let mut stdout = io::stdout();
    let mut stderr = io::stderr();
    loop {
        write!(
            stdout,
            "Output file {} already exists. Overwrite? [y/N]: ",
            output.display()
        )?;
        stdout.flush()?;
        let mut answer = String::new();
        let bytes = io::stdin().read_line(&mut answer)?;
        if bytes == 0 {
            return Ok(false);
        }
        let normalized = answer.trim().to_ascii_lowercase();
        match normalized.as_str() {
            "y" | "yes" => return Ok(true),
            "" | "n" | "no" => return Ok(false),
            _ => {
                writeln!(stderr, "Please answer y or n.")?;
                stderr.flush()?;
            }
        }
    }
}

/// Any error the CLI can report.
type BoxError = Box<dyn Error + Send + Sync>;

/// An error that says what the CLI was doing, wrapping the underlying cause.
#[derive(Debug)]
struct ContextError {
    message: String,
    source: BoxError,
}

impl fmt::Display for ContextError {
    /// Show only the CLI's description; [`error_report`] appends the causes.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl Error for ContextError {
    /// Expose the wrapped cause so the report can include it.
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        Some(self.source.as_ref())
    }
}

/// Attach a human-readable description of the failed step to an error.
trait Context<T> {
    /// Wrap a failure in a [`ContextError`] whose message `message` builds.
    fn context(self, message: impl FnOnce() -> String) -> Result<T, BoxError>;
}

impl<T, E: Into<BoxError>> Context<T> for Result<T, E> {
    /// Wrap the error, if any, leaving successful values unchanged.
    fn context(self, message: impl FnOnce() -> String) -> Result<T, BoxError> {
        self.map_err(|source| {
            Box::new(ContextError {
                message: message(),
                source: source.into(),
            }) as BoxError
        })
    }
}

/// Render an error and its chain of causes as one readable line.
///
/// Each cause's display text is joined with `: `. A cause whose text already
/// appears in the report is skipped, since many errors repeat their source in
/// their own message. A SQLite failure that has its own message ends the
/// report, because its cause is only SQLite's generic result-code text.
fn error_report(error: &(dyn Error + 'static)) -> String {
    let mut report = error.to_string();
    let mut current = error;
    while let Some(cause) = next_cause(current) {
        let text = cause.to_string();
        if !text.is_empty() && !report.contains(&text) {
            report.push_str(": ");
            report.push_str(&text);
        }
        current = cause;
    }
    report
}

/// Return the cause [`error_report`] should show after `error`, if any.
fn next_cause<'a>(error: &'a (dyn Error + 'static)) -> Option<&'a (dyn Error + 'static)> {
    if let Some(rusqlite::Error::SqliteFailure(_, Some(_))) = error.downcast_ref() {
        return None;
    }
    error.source()
}

/// Load the schema at `path` and open its database, in memory when requested.
///
/// Return a described error if the file is missing or unreadable.
fn load_database(path: &Path, in_memory: bool) -> Result<(Schema, Database), BoxError> {
    if !path.exists() {
        return Err(format!(
            "schema database {} does not exist; create one with `fake-sg clone-schema`",
            path.display()
        )
        .into());
    }
    let schema = Schema::load(path)
        .context(|| format!("could not load schema database {}", path.display()))?;
    let database = if in_memory {
        Database::in_memory(path).context(|| {
            format!(
                "could not copy schema database {} into memory",
                path.display()
            )
        })?
    } else {
        Database::file(
            path.canonicalize()
                .context(|| format!("could not resolve schema database path {}", path.display()))?,
        )
    };
    Ok((schema, database))
}

/// Run the CLI and print any failure as a readable message instead of Rust's
/// debug output, exiting with a failure status.
fn main() -> ExitCode {
    match run(Arguments::parse()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("Error: {}", error_report(error.as_ref()));
            ExitCode::FAILURE
        }
    }
}

/// Run the requested command or the server on port 3000.
///
/// Return startup or serving errors, described for the user, so `main` can
/// report them.
fn run(arguments: Arguments) -> Result<(), BoxError> {
    match arguments.command {
        Some(Command::CloneSchema {
            server,
            output,
            yes,
            script_name,
            api_key,
            login,
            password,
            sudo_as_login,
            all_data,
            all_data_for_real,
            skip_entity_types,
            entity_types,
            include_retired,
            download_files,
            file_storage,
            account_passwords,
            verbose,
        }) => {
            if output.exists() {
                if !output.is_file() {
                    return Err(format!(
                        "output path {} exists and is not a file",
                        output.display()
                    )
                    .into());
                }
                let overwrite = if yes {
                    true
                } else {
                    confirm_output_overwrite(&output)
                        .context(|| "could not ask whether to overwrite the output file".into())?
                };
                if !overwrite {
                    eprintln!("Canceled: existing output file was not overwritten.");
                    return Ok(());
                }
                std::fs::remove_file(&output).context(|| {
                    format!("could not remove existing output file {}", output.display())
                })?;
            }
            let credentials =
                schema_clone::credentials(script_name, api_key, login, password, sudo_as_login)?;
            let account_passwords = AccountPasswords::parse(account_passwords)?;
            let entity_types = if entity_types.is_empty() {
                None
            } else {
                Some(entity_types)
            };
            let skip_entity_types = if skip_entity_types.is_empty() {
                None
            } else {
                Some(skip_entity_types)
            };
            let selection = schema_clone::DataSelection::from_options(
                all_data,
                all_data_for_real,
                entity_types,
                skip_entity_types,
            )?;
            let mut stdout = io::stdout();
            let mut stderr = io::stderr();
            let mut printed_warnings = std::collections::BTreeSet::new();
            let mut report_progress = |event: schema_clone::CloneProgress| {
                if let schema_clone::CloneProgress::Warning { message } = event {
                    let _ = writeln!(stderr, "Warning: {message}");
                    let _ = stderr.flush();
                    printed_warnings.insert(message);
                } else {
                    let _ = write_clone_progress(&mut stdout, &event, verbose);
                }
            };
            for warning in schema_clone::clone_schema_with_progress(
                &server,
                &output,
                &credentials,
                &selection,
                include_retired,
                &account_passwords,
                download_files || file_storage.is_some(),
                file_storage.as_deref(),
                Some(&mut report_progress),
            )
            .context(|| "could not clone the site".into())?
            {
                if !printed_warnings.contains(&warning) {
                    eprintln!("Warning: {warning}");
                }
            }
            println!("Created clone database: {}", output.display());
        }
        None => {
            let (schema, database) = match arguments.database {
                Some(path) => load_database(&path, arguments.in_memory)?,
                None => {
                    eprintln!("{}", default_site::MESSAGE);
                    default_site::load()
                        .context(|| "could not load the bundled empty site".into())?
                }
            };
            let schema = Arc::new(RwLock::new(schema));
            let file_storage = match arguments.file_storage {
                Some(path) => FileStorage::directory(&path).context(|| {
                    format!("could not use file storage directory {}", path.display())
                })?,
                None => FileStorage::default(),
            };
            let runtime = tokio::runtime::Runtime::new()
                .context(|| "could not start the async runtime".into())?;
            runtime.block_on(async {
                let address = "0.0.0.0:3000";
                let listener = tokio::net::TcpListener::bind(address)
                    .await
                    .context(|| format!("could not listen on {address}"))?;
                let local_address = listener
                    .local_addr()
                    .context(|| "could not read the server's listening address".into())?;
                println!("fake-sg listening on {local_address}");
                let options = ServerOptions {
                    authentication: arguments.authentication,
                    file_storage,
                    user_subscriptions: arguments.user_subscriptions,
                    create_with_ids: arguments.create_with_ids,
                };
                axum::serve(listener, app(schema, database, options))
                    .await
                    .context(|| "server stopped with an error".into())
            })?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    //! Verify CLI flag parsing for the standalone server.

    use super::*;

    /// Join context and causes with `: `, using display text rather than debug output.
    #[test]
    fn error_report_joins_context_and_causes() {
        let result: Result<(), io::Error> = Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "output file already exists",
        ));
        let error = result
            .context(|| "could not clone the site".into())
            .unwrap_err();
        assert_eq!(
            error_report(error.as_ref()),
            "could not clone the site: output file already exists"
        );
        let plain: BoxError = "account passwords must use ACCOUNT=PASSWORD".into();
        assert_eq!(
            error_report(plain.as_ref()),
            "account passwords must use ACCOUNT=PASSWORD"
        );
    }

    /// Skip a cause whose text the report already contains.
    #[test]
    fn error_report_skips_repeated_causes() {
        let result: Result<(), BoxError> = Err("disk full".into());
        let inner = result.context(|| "write failed: disk full".into());
        let error = inner.context(|| "could not save".into()).unwrap_err();
        assert_eq!(
            error_report(error.as_ref()),
            "could not save: write failed: disk full"
        );
    }

    /// Accept a server start with no database, which uses the bundled empty site.
    #[test]
    fn database_is_optional() {
        let arguments = Arguments::try_parse_from(["fake-sg"]).unwrap();
        assert!(arguments.database.is_none());
        assert!(arguments.command.is_none());
    }

    /// Parse `--in-memory` and confirm it defaults to false.
    #[test]
    fn parses_in_memory_flag() {
        let default_args = Arguments::try_parse_from(["fake-sg", "schema.sqlite"]).unwrap();
        assert!(!default_args.in_memory);

        let in_memory_args =
            Arguments::try_parse_from(["fake-sg", "schema.sqlite", "--in-memory"]).unwrap();
        assert!(in_memory_args.in_memory);
    }

    /// Parse `--verbose` and `-v` on `clone-schema` and confirm verbose defaults to false.
    #[test]
    fn parses_clone_schema_verbose_flag() {
        let default_args = Arguments::try_parse_from([
            "fake-sg",
            "clone-schema",
            "--server",
            "https://example.com",
            "--output",
            "out.sqlite",
        ])
        .unwrap();
        assert!(matches!(
            default_args.command,
            Some(Command::CloneSchema { verbose: false, .. })
        ));

        let long_args = Arguments::try_parse_from([
            "fake-sg",
            "clone-schema",
            "--server",
            "https://example.com",
            "--output",
            "out.sqlite",
            "--verbose",
        ])
        .unwrap();
        assert!(matches!(
            long_args.command,
            Some(Command::CloneSchema { verbose: true, .. })
        ));

        let short_args = Arguments::try_parse_from([
            "fake-sg",
            "clone-schema",
            "--server",
            "https://example.com",
            "--output",
            "out.sqlite",
            "-v",
        ])
        .unwrap();
        assert!(matches!(
            short_args.command,
            Some(Command::CloneSchema { verbose: true, .. })
        ));
    }

    /// Parse `--yes` and `-y` on `clone-schema` and confirm yes defaults to false.
    #[test]
    fn parses_clone_schema_yes_flag() {
        let default_args = Arguments::try_parse_from([
            "fake-sg",
            "clone-schema",
            "--server",
            "https://example.com",
            "--output",
            "out.sqlite",
        ])
        .unwrap();
        assert!(matches!(
            default_args.command,
            Some(Command::CloneSchema { yes: false, .. })
        ));

        let long_args = Arguments::try_parse_from([
            "fake-sg",
            "clone-schema",
            "--server",
            "https://example.com",
            "--output",
            "out.sqlite",
            "--yes",
        ])
        .unwrap();
        assert!(matches!(
            long_args.command,
            Some(Command::CloneSchema { yes: true, .. })
        ));

        let short_args = Arguments::try_parse_from([
            "fake-sg",
            "clone-schema",
            "--server",
            "https://example.com",
            "--output",
            "out.sqlite",
            "-y",
        ])
        .unwrap();
        assert!(matches!(
            short_args.command,
            Some(Command::CloneSchema { yes: true, .. })
        ));
    }

    /// Parse `--sudo-as-login` on `clone-schema` and confirm it defaults to `None`.
    #[test]
    fn parses_clone_schema_sudo_as_login_flag() {
        let default_args = Arguments::try_parse_from([
            "fake-sg",
            "clone-schema",
            "--server",
            "https://example.com",
            "--output",
            "out.sqlite",
        ])
        .unwrap();
        assert!(matches!(
            default_args.command,
            Some(Command::CloneSchema {
                sudo_as_login: None,
                ..
            })
        ));

        let sudo_args = Arguments::try_parse_from([
            "fake-sg",
            "clone-schema",
            "--server",
            "https://example.com",
            "--output",
            "out.sqlite",
            "--sudo-as-login",
            "alice",
        ])
        .unwrap();
        assert!(matches!(
            sudo_args.command,
            Some(Command::CloneSchema {
                sudo_as_login: Some(login),
                ..
            }) if login == "alice"
        ));
    }

    /// Parse `--include-retired` on `clone-schema` and confirm it defaults to `false`.
    #[test]
    fn parses_clone_schema_include_retired_flag() {
        let default_args = Arguments::try_parse_from([
            "fake-sg",
            "clone-schema",
            "--server",
            "https://example.com",
            "--output",
            "out.sqlite",
        ])
        .unwrap();
        assert!(matches!(
            default_args.command,
            Some(Command::CloneSchema {
                include_retired: false,
                ..
            })
        ));

        let retired_args = Arguments::try_parse_from([
            "fake-sg",
            "clone-schema",
            "--server",
            "https://example.com",
            "--output",
            "out.sqlite",
            "--include-retired",
        ])
        .unwrap();
        assert!(matches!(
            retired_args.command,
            Some(Command::CloneSchema {
                include_retired: true,
                ..
            })
        ));
    }

    /// Parse `--all-data-for-real` and verify it conflicts with `--all-data` and `--entity-type`.
    #[test]
    fn parses_clone_schema_all_data_for_real_flag() {
        let default_args = Arguments::try_parse_from([
            "fake-sg",
            "clone-schema",
            "--server",
            "https://example.com",
            "--output",
            "out.sqlite",
        ])
        .unwrap();
        assert!(matches!(
            default_args.command,
            Some(Command::CloneSchema {
                all_data_for_real: false,
                ..
            })
        ));

        let for_real_args = Arguments::try_parse_from([
            "fake-sg",
            "clone-schema",
            "--server",
            "https://example.com",
            "--output",
            "out.sqlite",
            "--all-data-for-real",
        ])
        .unwrap();
        assert!(matches!(
            for_real_args.command,
            Some(Command::CloneSchema {
                all_data_for_real: true,
                ..
            })
        ));

        assert!(
            Arguments::try_parse_from([
                "fake-sg",
                "clone-schema",
                "--server",
                "https://example.com",
                "--output",
                "out.sqlite",
                "--all-data",
                "--all-data-for-real",
            ])
            .is_err()
        );
        assert!(
            Arguments::try_parse_from([
                "fake-sg",
                "clone-schema",
                "--server",
                "https://example.com",
                "--output",
                "out.sqlite",
                "--all-data-for-real",
                "--entity-type",
                "Page",
            ])
            .is_err()
        );
    }

    /// Parse `--skip-entity-type` with `--all-data` and verify it conflicts with other modes.
    #[test]
    fn parses_clone_schema_skip_entity_type_flag() {
        let args = Arguments::try_parse_from([
            "fake-sg",
            "clone-schema",
            "--server",
            "https://example.com",
            "--output",
            "out.sqlite",
            "--all-data",
            "--skip-entity-type",
            "Version",
            "--skip-entity-type",
            "Note",
        ])
        .unwrap();
        assert!(matches!(
            args.command,
            Some(Command::CloneSchema {
                all_data: true,
                ref skip_entity_types,
                ..
            }) if skip_entity_types == &vec!["Version".to_owned(), "Note".to_owned()]
        ));

        assert!(
            Arguments::try_parse_from([
                "fake-sg",
                "clone-schema",
                "--server",
                "https://example.com",
                "--output",
                "out.sqlite",
                "--all-data-for-real",
                "--skip-entity-type",
                "Version",
            ])
            .is_err()
        );
        assert!(
            Arguments::try_parse_from([
                "fake-sg",
                "clone-schema",
                "--server",
                "https://example.com",
                "--output",
                "out.sqlite",
                "--skip-entity-type",
                "Version",
            ])
            .is_err()
        );
        assert!(
            Arguments::try_parse_from([
                "fake-sg",
                "clone-schema",
                "--server",
                "https://example.com",
                "--output",
                "out.sqlite",
                "--entity-type",
                "Project",
                "--skip-entity-type",
                "Version",
            ])
            .is_err()
        );
    }

    /// Verify table-based progress percentages handle zero, partial, and complete counts.
    #[test]
    fn computes_table_progress_percent() {
        assert_eq!(progress_percent(0, 0), 100);
        assert_eq!(progress_percent(0, 4), 0);
        assert_eq!(progress_percent(1, 4), 25);
        assert_eq!(progress_percent(3, 4), 75);
        assert_eq!(progress_percent(4, 4), 100);
    }

    /// Confirm default progress output hides `sg.find()` calls and row counts while verbose shows them.
    #[test]
    fn formats_clone_progress_for_default_and_verbose_modes() {
        let events = [
            schema_clone::CloneProgress::ReadingSchema { stage: "schema" },
            schema_clone::CloneProgress::WritingSchema { table_count: 2 },
            schema_clone::CloneProgress::CopyingTable {
                entity_type: "Project".into(),
                table_index: 1,
                total_tables: 2,
            },
            schema_clone::CloneProgress::FindCall {
                entity_type: "Project".into(),
                filter_count: 0,
                retired_only: false,
                page: 1,
                field_count: 4,
                single_field: None,
            },
            schema_clone::CloneProgress::FindCall {
                entity_type: "EventLogEntry".into(),
                filter_count: 1,
                retired_only: false,
                page: 2,
                field_count: 2,
                single_field: None,
            },
            schema_clone::CloneProgress::CopiedTable {
                entity_type: "Project".into(),
                active_rows: 2,
                retired_rows: 1,
                table_index: 1,
                total_tables: 2,
            },
            schema_clone::CloneProgress::FinishedTables { total_tables: 2 },
            schema_clone::CloneProgress::Status {
                message: "Copying retirement times...",
            },
            schema_clone::CloneProgress::RowWarning {
                message: "Project.sg_custom failed for row id 1 on active page 1; value could not be copied".into(),
            },
        ];

        let mut default_output = Vec::new();
        for event in &events {
            write_clone_progress(&mut default_output, event, false).unwrap();
        }
        let default_text = String::from_utf8(default_output).unwrap();
        assert_eq!(
            default_text,
            "Reading schema...\n\
             Writing schema (2 tables)...\n\
             [  0%] Copying Project (1/2)...\n\
             [100%] Copied 2 tables.\n\
             Copying retirement times...\n"
        );

        let mut verbose_output = Vec::new();
        for event in &events {
            write_clone_progress(&mut verbose_output, event, true).unwrap();
        }
        let verbose_text = String::from_utf8(verbose_output).unwrap();
        assert_eq!(
            verbose_text,
            concat!(
                "Reading schema...\n",
                "Writing schema (2 tables)...\n",
                "[  0%] Copying Project (1/2)...\n",
                "  sg.find(\"Project\", retired_only=False, page=1, fields=4)\n",
                "  sg.find(\"EventLogEntry\", filters=1, retired_only=False, page=2, fields=2)\n",
                "  Copied Project: 3 rows (2 active, 1 retired)\n",
                "[100%] Copied 2 tables.\n",
                "Copying retirement times...\n",
                "Warning: Project.sg_custom failed for row id 1 on active page 1; value could not be copied\n",
            )
        );
    }
}
