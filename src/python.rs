//! PyO3 bindings that let Python sessions own background Rust servers.
//!
//! This module manages server threads and shutdown hooks. The exported Python
//! module has separate, user-facing documentation in `PYTHON_MODULE_DOC`.

use std::{
    io,
    sync::Mutex,
    thread::{self, JoinHandle},
};

use pyo3::{exceptions::PyRuntimeError, prelude::*};
use tokio::sync::oneshot;

use crate::app;

/// Shared Python usage documentation for runtime help and generated typing stubs.
const PYTHON_MODULE_DOC: &str = r#"Run shared fake-sg test servers from Python.

This module starts Rust web servers so Python tests and other containers can
use the same test session. Shotgun API routes are stubs; SQLite and Shotgun
behavior are not implemented yet.

Usage:
    from fake_sg import start_server

    port = start_server()
    url = f"http://127.0.0.1:{port}/"

Pass port=3000 to use a specific port. Omitted ports and port 0 choose a free
port. Servers listen on all network interfaces and run in background threads.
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
/// Return the bound port. If port is None or 0, choose a free port; otherwise
/// use the requested port. Bind on all network interfaces before returning so
/// callers can connect immediately. Raise a Python exception if startup fails.
/// Keep the server running until normal Python exit, when it is shut down.
#[cfg_attr(feature = "stub-gen", pyo3_stub_gen::derive::gen_stub_pyfunction)]
#[pyfunction]
#[pyo3(signature = (port=None))]
fn start_server(py: Python<'_>, port: Option<u16>) -> PyResult<u16> {
    py.detach(|| -> io::Result<u16> {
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
                    axum::serve(listener, app())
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
    .map_err(pyo3::PyErr::from)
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
    let shutdown = wrap_pyfunction!(_shutdown_servers, module)?;
    module
        .py()
        .import("atexit")?
        .call_method1("register", (shutdown,))?;
    Ok(())
}
