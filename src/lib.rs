//! Shared web routes for the standalone server and Python extension.
//!
//! Keeping the router here gives both entry points the same server behavior.

use axum::{Router, routing::get};

#[cfg(feature = "python")]
mod python;

/// Build the web routes so standalone and Python servers use the same behavior.
pub fn app() -> Router {
    Router::new().route("/", get(|| async { "Server running" }))
}

/// Gather the Python API metadata so the generator can write types and docs from Rust.
#[cfg(feature = "stub-gen")]
pub fn python_stub_info() -> pyo3_stub_gen::Result<pyo3_stub_gen::StubInfo> {
    pyo3_stub_gen::StubInfo::from_pyproject_toml(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("pyproject.toml"),
    )
}
