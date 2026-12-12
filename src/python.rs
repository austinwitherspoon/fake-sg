//! PyO3 bindings that let Python sessions own background Rust servers.
//!
//! This module manages server threads and shutdown hooks. The exported Python
//! module has separate, user-facing documentation in `PYTHON_MODULE_DOC`.

use std::{
    io,
    sync::{Arc, Mutex, RwLock},
    thread::{self, JoinHandle},
};

use pyo3::{
    exceptions::{PyRuntimeError, PyValueError},
    prelude::*,
};
use tokio::sync::oneshot;

use crate::{
    ServerOptions, app, credentials::AccountPasswords, database::Database, default_site,
    file_storage::FileStorage, schema::Schema, schema_clone,
};

/// Shared Python usage documentation for runtime help and generated typing stubs.
const PYTHON_MODULE_DOC: &str = r#"Run shared fake-sg test servers from Python.

This module starts Rust web servers so Python tests and other containers can
use the same test session. You can clone a Shotgun site's schema into a new
SQLite file, optionally including all records or selected entity types. Servers
load the schema into memory at startup; find/find_one support is partial.
Without a database, a server starts from a bundled empty site whose only
account is the "fake-sg" script with key "secret"; it lives in memory, so
nothing is saved when the server stops.
Cloned permission roles are enforced for copied users and scripts; edit them
through the site's permission web pages (see README.md, "Site permissions").
With authentication off, a login or script name with no record gets full
permissions, so schema-only clones accept any caller.
By default any password or script key is accepted; pass authentication=True to
start_server to check them against stored salted hashes. Clones have no real
passwords, so set them with clone_schema's account_passwords or through the API.
Session tokens are always checked and expire. Like a site without subscription
management, user subscription calls fail with "Not Found" unless
user_subscriptions=True stores them locally. Unlike the reference server,
create() may set an unused "id" so tests can pick stable IDs; pass
create_with_ids=False to reject it as read only, as the reference server does.
See COMPATIBILITY.md for the limitations.
The REST API is served on the same port under /api/v1.1; use an HTTP client
with a bearer token from /auth/access_token to call supported REST routes.
Available cloned OpenAPI documents are served at /spec.json and /spec.yaml.

Usage:
    from fake_sg import start_server

    empty_port = start_server()  # bundled empty site, script "fake-sg" / "secret"
    port = start_server("schema.sqlite")
    ephemeral_port = start_server("schema.sqlite", in_memory=True)
    directory_port = start_server("schema.sqlite", file_storage="uploads")
    url = f"http://127.0.0.1:{port}/"
    secure_port = start_server("schema.sqlite", authentication=True)
    subscription_port = start_server("schema.sqlite", user_subscriptions=True)
    strict_port = start_server("schema.sqlite", create_with_ids=False)

    from fake_sg import clone_schema
    clone_schema(server, "schema.sqlite", login=login, password=password)
    clone_schema(server, "all.sqlite", login=login, password=password,
                 all_data=True, account_passwords={"*": "test-password"})
    clone_schema(server, "files.sqlite", login=login, password=password,
                 all_data=True, download_files=True)
    clone_schema(server, "files.sqlite", login=login, password=password,
                 all_data=True, file_storage="uploads")

Pass port=3000 to use a specific port. Omitted ports and port 0 choose a free
port. Servers listen on all network interfaces and run in background threads.
Uploads use SQLite with a 64 MiB limit unless file_storage names a directory;
directory storage reads and writes file bytes only there, with no size limit.
Normal Python exit shuts them down automatically; forced exit bypasses cleanup.
Startup errors raise Python exceptions.
"#;

#[cfg(feature = "stub-gen")]
pyo3_stub_gen::module_doc!("fake_sg", "{}", PYTHON_MODULE_DOC);

struct Server {
    shutdown: oneshot::Sender<()>,
    thread: JoinHandle<io::Result<()>>,
}

static SERVERS: Mutex<Vec<Server>> = Mutex::new(Vec::new());

/// Start a background web server so Python tests and other containers can share it.
///
/// Load the existing SQLite database's schema into memory and return the bound port.
/// If database is None, print a notice and use the bundled empty site: a
/// standard schema with no records except statuses and the "fake-sg" script
/// (ApiUser) with key "secret". It is always an in-memory copy, so changes are
/// never saved.
/// If port is None or 0, choose a free port; otherwise
/// use the requested port. Bind on all network interfaces before returning so
/// callers can connect immediately. Raise a Python exception if loading or startup fails.
/// Keep the server running until normal Python exit, when it is shut down.
///
/// By default any password or script key is accepted for any login or script
/// name. Set authentication=True to require a password or key matching the
/// salted hash stored for an active account. Session tokens from
/// get_session_token() are checked and expire either way.
/// Set file_storage to a directory to keep upload bytes there without a size
/// limit; otherwise SQLite stores them with a 64 MiB limit.
/// user_subscriptions_read() and user_subscriptions_create() fail with
/// "Not Found", as on a site without subscription management. Set
/// user_subscriptions=True to store subscriptions locally instead, following
/// shotgun_api3's documented contract.
/// create() accepts an "id" field for a new record when no record of that type,
/// active or retired, already has it; set create_with_ids=False to reject it as
/// read only, like the reference server.
/// Set in_memory=True to load the on-disk database into an isolated, ephemeral
/// in-memory copy so mutations never modify the source file.
#[cfg_attr(feature = "stub-gen", pyo3_stub_gen::derive::gen_stub_pyfunction)]
#[pyfunction]
#[allow(clippy::too_many_arguments)]
#[pyo3(signature = (database=None, port=None, *, authentication=false, file_storage=None, user_subscriptions=false, in_memory=false, create_with_ids=true))]
fn start_server(
    py: Python<'_>,
    database: Option<String>,
    port: Option<u16>,
    authentication: bool,
    file_storage: Option<String>,
    user_subscriptions: bool,
    in_memory: bool,
    create_with_ids: bool,
) -> PyResult<u16> {
    py.detach(|| -> PyResult<u16> {
        let (schema, database) = match database {
            Some(database) => {
                let database_path = std::path::Path::new(&database);
                let schema = Schema::load(database_path)
                    .map_err(|error| PyRuntimeError::new_err(error.to_string()))?;
                let database = if in_memory {
                    Database::in_memory(database_path)
                        .map_err(|error| PyRuntimeError::new_err(error.to_string()))?
                } else {
                    Database::file(database_path.canonicalize()?)
                };
                (schema, database)
            }
            None => {
                eprintln!("{}", default_site::MESSAGE);
                default_site::load().map_err(|error| PyRuntimeError::new_err(error.to_string()))?
            }
        };
        let schema = Arc::new(RwLock::new(schema));
        let file_storage = match file_storage {
            Some(path) => FileStorage::directory(std::path::Path::new(&path))
                .map_err(|error| PyRuntimeError::new_err(error.to_string()))?,
            None => FileStorage::default(),
        };
        let mut servers = SERVERS
            .lock()
            .map_err(|error| io::Error::other(error.to_string()))?;
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()?;
        let listener = runtime.block_on(tokio::net::TcpListener::bind((
            "0.0.0.0",
            port.unwrap_or(0),
        )))?;
        let port = listener.local_addr()?.port();
        let (shutdown, receiver) = oneshot::channel();
        let thread = thread::Builder::new()
            .name(format!("fake-sg-{port}"))
            .spawn(move || {
                runtime.block_on(async {
                    axum::serve(
                        listener,
                        app(
                            schema,
                            database,
                            ServerOptions {
                                authentication,
                                file_storage,
                                user_subscriptions,
                                create_with_ids,
                            },
                        ),
                    )
                    .with_graceful_shutdown(async {
                        // Dropping the sender also requests shutdown.
                        let _ = receiver.await;
                    })
                    .await
                })
            })?;
        servers.push(Server { shutdown, thread });
        Ok(port)
    })
}

/// Clone a Shotgun site's schema and optionally its records into a new SQLite file.
///
/// Supply either script_name and api_key or login and password. The destination
/// must not already exist. Network, authentication, and database failures raise
/// exceptions. By default no records are copied. Set all_data=True to copy all
/// records (excluding EventLogEntry, Page, PageHit, and PageSetting unless
/// all_data_for_real=True or explicitly listed in entity_types), or provide a
/// nonempty entity_types list to copy selected types. When all_data=True, pass
/// skip_entity_types to skip additional entity types alongside the default
/// exclusions; skip_entity_types cannot be combined with all_data_for_real or
/// entity_types.
/// Status records are always copied when available in the schema, and
/// PermissionRuleSet records when the permission catalogs are cloned, even for
/// schema-only and selected-type clones. These options are mutually exclusive.
/// Selected clones omit references to
/// records not copied and include connections between copied entities.
/// Data copies include active records and archived projects by default; pass
/// include_retired=True to also copy retired records.
/// Cloned permission catalogs are enforced for copied callers, so copy users
/// and scripts with them; they keep their roles.
/// If the source denies permission catalog access, cloning warns and skips it.
/// Field-permission page summaries are cloned separately when available.
/// Unreadable fields emit warnings; computed fields keep their metadata silently. Nonempty relationships without
/// unambiguous routing fail the clone rather than discarding links.
/// Real passwords and script keys can't be cloned, so copied accounts have none
/// and can't log in when the server checks credentials. account_passwords maps
/// a HumanUser login or ApiUser script name to a replacement password or key,
/// or "*" to one for every copied account; named accounts take precedence.
/// They are stored as salted hashes. Unmatched names print warnings.
/// Set download_files=True to store downloaded files in SQLite (with a 64 MiB
/// limit per file), or file_storage to download them into a new or empty
/// directory without a size limit. These options are mutually exclusive.
/// Pass sudo_as_login to act as another Shotgun user when authenticating to the
/// source server.
/// The file can contain sensitive site data; protect it accordingly. The server
/// loads the schema; find/find_one and mutation support are partial.
#[cfg_attr(feature = "stub-gen", pyo3_stub_gen::derive::gen_stub_pyfunction)]
#[pyfunction]
#[pyo3(signature = (server, output, *, script_name=None, api_key=None, login=None, password=None, sudo_as_login=None, all_data=false, all_data_for_real=false, entity_types=None, skip_entity_types=None, include_retired=false, account_passwords=None, download_files=false, file_storage=None))]
#[allow(
    clippy::too_many_arguments,
    reason = "The Python API exposes credentials, data selection, and file storage as keywords"
)]
fn clone_schema(
    py: Python<'_>,
    server: String,
    output: String,
    script_name: Option<String>,
    api_key: Option<String>,
    login: Option<String>,
    password: Option<String>,
    sudo_as_login: Option<String>,
    all_data: bool,
    all_data_for_real: bool,
    entity_types: Option<Vec<String>>,
    skip_entity_types: Option<Vec<String>>,
    include_retired: bool,
    account_passwords: Option<std::collections::BTreeMap<String, String>>,
    download_files: bool,
    file_storage: Option<String>,
) -> PyResult<()> {
    if download_files && file_storage.is_some() {
        return Err(PyValueError::new_err(
            "download_files and file_storage cannot be combined",
        ));
    }
    let credentials =
        schema_clone::credentials(script_name, api_key, login, password, sudo_as_login)
            .map_err(PyValueError::new_err)?;
    let account_passwords = AccountPasswords::new(account_passwords.unwrap_or_default())
        .map_err(PyValueError::new_err)?;
    let selection = schema_clone::DataSelection::from_options(
        all_data,
        all_data_for_real,
        entity_types,
        skip_entity_types,
    )
    .map_err(PyValueError::new_err)?;
    let warnings = py
        .detach(|| {
            schema_clone::clone_schema_with_files(
                &server,
                std::path::Path::new(&output),
                &credentials,
                &selection,
                include_retired,
                &account_passwords,
                download_files || file_storage.is_some(),
                file_storage.as_deref().map(std::path::Path::new),
            )
        })
        .map_err(|error| PyRuntimeError::new_err(error.to_string()))?;
    for warning in warnings {
        eprintln!("Warning: {warning}");
    }
    Ok(())
}

/// Stop all Python-started servers and join their threads to clean up at exit.
///
/// Request every shutdown before waiting, and report failures after all threads
/// have been joined so one failed server does not prevent cleanup of the others.
#[pyfunction]
fn _shutdown_servers(py: Python<'_>) -> PyResult<()> {
    py.detach(|| {
        let servers = std::mem::take(
            &mut *SERVERS
                .lock()
                .map_err(|error| PyRuntimeError::new_err(error.to_string()))?,
        );
        let mut threads = Vec::with_capacity(servers.len());
        for server in servers {
            // A closed receiver means the server has already exited; join reports its result.
            let _ = server.shutdown.send(());
            threads.push(server.thread);
        }
        let mut first_error = None;
        for thread in threads {
            let result = match thread.join() {
                Ok(result) => result.map_err(pyo3::PyErr::from),
                Err(_) => Err(PyRuntimeError::new_err("fake-sg server thread panicked")),
            };
            if let Err(error) = result {
                first_error.get_or_insert(error);
            }
        }
        match first_error {
            Some(error) => Err(error),
            None => Ok(()),
        }
    })
}

/// Expose the Python API and shared usage docs so callers can start servers with cleanup.
#[pymodule]
fn fake_sg(module: &Bound<'_, PyModule>) -> PyResult<()> {
    module.add("__doc__", PYTHON_MODULE_DOC)?;
    module.add_function(wrap_pyfunction!(start_server, module)?)?;
    module.add_function(wrap_pyfunction!(clone_schema, module)?)?;
    let shutdown = wrap_pyfunction!(_shutdown_servers, module)?;
    module
        .py()
        .import("atexit")?
        .call_method1("register", (shutdown,))?;
    Ok(())
}
