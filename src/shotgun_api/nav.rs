//! stub

/// Stub.
pub(super) fn nav_expand(
    _schema: &crate::schema::Schema,
    _path: &std::path::Path,
    _params: Option<&serde_json::Value>,
    _claim: Option<&super::identity::Claim>,
) -> super::read::ReadResult<serde_json::Value> {
    Err(super::read::fault("not implemented"))
}

/// Stub.
pub(super) fn nav_search(
    _schema: &crate::schema::Schema,
    _path: &std::path::Path,
    _params: Option<&serde_json::Value>,
    _claim: Option<&super::identity::Claim>,
) -> super::read::ReadResult<serde_json::Value> {
    Err(super::read::fault("not implemented"))
}
