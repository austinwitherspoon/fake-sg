//! Standalone entry point for running fake-sg without Python.
//!
//! Start the shared Axum server on port 3000 with `cargo run`.

use fake_sg_core::app;

/// Run the server on port 3000 so it can be used without a Python session.
///
/// Return startup or serving errors so the process reports failures to the user.
#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let listener = tokio::net::TcpListener::bind("0.0.0.0:3000").await?;
    println!("fake-sg listening on {}", listener.local_addr()?);
    axum::serve(listener, app()).await?;
    Ok(())
}
