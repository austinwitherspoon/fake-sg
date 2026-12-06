//! Render REST fault envelopes without changing JSON-RPC errors.

use axum::{
    http::{StatusCode, header},
    response::{IntoResponse, Response},
};
use serde_json::{Value, json};

use crate::shotgun_api::fault::{Fault, FaultKind};

/// One REST error and the response details required by the source protocol.
#[derive(Debug)]
pub(super) struct RestError {
    pub status: StatusCode,
    pub code: i64,
    pub title: String,
    pub source: Value,
    pub detail: Value,
    /// An explicit ID, including JSON null, or None to generate a random ID.
    pub id: Option<Value>,
    /// Whether the source associates this CRUD failure with an event UUID.
    pub crud_error_uuid: bool,
}

impl RestError {
    /// Render a JSON error, reporting random-number failures as internal errors.
    pub fn render(self, content_type: &'static str, head: bool) -> Response {
        let id = match self.id {
            Some(id) => id,
            None => match crate::credentials::random_token() {
                Ok(id) => json!(id),
                Err(error) => {
                    eprintln!("REST error ID generation failed: {error}");
                    return StatusCode::INTERNAL_SERVER_ERROR.into_response();
                }
            },
        };
        let meta = if self.crud_error_uuid {
            match super::token::new_uuid() {
                Ok(uuid) => json!({"crud_error_uuid": uuid}),
                Err(error) => {
                    eprintln!("REST CRUD error UUID generation failed: {error}");
                    return StatusCode::INTERNAL_SERVER_ERROR.into_response();
                }
            }
        } else {
            Value::Null
        };
        let body = json!({
            "errors": [{
                "id": id, "status": self.status.as_u16(), "code": self.code,
                "title": self.title, "source": self.source, "detail": self.detail, "meta": meta,
            }]
        });
        let mut response = (
            self.status,
            [(header::CONTENT_TYPE, content_type)],
            body.to_string(),
        )
            .into_response();
        if head {
            *response.body_mut() = axum::body::Body::empty();
        }
        response
    }
}

impl From<Fault> for RestError {
    /// Translate structured operation faults while preserving their REST details.
    fn from(fault: Fault) -> Self {
        let status = match fault.kind {
            FaultKind::NotFound => StatusCode::NOT_FOUND,
            FaultKind::Auth => StatusCode::UNAUTHORIZED,
            FaultKind::Validation
            | FaultKind::Crud
            | FaultKind::CrudWithUuid
            | FaultKind::Unclassified => StatusCode::BAD_REQUEST,
        };
        let (source, detail) = match fault.field {
            Some(field) => (json!({field: fault.detail}), Value::Null),
            None if matches!(fault.kind, FaultKind::NotFound) => (Value::Null, json!(fault.detail)),
            None if matches!(fault.kind, FaultKind::Auth) => (Value::Null, json!(fault.detail)),
            None if matches!(fault.kind, FaultKind::Crud | FaultKind::CrudWithUuid) => {
                (Value::Null, json!(fault.detail))
            }
            None => (json!({}), json!(fault.detail)),
        };
        let code = match fault.kind {
            FaultKind::Validation => 103,
            FaultKind::Crud | FaultKind::CrudWithUuid => 104,
            FaultKind::NotFound => fault.code,
            FaultKind::Auth => 102,
            FaultKind::Unclassified => fault.code,
        };
        Self {
            status,
            code,
            title: fault.summary.unwrap_or(fault.message),
            source,
            detail,
            id: None,
            crud_error_uuid: matches!(fault.kind, FaultKind::CrudWithUuid),
        }
    }
}

/// Return the reference's generic unknown-route fault with a fresh error ID.
pub(super) fn not_found(content_type: &'static str, head: bool) -> Response {
    RestError {
        status: StatusCode::NOT_FOUND,
        code: 103,
        title: "Not Found".into(),
        source: Value::Null,
        detail: Value::Null,
        id: None,
        crud_error_uuid: false,
    }
    .render(content_type, head)
}

/// Return the 404 for an entity path that names no routable entity type.
///
/// The reference echoes the path segment exactly as the client sent it.
#[allow(
    dead_code,
    reason = "REST entity routes resolve their paths in the read mapping"
)]
pub(super) fn unknown_entity_type(segment: &str) -> RestError {
    RestError {
        status: StatusCode::NOT_FOUND,
        code: 103,
        title: "Not Found".into(),
        source: Value::Null,
        detail: json!(format!("Entity type '{segment}' does not exist.")),
        id: None,
        crud_error_uuid: false,
    }
}

/// Render the reference's generic server failure with a matching request ID.
pub(super) fn server_error(content_type: &'static str) -> Response {
    let id = match crate::credentials::random_token() {
        Ok(id) => id,
        Err(error) => {
            eprintln!("REST error ID generation failed: {error}");
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };
    RestError {
        status: StatusCode::INTERNAL_SERVER_ERROR,
        code: 100,
        title: "Shotgun Server Error".into(),
        source: Value::Null,
        detail: json!(format!(
            "Please contact your Shotgun administrator, or contact Shotgun support at: https://knowledge.autodesk.com/contact-support. Please pass on the following information so we can trace what happened: Request: {id} Event: ."
        )),
        id: Some(json!(id)),
        crud_error_uuid: false,
    }
    .render(content_type, false)
}

#[cfg(test)]
mod tests {
    //! Check structured fault conversion and unusual REST error IDs.

    use super::*;

    /// Preserve a validation field's detail in the REST source object.
    #[test]
    fn structured_faults_keep_transport_details() {
        let error = RestError::from(Fault {
            code: 104,
            omit_rpc_code: false,
            message: "RPC message".into(),
            summary: Some("REST title".into()),
            field: Some("Asset.code".into()),
            detail: Some("invalid".into()),
            kind: FaultKind::Validation,
        });
        assert_eq!(error.status, StatusCode::BAD_REQUEST);
        assert_eq!(error.code, 103);
        assert_eq!(error.title, "REST title");
        assert_eq!(error.source, json!({"Asset.code": "invalid"}));
        assert_eq!(error.detail, Value::Null);
    }

    /// Echo the requested entity path in the reference's unknown-type 404.
    #[test]
    fn unknown_entity_type_echoes_the_path() {
        let error = unknown_entity_type("nopes");
        assert_eq!(error.status, StatusCode::NOT_FOUND);
        assert_eq!(error.code, 103);
        assert_eq!(error.title, "Not Found");
        assert_eq!(error.source, Value::Null);
        assert_eq!(error.detail, json!("Entity type 'nopes' does not exist."));
    }

    /// CRUD failures use code 104 and a null source even if the RPC code differs.
    #[test]
    fn crud_fault_uses_reference_envelope() {
        let error = RestError::from(Fault {
            code: 103,
            omit_rpc_code: false,
            message: "API read() CRUD ERROR #10: Read failed for entity type [Task]".into(),
            summary: Some("Read failed for entity type [Task]".into()),
            field: None,
            detail: None,
            kind: FaultKind::Crud,
        });
        assert_eq!(error.status, StatusCode::BAD_REQUEST);
        assert_eq!(error.code, 104);
        assert_eq!(error.title, "Read failed for entity type [Task]");
        assert_eq!(error.source, Value::Null);
        assert_eq!(error.detail, Value::Null);
    }

    /// Include a version-one UUID only on CRUD errors that carry one at the source.
    #[tokio::test]
    async fn crud_metadata_matches_fault_classification() {
        for (kind, has_uuid) in [(FaultKind::Crud, false), (FaultKind::CrudWithUuid, true)] {
            let response = RestError::from(Fault {
                code: 104,
                omit_rpc_code: false,
                message: "RPC message".into(),
                summary: Some("REST title".into()),
                field: None,
                detail: None,
                kind,
            })
            .render("application/json", false);
            let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            let body: Value = serde_json::from_slice(&bytes).unwrap();
            let error = &body["errors"][0];
            assert_eq!(error["code"], 104);
            assert_eq!(error["source"], Value::Null);
            if has_uuid {
                let uuid = error["meta"]["crud_error_uuid"].as_str().unwrap();
                assert_eq!(uuid.len(), 36);
                assert_eq!(&uuid[14..15], "1");
                assert!(matches!(&uuid[19..20], "8" | "9" | "a" | "b"));
                assert_eq!(uuid.matches('-').count(), 4);
            } else {
                assert_eq!(error["meta"], Value::Null);
            }
        }
    }

    /// Keep each missing record's source-specific code and top-level detail.
    #[test]
    fn missing_record_fault_keeps_detail() {
        for (code, detail) in [
            (103, "Note: 12 not found"),
            (104, "Entity of type [Note] with id=12 does not exist."),
        ] {
            let error = RestError::from(Fault {
                code,
                omit_rpc_code: false,
                message: "RPC missing".into(),
                summary: Some("Not Found".into()),
                field: None,
                detail: Some(detail.into()),
                kind: FaultKind::NotFound,
            });
            assert_eq!(error.status, StatusCode::NOT_FOUND);
            assert_eq!(error.code, code);
            assert_eq!(error.source, Value::Null);
            assert_eq!(error.detail, detail);
        }
    }

    /// Preserve null and fixed upload signature IDs rather than generating one.
    #[tokio::test]
    async fn explicit_ids_are_rendered() {
        for id in [Value::Null, json!(1)] {
            let response = RestError {
                status: StatusCode::BAD_REQUEST,
                code: 103,
                title: "error".into(),
                source: Value::Null,
                detail: Value::Null,
                id: Some(id.clone()),
                crud_error_uuid: false,
            }
            .render("application/json", false);
            let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            let body: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(body["errors"][0]["id"], id);
        }
    }

    /// Keep the generic failure's request ID consistent with its error ID.
    #[tokio::test]
    async fn server_error_uses_matching_request_id() {
        let response = server_error("application/json; charset=utf-8");
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        let error = &body["errors"][0];
        let id = error["id"].as_str().unwrap();
        assert_eq!(error["code"], 100);
        assert_eq!(error["source"], Value::Null);
        assert!(
            error["detail"]
                .as_str()
                .unwrap()
                .contains(&format!("Request: {id} Event: ."))
        );
    }
}
