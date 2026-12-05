//! stub

/// Stub.
pub(super) fn activity_stream(
    _schema: &crate::schema::Schema,
    _path: &std::path::Path,
    _params: Option<&serde_json::Value>,
    _claim: Option<&super::identity::Claim>,
) -> super::read::ReadResult<serde_json::Value> {
    Err(super::read::fault("not implemented"))
}
