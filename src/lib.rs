//! Shared web routes for the standalone server and Python extension.
//!
//! Keeping the router here gives both entry points the same server behavior.

use std::sync::{Arc, RwLock};

use axum::{Extension, Router, routing::get};

use crate::{database::Database, schema::Schema};

/// Thread-safe shared schema that schema-change RPCs can update in place.
pub type SharedSchema = Arc<RwLock<Schema>>;

mod rest_api;
mod shotgun_api;
mod thumbnail;
mod webhooks;

pub mod credentials;
pub mod database;
pub mod default_site;
pub mod file_storage;
mod permissions;
pub mod preferences;
pub mod schema;
pub mod schema_clone;

#[cfg(feature = "python")]
mod python;

/// Settings chosen when a server starts.
#[derive(Clone, Debug)]
pub struct ServerOptions {
    /// Check passwords and script keys against their stored salted hashes.
    ///
    /// Off by default: any password or key is accepted for any name, so test
    /// clients can connect without credentials stored in the database. Session
    /// tokens are always checked and expire either way.
    pub authentication: bool,
    /// Where uploaded files and thumbnails keep their bytes.
    ///
    /// SQLite by default, with a 64 MiB limit per upload. A storage directory
    /// removes the limit, and the server then reads file bytes only from it.
    pub file_storage: file_storage::FileStorage,
    /// Store user subscriptions locally instead of matching the reference server.
    ///
    /// Off by default: like a site without subscription management,
    /// `user_subscriptions_read` and `user_subscriptions_create` fail with
    /// `Not Found`. When on, they keep subscriptions in SQLite with the shapes
    /// Shotgun 8.91 is reported to use: hashes keyed by user ID, not the lists
    /// `shotgun_api3` documents.
    pub user_subscriptions: bool,
    /// Let `create` set a new record's `id`, so tests can choose stable IDs.
    ///
    /// On by default. The reference server rejects `id` on create as read
    /// only; fake-sg instead uses a supplied `id` when no record of that type
    /// (active or retired) already has it, and later generated IDs continue
    /// after it. Turn it off to fault like the reference server.
    pub create_with_ids: bool,
}

impl Default for ServerOptions {
    /// Use SQLite file storage, no password checks, no local subscriptions,
    /// and allow creates to choose their record IDs.
    fn default() -> Self {
        Self {
            authentication: false,
            file_storage: file_storage::FileStorage::default(),
            user_subscriptions: false,
            create_with_ids: true,
        }
    }
}

/// Build shared web routes using the loaded schema and its SQLite database.
pub fn app(schema: SharedSchema, database: Database, options: ServerOptions) -> Router {
    let dispatcher = webhooks::Dispatcher::new(database.clone());
    Router::new()
        .route("/", get(|| async { "Server running" }))
        .merge(shotgun_api::routes(&options.file_storage))
        .merge(rest_api::routes())
        .layer(Extension(schema))
        .layer(Extension(database))
        .layer(Extension(options))
        .layer(Extension(dispatcher.clone()))
        .layer(axum::middleware::from_fn_with_state(
            dispatcher,
            webhooks::watch,
        ))
}

/// Gather the Python API metadata so the generator can write types and docs from Rust.
#[cfg(feature = "stub-gen")]
pub fn python_stub_info() -> pyo3_stub_gen::Result<pyo3_stub_gen::StubInfo> {
    pyo3_stub_gen::StubInfo::from_pyproject_toml(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("pyproject.toml"),
    )
}

#[cfg(test)]
mod tests {
    //! Verify that the application keeps the schema available to its routes.

    use std::path::PathBuf;

    use super::*;

    /// Retain the schema until the router is dropped so handlers can use it later.
    #[test]
    fn router_retains_schema() {
        let schema = Arc::new(RwLock::new(Schema::default()));
        let weak = Arc::downgrade(&schema);
        let router = app(
            schema,
            Database::file(PathBuf::from("unused.sqlite")),
            ServerOptions::default(),
        );
        assert!(weak.upgrade().is_some());
        drop(router);
        assert!(weak.upgrade().is_none());
    }
}
