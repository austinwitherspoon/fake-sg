//! Implement `shotgun_api3` 3.11's read-only permission group methods.
//!
//! Callers with the `set_permissions` rule can inspect every role; others only
//! their own. The descriptions themselves come from `permissions::groups`.
//! The reference site is older than these methods, so the fault text is
//! fake-sg's own, with the documented meaning.

use rusqlite::Connection;
use serde_json::{Value, json};

use crate::{
    database::Database,
    permissions::{self, groups},
    schema::Schema,
};

use super::{
    fault::{Fault, FaultKind},
    identity::Claim,
    permissions::ReadPermissions,
    read::{ReadError, ReadResult, fault},
};

/// What a caller may inspect.
struct Viewer {
    /// The caller's own role, or `None` when permissions don't apply to the caller.
    role: Option<Value>,
    /// Whether the caller sees every role.
    sees_all: bool,
}

/// Work out what the caller may inspect.
fn viewer(schema: &Schema, connection: &Connection, claim: Option<&Claim>) -> ReadResult<Viewer> {
    super::write::initialize_actor(schema, connection, claim)?;
    Ok(match ReadPermissions::load(schema, connection)? {
        None => Viewer {
            role: None,
            sees_all: true,
        },
        Some(permissions) => Viewer {
            sees_all: permissions.allows("set_permissions")?,
            role: Some(permissions.role().clone()),
        },
    })
}

/// Read which kind of role is wanted: the caller's own kind unless one is given.
fn role_type<'a>(
    method: &str,
    params: Option<&'a Value>,
    claim: Option<&Claim>,
) -> ReadResult<&'a str> {
    match params.and_then(|params| params.get("permission_rule_set_entity_type")) {
        None | Some(Value::Null) => Ok(claim.map_or("HumanUser", Claim::kind)),
        Some(Value::String(kind)) if matches!(kind.as_str(), "HumanUser" | "ApiUser") => Ok(kind),
        Some(value) => Err(fault(format!(
            "API {method}() 'permission_rule_set_entity_type' must be HumanUser or ApiUser:\n{}",
            super::read::ruby_value(value)
        ))),
    }
}

/// Load the active roles of one kind that the caller may inspect.
fn visible_roles(
    connection: &Connection,
    role_type: &str,
    viewer: &Viewer,
) -> ReadResult<Vec<Value>> {
    let Some(catalog) = permissions::load(connection, role_type)? else {
        return Ok(Vec::new());
    };
    let own = viewer.role.as_ref().and_then(|role| role.get("set_id"));
    Ok(catalog["permission_rule_sets"]
        .as_object()
        .into_iter()
        .flat_map(|roles| roles.values())
        .filter(|role| viewer.sees_all || role.get("set_id") == own)
        .cloned()
        .collect())
}

/// Handle `schema_permission_group_read`: list roles, or the one with a given code.
pub(super) fn group_read(
    schema: &Schema,
    database: &Database,
    params: Option<&Value>,
    claim: Option<&Claim>,
) -> ReadResult<Value> {
    let mut connection = database.open_read_only()?;
    let connection = connection.transaction()?;
    let viewer = viewer(schema, &connection, claim)?;
    let kind = role_type("schema_permission_group_read", params, claim)?;
    let code = params
        .and_then(|params| params.get("permission_group_code"))
        .filter(|code| !code.is_null());
    Ok(visible_roles(&connection, kind, &viewer)?
        .iter()
        .filter(|role| code.is_none_or(|code| role.get("code") == Some(code)))
        .map(|role| groups::describe(role, kind))
        .collect())
}

/// Report a role that doesn't exist, or that the caller may not inspect.
fn group_not_found(method: &str, code: &Value) -> ReadError {
    let detail = format!(
        "Permission group {} not found.",
        super::read::ruby_value(code)
    );
    ReadError::Structured(Box::new(Fault {
        code: 104,
        omit_rpc_code: false,
        message: format!("API {method}() {detail}"),
        summary: Some("Not Found".to_owned()),
        field: None,
        detail: Some(detail),
        kind: FaultKind::NotFound,
    }))
}

/// Handle `schema_permission_entity_read`, or the field version with `fields`.
pub(super) fn access_read(
    schema: &Schema,
    database: &Database,
    params: Option<&Value>,
    claim: Option<&Claim>,
    fields: bool,
) -> ReadResult<Value> {
    let method = if fields {
        "schema_permission_field_read"
    } else {
        "schema_permission_entity_read"
    };
    let empty = json!({});
    let params = params.unwrap_or(&empty);
    let mut connection = database.open_read_only()?;
    let connection = connection.transaction()?;
    let viewer = viewer(schema, &connection, claim)?;
    let kind = role_type(method, Some(params), claim)?;
    let preferences = crate::preferences::SitePreferences::load(&connection)?;
    let entity = super::schema_ops::require_entity_type(schema, &preferences, method, params)?;
    let code = params.get("permission_group_code").unwrap_or(&Value::Null);
    let roles = visible_roles(&connection, kind, &viewer)?;
    let role = roles
        .iter()
        .find(|role| role.get("code") == Some(code))
        .ok_or_else(|| group_not_found(method, code))?;
    Ok(if fields {
        let limited = viewer.role.as_ref().filter(|_| !viewer.sees_all);
        groups::field_permissions(role, kind, entity, schema, limited)
    } else {
        groups::entity_permissions(role, kind, entity)
    })
}
