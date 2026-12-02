//! Generate the public Python typing stub from Rust API declarations and docs.
//!
//! Run this before rebuilding the Python library after changing its public API.

/// Write the Python stub so editors get current types and docs without manual copies.
fn main() -> pyo3_stub_gen::Result<()> {
    fake_sg_core::python_stub_info()?.generate()
}
