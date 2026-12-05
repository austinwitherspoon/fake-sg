//! Standalone entry point for running the server or cloning a Shotgun site.
//!
//! Start the shared Axum server on port 3000 with a cloned SQLite schema.

use std::{
    path::PathBuf,
    sync::{Arc, RwLock},
};

use clap::{Parser, Subcommand};
use fake_sg_core::{
    ServerOptions, app, credentials::AccountPasswords, database::Database,
    file_storage::FileStorage, schema::Schema, schema_clone,
};

/// Parse the optional standalone command without changing the default server behavior.
#[derive(Parser)]
#[command(
    about = "Run a fake-sg server or clone a Shotgun site's schema and records",
    subcommand_negates_reqs = true
)]
struct Arguments {
    /// Existing SQLite schema database to load for the server.
    #[arg(required = true)]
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
        /// New SQLite file to create; existing files are not overwritten.
        #[arg(long)]
        output: PathBuf,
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
        /// Copy all API-visible entity records (default: schema only).
        #[arg(long, conflicts_with = "entity_types")]
        all_data: bool,
        /// Copy records for this entity type; repeat for more types (default: schema only).
        #[arg(long = "entity-type")]
        entity_types: Vec<String>,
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
    },
}

/// Run the requested command or the server on port 3000.
///
/// Return startup or serving errors so the process reports failures to the user.
fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let arguments = Arguments::parse();
    match arguments.command {
        Some(Command::CloneSchema {
            server,
            output,
            script_name,
            api_key,
            login,
            password,
            all_data,
            entity_types,
            download_files,
            file_storage,
            account_passwords,
        }) => {
            let credentials = schema_clone::credentials(script_name, api_key, login, password)?;
            let account_passwords = AccountPasswords::parse(account_passwords)?;
            let entity_types = if entity_types.is_empty() {
                None
            } else {
                Some(entity_types)
            };
            let selection = schema_clone::DataSelection::from_options(all_data, entity_types)?;
            for warning in schema_clone::clone_schema_with_files(
                &server,
                &output,
                &credentials,
                &selection,
                &account_passwords,
                download_files || file_storage.is_some(),
                file_storage.as_deref(),
            )? {
                eprintln!("Warning: {warning}");
            }
            println!("Created clone database: {}", output.display());
        }
        None => {
            let path = arguments.database.ok_or("a schema database is required")?;
            let schema = Arc::new(RwLock::new(Schema::load(&path)?));
            let database = if arguments.in_memory {
                Database::in_memory(&path)?
            } else {
                Database::file(path.canonicalize()?)
            };
            tokio::runtime::Runtime::new()?.block_on(async {
                let listener = tokio::net::TcpListener::bind("0.0.0.0:3000").await?;
                println!("fake-sg listening on {}", listener.local_addr()?);
                let options = ServerOptions {
                    authentication: arguments.authentication,
                    file_storage: match arguments.file_storage {
                        Some(path) => FileStorage::directory(&path)?,
                        None => FileStorage::default(),
                    },
                    user_subscriptions: arguments.user_subscriptions,
                };
                axum::serve(listener, app(schema, database, options)).await
            })?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    //! Verify CLI flag parsing for the standalone server.

    use super::*;

    /// Parse `--in-memory` and confirm it defaults to false.
    #[test]
    fn parses_in_memory_flag() {
        let default_args = Arguments::try_parse_from(["fake-sg", "schema.sqlite"]).unwrap();
        assert!(!default_args.in_memory);

        let in_memory_args =
            Arguments::try_parse_from(["fake-sg", "schema.sqlite", "--in-memory"]).unwrap();
        assert!(in_memory_args.in_memory);
    }
}
