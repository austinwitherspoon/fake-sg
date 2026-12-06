//! Render generic REST faults without changing JSON-RPC error envelopes.

use axum::{
    http::{StatusCode, header},
    response::{IntoResponse, Response},
};
use serde_json::json;

/// Return the reference's generic unknown-route fault with a fresh error ID.
pub(super) fn not_found(content_type: &'static str, head: bool) -> Response {
    let id = match crate::credentials::random_token() {
        Ok(id) => id,
        Err(error) => {
            eprintln!("REST error ID generation failed: {error}");
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };
    let body = json!({
        "errors": [{
            "id": id, "status": 404, "code": 103, "title": "Not Found",
            "source": null, "detail": null, "meta": null,
        }]
    });
    let mut response = (
        StatusCode::NOT_FOUND,
        [(header::CONTENT_TYPE, content_type)],
        body.to_string(),
    )
        .into_response();
    if head {
        *response.body_mut() = axum::body::Body::empty();
    }
    response
}
