//! PyO3 bindings that let Python sessions own background Rust servers.
//!
//! This module manages server threads and shutdown hooks. The exported Python
//! module has separate, user-facing documentation in `PYTHON_MODULE_DOC`.

use std::{
    io,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, RwLock,
        atomic::{AtomicU64, Ordering},
    },
    thread::{self, JoinHandle},
};

use pyo3::{
    exceptions::{PyFileExistsError, PyImportError, PyRuntimeError, PyValueError},
    prelude::*,
    types::PyDict,
};
use tokio::sync::oneshot;

mod dbapi;

use dbapi::{Autocommit, PyCursor, PyDatabase};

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

start_server returns a ServerInfo with the server's url, port, and database
file (None when the site is in memory). ServerInfo.db() opens a DB-API 2.0
connection to the database the server is using, with sqlite3.Connection's API
and transaction settings, including sqlite3.connect()'s default transaction
control; call commit() (or use "with db:") before the server can see changes.
ServerInfo.sg() builds a shotgun_api3.Shotgun for the server when shotgun_api3
is installed; with no credentials it logs in as "fake-sg" with password
"fake-sg", which only works while authentication is off.

Usage:
    from fake_sg import start_server

    server = start_server()  # bundled empty site, script "fake-sg" / "secret"
    sg = server.sg()  # needs shotgun_api3
    project = sg.create("Project", {"name": "Demo"})
    db = server.db()
    db.execute("SELECT name FROM Project").fetchall()  # [("Demo",)]
    with db:  # commits on success, rolls back on error
        db.execute("UPDATE Project SET name = ?", ("Renamed",))

    server = start_server("schema.sqlite")
    server.url, server.port, server.file  # "http://127.0.0.1:PORT", PORT, path
    ephemeral = start_server("schema.sqlite", in_memory=True)  # file is None
    directory = start_server("schema.sqlite", file_storage="uploads")
    secure = start_server("schema.sqlite", authentication=True)
    secure.sg(login="artist", password="their-password")
    subscriptions = start_server("schema.sqlite", user_subscriptions=True)
    strict = start_server("schema.sqlite", create_with_ids=False)
    strict.shutdown()  # Or let Python exit stop it.
    with start_server("schema.sqlite") as scoped:  # Stopped when the block ends.
        scoped.sg().find("Project", [])

    from fake_sg import clone_schema
    clone_schema(source_url, "schema.sqlite", login=login, password=password)
    clone_schema(source_url, "all.sqlite", login=login, password=password,
                 all_data=True, account_passwords={"*": "test-password"})
    clone_schema(source_url, "files.sqlite", login=login, password=password,
                 all_data=True, download_files=True)
    clone_schema(source_url, "files.sqlite", login=login, password=password,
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
#[cfg(feature = "stub-gen")]
pyo3_stub_gen::module_variable!("fake_sg", "apilevel", String);
#[cfg(feature = "stub-gen")]
pyo3_stub_gen::module_variable!("fake_sg", "threadsafety", i32);
#[cfg(feature = "stub-gen")]
pyo3_stub_gen::module_variable!("fake_sg", "paramstyle", String);
#[cfg(feature = "stub-gen")]
pyo3_stub_gen::module_variable!("fake_sg", "LEGACY_TRANSACTION_CONTROL", i64);

/// A running server thread and how to stop it.
struct Server {
    /// Matches the ServerInfo that started it, so shutdown() stops only this one.
    id: u64,
    /// Requests a graceful shutdown when sent or dropped.
    shutdown: oneshot::Sender<()>,
    /// The thread serving requests; joining it reports how the server ended.
    thread: JoinHandle<io::Result<()>>,
}

/// Servers still running, stopped by ServerInfo.shutdown() or at Python exit.
static SERVERS: Mutex<Vec<Server>> = Mutex::new(Vec::new());

/// Source of unique server ids.
static NEXT_SERVER_ID: AtomicU64 = AtomicU64::new(0);

/// Ask `server` to stop and return its thread for joining.
///
/// A closed receiver means the server already exited; joining still reports why.
fn request_stop(server: Server) -> JoinHandle<io::Result<()>> {
    let _ = server.shutdown.send(());
    server.thread
}

/// Wait for a server thread to finish and report how the server ended.
fn join(thread: JoinHandle<io::Result<()>>) -> PyResult<()> {
    match thread.join() {
        Ok(result) => result.map_err(PyErr::from),
        Err(_) => Err(PyRuntimeError::new_err("fake-sg server thread panicked")),
    }
}

/// A running fake-sg server: where to reach it and its database.
///
/// start_server() returns one. The server keeps running until Python exits.
///
/// db() opens a DB-API 2.0 connection to the database the server is using,
/// with the same API, exceptions, and transaction settings as
/// sqlite3.connect(). It is the only way to reach an in-memory site's
/// database, because Python's sqlite3 module links a different SQLite library.
/// The server sees only committed changes, and waits up to five seconds for
/// this connection's locks before failing with "database is locked".
/// sg() returns a shotgun_api3.Shotgun connected to the server, and copy()
/// starts another server on a snapshot of this one's database. shutdown()
/// stops the server before Python exits; using the ServerInfo as a context
/// manager ("with start_server() as server:") calls it when the block ends.
#[cfg_attr(feature = "stub-gen", pyo3_stub_gen::derive::gen_stub_pyclass)]
#[pyclass(module = "fake_sg", frozen)]
struct ServerInfo {
    /// Base URL for clients, such as "http://127.0.0.1:8080"; pass it to
    /// shotgun_api3.Shotgun as base_url.
    #[pyo3(get)]
    url: String,
    /// The port the server listens on, on all network interfaces.
    #[pyo3(get)]
    port: u16,
    /// Absolute path of the SQLite file the server reads and writes, or None
    /// when the site lives in memory (in_memory=True or no database).
    #[pyo3(get)]
    file: Option<String>,
    /// The server's database, for db() to connect to.
    database: Database,
    /// The options the server started with, which copy() reuses.
    options: ServerOptions,
    /// Identifies this server's entry in SERVERS for shutdown().
    id: u64,
}

#[cfg_attr(feature = "stub-gen", pyo3_stub_gen::derive::gen_stub_pymethods)]
#[pymethods]
impl ServerInfo {
    /// Open a new DB-API 2.0 connection to the server's database.
    ///
    /// It works like sqlite3.connect(): autocommit and isolation_level mean what
    /// they mean there (Python 3.12+), with the same defaults. By default
    /// (LEGACY_TRANSACTION_CONTROL) a transaction begins before INSERT, UPDATE,
    /// DELETE, or REPLACE and lasts until commit() or rollback(); pass False to
    /// always keep a transaction open, or True to commit every statement. The
    /// server does not see uncommitted changes and waits up to five seconds for
    /// this connection's locks; see fake_sg.Database.
    #[pyo3(signature = (autocommit=Autocommit::Legacy, isolation_level=Some(String::new())))]
    fn db(
        &self,
        py: Python<'_>,
        autocommit: Autocommit,
        isolation_level: Option<String>,
    ) -> PyResult<PyDatabase> {
        py.detach(|| PyDatabase::open(&self.database, autocommit, isolation_level))
    }

    /// Return a shotgun_api3.Shotgun connected to this server.
    ///
    /// Takes the same arguments as shotgun_api3.Shotgun except base_url, which
    /// is this server's url. With no script_name, api_key, login, password, or
    /// session_token, log in as "fake-sg" with password "fake-sg" (shotgun_api3
    /// rejects an empty password before sending a request). That only
    /// works while authentication is off, when a login with no HumanUser record
    /// gets full permissions. Raise ImportError if shotgun_api3 is not installed;
    /// fake-sg does not depend on it.
    #[pyo3(signature = (script_name=None, api_key=None, convert_datetimes_to_utc=true, http_proxy=None, connect=true, ca_certs=None, login=None, password=None, sudo_as_login=None, session_token=None, auth_token=None))]
    #[allow(
        clippy::too_many_arguments,
        reason = "Mirrors shotgun_api3.Shotgun's keyword arguments"
    )]
    fn sg<'py>(
        &self,
        py: Python<'py>,
        script_name: Option<String>,
        api_key: Option<String>,
        convert_datetimes_to_utc: bool,
        http_proxy: Option<String>,
        connect: bool,
        ca_certs: Option<String>,
        mut login: Option<String>,
        mut password: Option<String>,
        sudo_as_login: Option<String>,
        session_token: Option<String>,
        auth_token: Option<String>,
    ) -> PyResult<ShotgunClient<'py>> {
        let shotgun = py
            .import("shotgun_api3")
            .map_err(|error| {
                if !error.is_instance_of::<PyImportError>(py) {
                    return error;
                }
                let missing = PyImportError::new_err(
                    "ServerInfo.sg() needs shotgun_api3, which fake-sg does not depend on; \
                     install it with `pip install shotgun-api3`",
                );
                missing.set_cause(py, Some(error));
                missing
            })?
            .getattr("Shotgun")?;
        let has_credentials = [&script_name, &api_key, &login, &password, &session_token]
            .iter()
            .any(|value| value.is_some());
        if !has_credentials {
            login = Some(DEFAULT_LOGIN.to_owned());
            password = Some(DEFAULT_PASSWORD.to_owned());
        }
        let arguments = PyDict::new(py);
        arguments.set_item("convert_datetimes_to_utc", convert_datetimes_to_utc)?;
        arguments.set_item("connect", connect)?;
        for (name, value) in [
            ("script_name", script_name),
            ("api_key", api_key),
            ("http_proxy", http_proxy),
            ("ca_certs", ca_certs),
            ("login", login),
            ("password", password),
            ("sudo_as_login", sudo_as_login),
            ("session_token", session_token),
            ("auth_token", auth_token),
        ] {
            if let Some(value) = value {
                arguments.set_item(name, value)?;
            }
        }
        shotgun
            .call((&self.url,), Some(&arguments))
            .map(ShotgunClient)
    }

    /// Start a new server on a copy of this server's current database.
    ///
    /// Copy the database into a new SQLite file at path, which must not exist,
    /// or into memory when path is None, and return the new server's
    /// ServerInfo. The copy is a consistent snapshot of committed data; later
    /// changes to either server do not affect the other. It uses this server's
    /// authentication, user_subscriptions, and create_with_ids options and
    /// listens on port (a free port when None or 0).
    ///
    /// File bytes stored in SQLite are copied with the database. If this
    /// server keeps them in a file_storage directory, pass file_storage: a new
    /// or empty directory to copy them into, since the copy cannot share them.
    #[pyo3(signature = (path=None, port=None, *, file_storage=None))]
    fn copy(
        &self,
        py: Python<'_>,
        path: Option<PathBuf>,
        port: Option<u16>,
        file_storage: Option<PathBuf>,
    ) -> PyResult<ServerInfo> {
        py.detach(|| {
            if let Some(path) = &path
                && path.exists()
            {
                return Err(PyFileExistsError::new_err(format!(
                    "copy destination already exists: {}",
                    path.display()
                )));
            }
            let mut options = self.options.clone();
            options.file_storage = match (&self.options.file_storage, file_storage) {
                (FileStorage::Sqlite, None) => FileStorage::Sqlite,
                (FileStorage::Sqlite, Some(_)) => {
                    return Err(PyValueError::new_err(
                        "this server stores file bytes in SQLite, so they are copied \
                         with the database; file_storage applies only when the server \
                         uses a storage directory",
                    ));
                }
                (FileStorage::Directory(_), None) => {
                    return Err(PyValueError::new_err(
                        "this server stores file bytes in a directory; pass \
                         file_storage, a new or empty directory to copy them into",
                    ));
                }
                (storage @ FileStorage::Directory(_), Some(destination)) => {
                    storage.copy_to(&destination)?
                }
            };
            let (database, file) = match &path {
                Some(path) => {
                    let database = self.database.copy_to_file(path).map_err(runtime_error)?;
                    (database, Some(display_path(path)?))
                }
                None => (self.database.copy_in_memory().map_err(runtime_error)?, None),
            };
            let schema =
                Schema::load_connection(&mut database.open_read_write().map_err(runtime_error)?)
                    .map_err(runtime_error)?;
            serve(schema, database, file, options, port)
        })
    }

    /// Stop the server and wait until it has finished its open requests.
    ///
    /// The port is free once this returns. Calling it again, or after Python
    /// began exiting, does nothing. Connections from db() keep working, since
    /// the database outlives the server; an in-memory database lasts until
    /// this ServerInfo and those connections are gone. Raise an exception if
    /// the server ended with an error.
    fn shutdown(&self, py: Python<'_>) -> PyResult<()> {
        py.detach(|| {
            let server = {
                let mut servers = SERVERS
                    .lock()
                    .map_err(|error| PyRuntimeError::new_err(error.to_string()))?;
                let index = servers.iter().position(|server| server.id == self.id);
                index.map(|index| servers.swap_remove(index))
            };
            server.map_or(Ok(()), |server| join(request_stop(server)))
        })
    }

    /// Return this ServerInfo, so "with start_server(...) as server:" stops
    /// the server when the block ends.
    fn __enter__(slf: Py<Self>) -> Py<Self> {
        slf
    }

    /// Shut the server down at the end of a with block; never suppress the
    /// block's exception.
    #[pyo3(signature = (exc_type, exc_value, traceback))]
    fn __exit__(
        &self,
        py: Python<'_>,
        exc_type: Option<&Bound<'_, PyAny>>,
        exc_value: Option<&Bound<'_, PyAny>>,
        traceback: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<bool> {
        let _ = (exc_type, exc_value, traceback);
        self.shutdown(py)?;
        Ok(false)
    }

    /// Show the server's url and file.
    fn __repr__(&self, py: Python<'_>) -> PyResult<String> {
        let url = self.url.as_str().into_pyobject(py)?.repr()?;
        let file = self.file.as_deref().into_pyobject(py)?.repr()?;
        Ok(format!(
            "ServerInfo(url={url}, port={}, file={file})",
            self.port
        ))
    }
}

/// A shotgun_api3.Shotgun returned by ServerInfo.sg(), typed as such in the stub.
#[derive(IntoPyObject)]
struct ShotgunClient<'py>(Bound<'py, PyAny>);

#[cfg(feature = "stub-gen")]
impl pyo3_stub_gen::PyStubType for ShotgunClient<'_> {
    /// Name shotgun_api3.Shotgun as the type, importing shotgun_api3 in the stub.
    fn type_output() -> pyo3_stub_gen::TypeInfo {
        pyo3_stub_gen::TypeInfo::with_module("shotgun_api3.Shotgun", "shotgun_api3".into())
    }
}

/// Login ServerInfo.sg() uses when it is given no credentials.
const DEFAULT_LOGIN: &str = "fake-sg";

/// Placeholder password ServerInfo.sg() uses when it is given no credentials.
/// Any password works while authentication is off, but shotgun_api3 refuses
/// to send an empty one.
const DEFAULT_PASSWORD: &str = "fake-sg";

/// Start a background web server so Python tests and other containers can share it.
///
/// Load the existing SQLite database's schema into memory and return a
/// ServerInfo with the server's url, port, and database file.
/// If database is None, print a notice and use the bundled empty site: a
/// standard schema with no records except statuses and the "fake-sg" script
/// (ApiUser) with key "secret". It is always an in-memory copy, so changes are
/// never saved.
/// If port is None or 0, choose a free port; otherwise
/// use the requested port. Bind on all network interfaces before returning so
/// callers can connect immediately. Raise a Python exception if loading or startup fails.
/// Keep the server running until ServerInfo.shutdown() or normal Python exit.
/// "with start_server(...) as server:" shuts it down when the block ends.
///
/// By default any password or script key is accepted for any login or script
/// name. Set authentication=True to require a password or key matching the
/// salted hash stored for an active account. Session tokens from
/// get_session_token() are checked and expire either way.
/// Set file_storage to a directory to keep upload bytes there without a size
/// limit; otherwise SQLite stores them with a 64 MiB limit.
/// user_subscriptions_read() and user_subscriptions_create() fail with
/// "Not Found", as on a site without subscription management. Set
/// user_subscriptions=True to store subscriptions locally instead, as hashes
/// keyed by user ID like Shotgun 8.91: {"42": "subscription name"}.
/// create() accepts an "id" field for a new record when no record of that type,
/// active or retired, already has it; set create_with_ids=False to reject it as
/// read only, like the reference server.
/// Set in_memory=True to load the on-disk database into an isolated, ephemeral
/// in-memory copy so mutations never modify the source file.
///
/// ServerInfo.db() opens a DB-API 2.0 connection to the database the server
/// uses, and ServerInfo.copy() starts another server on a snapshot of it.
/// ServerInfo.sg() returns a shotgun_api3.Shotgun for the server; without
/// credentials it logs in as "fake-sg" with password "fake-sg", which fails when
/// authentication=True.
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
) -> PyResult<ServerInfo> {
    py.detach(|| {
        let mut file = None;
        let (schema, database) = match database {
            Some(database) => {
                let database_path = Path::new(&database);
                let schema = Schema::load(database_path).map_err(runtime_error)?;
                let database = if in_memory {
                    Database::in_memory(database_path).map_err(runtime_error)?
                } else {
                    file = Some(display_path(database_path)?);
                    Database::file(database_path.canonicalize()?)
                };
                (schema, database)
            }
            None => {
                eprintln!("{}", default_site::MESSAGE);
                default_site::load().map_err(runtime_error)?
            }
        };
        let file_storage = match file_storage {
            Some(path) => FileStorage::directory(Path::new(&path)).map_err(runtime_error)?,
            None => FileStorage::default(),
        };
        let options = ServerOptions {
            authentication,
            file_storage,
            user_subscriptions,
            create_with_ids,
        };
        serve(schema, database, file, options, port)
    })
}

/// Convert a startup failure into a Python RuntimeError with its message.
fn runtime_error(error: impl std::fmt::Display) -> PyErr {
    PyRuntimeError::new_err(error.to_string())
}

/// Return `path` as an absolute path string for ServerInfo.file.
fn display_path(path: &Path) -> io::Result<String> {
    Ok(std::path::absolute(path)?.to_string_lossy().into_owned())
}

/// Start a server for `schema` and `database` on a background thread.
///
/// Bind before returning so callers can connect at once, and register the
/// thread for shutdown at Python exit. Call without the GIL.
fn serve(
    schema: Schema,
    database: Database,
    file: Option<String>,
    options: ServerOptions,
    port: Option<u16>,
) -> PyResult<ServerInfo> {
    let schema = Arc::new(RwLock::new(schema));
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
    let served = database.clone();
    let served_options = options.clone();
    let thread = thread::Builder::new()
        .name(format!("fake-sg-{port}"))
        .spawn(move || {
            runtime.block_on(async {
                axum::serve(listener, app(schema, served, served_options))
                    .with_graceful_shutdown(async {
                        // Dropping the sender also requests shutdown.
                        let _ = receiver.await;
                    })
                    .await
            })
        })?;
    let id = NEXT_SERVER_ID.fetch_add(1, Ordering::Relaxed);
    servers.push(Server {
        id,
        shutdown,
        thread,
    });
    Ok(ServerInfo {
        url: format!("http://127.0.0.1:{port}"),
        port,
        file,
        database,
        options,
        id,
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
        // Ask every server to stop before waiting, so they shut down together.
        let threads: Vec<_> = servers.into_iter().map(request_stop).collect();
        let mut first_error = None;
        for thread in threads {
            if let Err(error) = join(thread) {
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
    module.add_class::<ServerInfo>()?;
    module.add_class::<PyDatabase>()?;
    module.add_class::<PyCursor>()?;
    dbapi::add_exceptions(module)?;
    module.add("apilevel", "2.0")?;
    module.add("threadsafety", 2)?;
    module.add("paramstyle", "qmark")?;
    module.add(
        "LEGACY_TRANSACTION_CONTROL",
        dbapi::LEGACY_TRANSACTION_CONTROL,
    )?;
    let shutdown = wrap_pyfunction!(_shutdown_servers, module)?;
    module
        .py()
        .import("atexit")?
        .call_method1("register", (shutdown,))?;
    Ok(())
}
