//! Standalone entry point for running the server or cloning a Shotgun schema.
//!
//! Start the shared Axum server on port 3000 with a cloned SQLite schema.

use std::{path::PathBuf, sync::Arc};

use clap::{Parser, Subcommand};
use fake_sg_core::{app, schema::Schema, schema_clone};

/// Parse the optional standalone command without changing the default server behavior.
#[derive(Parser)]
#[command(
    about = "Run a fake-sg server or clone a Shotgun schema",
    subcommand_negates_reqs = true
)]
struct Arguments {
    /// Existing SQLite schema database to load for the server.
    #[arg(required = true)]
    database: Option<PathBuf>,
    #[command(subcommand)]
    command: Option<Command>,
}

/// Define the schema-cloning command and its authentication options.
#[derive(Subcommand)]
enum Command {
    /// Create an empty SQLite database from a Shotgun site's schema.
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
        }) => {
            let credentials = schema_clone::credentials(script_name, api_key, login, password)?;
            for warning in schema_clone::clone_schema(&server, &output, &credentials)? {
                eprintln!("Warning: {warning}");
            }
            println!("Created schema database: {}", output.display());
        }
        None => {
            let path = arguments.database.ok_or("a schema database is required")?;
            let schema = Arc::new(Schema::load(&path)?);
            tokio::runtime::Runtime::new()?.block_on(async {
                let listener = tokio::net::TcpListener::bind("0.0.0.0:3000").await?;
                println!("fake-sg listening on {}", listener.local_addr()?);
                axum::serve(listener, app(schema)).await
            })?;
        }
    }
    Ok(())
}
