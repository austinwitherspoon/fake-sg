//! HTTP entry points used by the Python `shotgun_api3` client.
//!
//! These routes only report that their behavior is not implemented. Direct
//! cloud uploads and arbitrary attachment URLs are supplied at runtime by the
//! server or caller, so they do not have a fixed Shotgun route to register.
//! The Python client sends all fixed `/upload` POST requests through
//! `Shotgun._send_form`.

use axum::{
    Router,
    http::{Method, StatusCode, Uri, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};

/// Register the client's fixed server routes so both server entry points share them.
pub fn routes() -> Router {
    Router::new()
        .route("/api3/json", post(json_rpc))
        .route("/upload/share_thumbnail", post(share_thumbnail))
        .route("/upload/api_link_file", post(link_file))
        .route("/upload/publish_thumbnail", post(publish_thumbnail))
        .route("/upload/upload_file", post(upload_file))
        .route("/upload/api_get_upload_link_info", post(upload_link_info))
        .route(
            "/upload/api_get_upload_link_for_part",
            post(upload_part_link),
        )
        .route(
            "/upload/api_complete_multipart_upload",
            post(complete_multipart_upload),
        )
        .route("/upload/get_thumbnail_url", get(thumbnail_url))
        .route("/file_serve/attachment/{id}", get(download_attachment))
        .fallback(prefixed_json_rpc)
}

/// Return an explicit HTTP error until a Shotgun endpoint is implemented.
fn not_implemented() -> (StatusCode, &'static str) {
    (
        StatusCode::NOT_IMPLEMENTED,
        "Shotgun API endpoint is not implemented",
    )
}

/// Handle JSON-RPC requests carrying a `method_name` and parameters.
///
/// `Shotgun._call_rpc` uses this single endpoint for `info`, `find`/`find_one`
/// (`read`), `summarize`, `create`, `update`, `delete`, `revive`, `batch`,
/// `work_schedule_read`, `work_schedule_update`, `export_page`, `follow`,
/// `unfollow`, `followers`, `following`, `schema_entity_read`, `schema_read`,
/// `schema_field_read`, `schema_field_create`, `schema_field_update`,
/// `schema_field_delete`, `update_project_last_accessed` (RPC
/// `update_project_last_accessed_by_current_user`), `note_thread_read` (RPC
/// `note_thread_contents`), `text_search` (RPC `query_display_name_cache`),
/// `activity_stream_read` (RPC `activity_stream`), `nav_expand`,
/// `nav_search_string`/`nav_search_entity` (RPC `nav_search`),
/// `get_session_token`, `preferences_read`, `user_subscriptions_read`, and
/// `user_subscriptions_create`. `authenticate_human_user` calls `find_one`;
/// `Shotgun.__init__`, `server_info`, and `server_caps` can trigger `info`.
/// Attachment authentication and thumbnail uploads can also trigger
/// `get_session_token`, `find_one`, or other calls indirectly.
async fn json_rpc() -> (StatusCode, &'static str) {
    // TODO: Decode, authenticate, dispatch, and encode Shotgun JSON-RPC calls.
    not_implemented()
}

/// Support the client's optional base URL path while preserving ordinary 404s.
///
/// `Config.set_server_params` appends `api3/json` to a base URL ending in a
/// path. All JSON-RPC callers documented on `json_rpc` can use that path.
async fn prefixed_json_rpc(method: Method, uri: Uri) -> Response {
    if uri.path().ends_with("/api3/json") {
        if method == Method::POST {
            json_rpc().await.into_response()
        } else {
            (StatusCode::METHOD_NOT_ALLOWED, [(header::ALLOW, "POST")]).into_response()
        }
    } else {
        StatusCode::NOT_FOUND.into_response()
    }
}

/// Share an existing or newly uploaded thumbnail between entities.
///
/// Used by `Shotgun.share_thumbnail`, including filmstrip thumbnails. If a
/// source file is supplied, that method first uses the upload routes.
async fn share_thumbnail() -> (StatusCode, &'static str) {
    // TODO: Link the source thumbnail to the requested entities.
    not_implemented()
}

/// Link a completed cloud upload to an Attachment and its target entity.
///
/// Used by `Shotgun._upload_to_storage`, reached through `upload`,
/// `upload_thumbnail`, `upload_filmstrip_thumbnail`, `share_thumbnail`, and
/// thumbnail uploads triggered by `create` or `update`.
async fn link_file() -> (StatusCode, &'static str) {
    // TODO: Create and link the Attachment for the uploaded storage object.
    not_implemented()
}

/// Upload and publish a thumbnail directly to the Shotgun server.
///
/// Used by `Shotgun._upload_to_sg` through `upload`, `upload_thumbnail`,
/// `upload_filmstrip_thumbnail`, `share_thumbnail`, and thumbnail uploads
/// triggered by `create` or `update`.
async fn publish_thumbnail() -> (StatusCode, &'static str) {
    // TODO: Accept the thumbnail form and attach the uploaded image.
    not_implemented()
}

/// Upload an attachment directly to the Shotgun server.
///
/// Used by `Shotgun._upload_to_sg` through `upload` for non-thumbnail files.
async fn upload_file() -> (StatusCode, &'static str) {
    // TODO: Accept the file form and create its Attachment.
    not_implemented()
}

/// Request cloud-storage upload information for a file or thumbnail.
///
/// Used by `Shotgun._get_attachment_upload_info` via `_upload_to_storage` and
/// `upload`; `upload_thumbnail`, `upload_filmstrip_thumbnail`,
/// `share_thumbnail`, `create`, and `update` can reach it for thumbnails.
async fn upload_link_info() -> (StatusCode, &'static str) {
    // TODO: Provide upload information for single-part and multipart uploads.
    not_implemented()
}

/// Request the storage URL for one part of a multipart upload.
///
/// Used by `Shotgun._get_upload_part_link` via `_multipart_upload_file_to_storage`,
/// `_upload_to_storage`, and `upload`; thumbnail uploads via `upload_thumbnail`,
/// `upload_filmstrip_thumbnail`, `share_thumbnail`, `create`, and `update` can
/// also reach it when their files require multipart upload.
async fn upload_part_link() -> (StatusCode, &'static str) {
    // TODO: Provide an upload URL for the requested multipart part.
    not_implemented()
}

/// Complete a multipart cloud-storage upload.
///
/// Used by `Shotgun._complete_multipart_upload` via
/// `_multipart_upload_file_to_storage`, `_upload_to_storage`, and `upload`;
/// `upload_thumbnail`, `upload_filmstrip_thumbnail`, `share_thumbnail`,
/// `create`, and `update` can also reach it for thumbnail uploads.
async fn complete_multipart_upload() -> (StatusCode, &'static str) {
    // TODO: Finalize the uploaded parts using the supplied part identifiers.
    not_implemented()
}

/// Look up a thumbnail URL for clients talking to older Shotgun servers.
///
/// `Shotgun._build_thumb_url` is called by `_parse_records` from `find` and
/// `find_one`, `create`, `update`, `batch`, `update_project_last_accessed`,
/// `note_thread_read`, `text_search`, and `activity_stream_read`. Other
/// methods such as `authenticate_human_user` can reach it through `find_one`.
async fn thumbnail_url() -> (StatusCode, &'static str) {
    // TODO: Return the legacy thumbnail URL response for the requested entity.
    not_implemented()
}

/// Download an Attachment using its server-side ID.
///
/// `Shotgun.get_attachment_download_url` constructs this path for an
/// Attachment ID or entity link, and `download_attachment` requests it.
/// A caller-supplied attachment URL may instead point elsewhere.
async fn download_attachment() -> (StatusCode, &'static str) {
    // TODO: Authenticate and serve the requested Attachment.
    not_implemented()
}
