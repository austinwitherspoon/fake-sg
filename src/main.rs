use axum::{Router, routing::get};

fn app() -> Router {
    Router::new().route("/", get(|| async { "Server running" }))
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let listener = tokio::net::TcpListener::bind("0.0.0.0:3000").await?;
    println!("fake-sg listening on {}", listener.local_addr()?);
    axum::serve(listener, app()).await?;
    Ok(())
}
