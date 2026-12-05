//! Create, copy, rename, reset, and remove stored permission roles.
//!
//! These are the storage steps behind the permission page's role editing
//! endpoints. They only change the permission tables; the web layer keeps
//! the matching `PermissionRuleSet` records and user links in step.

use rusqlite::{Connection, OptionalExtension, params};

use crate::schema;

/// A stored role's identity.
pub(crate) struct Role {
    /// The role's ID, which is also its `PermissionRuleSet` record ID.
    pub set_id: i64,
    /// `HumanUser` or `ApiUser`.
    pub entity_type: String,
    /// The role's unique code.
    pub code: String,
    /// Whether the role is a read-only default template.
    pub is_default: bool,
}

/// Read a role's identity from a row of `set_id, entity_type, code, is_default`.
fn role_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Role> {
    Ok(Role {
        set_id: row.get(0)?,
        entity_type: row.get(1)?,
        code: row.get(2)?,
        is_default: row.get(3)?,
    })
}

/// Find a stored role, active or template, by ID.
pub(crate) fn by_id(connection: &Connection, set_id: i64) -> schema::Result<Option<Role>> {
    Ok(connection
        .query_row(
            "SELECT set_id, entity_type, code, is_default FROM _fake_sg_permission_roles
             WHERE set_id = ?1",
            [set_id],
            role_from_row,
        )
        .optional()?)
}

/// Find a stored role, active or template, by code.
pub(crate) fn by_code(connection: &Connection, code: &str) -> schema::Result<Option<Role>> {
    Ok(connection
        .query_row(
            "SELECT set_id, entity_type, code, is_default FROM _fake_sg_permission_roles
             WHERE code = ?1 ORDER BY is_default, set_id LIMIT 1",
            [code],
            role_from_row,
        )
        .optional()?)
}

/// Return the largest stored role ID, or 0.
pub(crate) fn max_set_id(connection: &Connection) -> schema::Result<i64> {
    Ok(connection.query_row(
        "SELECT COALESCE(MAX(set_id), 0) FROM _fake_sg_permission_roles",
        [],
        |row| row.get(0),
    )?)
}

/// Insert a new active role without rules.
pub(crate) fn insert(
    connection: &Connection,
    role: &Role,
    display_name: Option<&str>,
    description: Option<&str>,
    parent_set_id: Option<i64>,
) -> schema::Result<()> {
    connection.execute(
        "INSERT INTO _fake_sg_permission_roles
            (set_id, entity_type, is_default, code, display_name, description, parent_set_id, payload)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, '{}')",
        params![
            role.set_id,
            role.entity_type,
            role.is_default,
            role.code,
            display_name,
            description,
            parent_set_id
        ],
    )?;
    Ok(())
}

/// Copy every rule of one role into another under new IDs.
///
/// IDs follow the role's listed order (rule type, parameters, denials before
/// allows), as the source numbers copies, so a copied same-level conflict keeps
/// its denial first.
pub(crate) fn copy_rules(connection: &Connection, from: i64, to: i64) -> schema::Result<()> {
    let next: i64 = connection.query_row(
        "SELECT COALESCE(MAX(id), 0) + 1 FROM _fake_sg_permission_rules",
        [],
        |row| row.get(0),
    )?;
    connection.execute(
        "INSERT INTO _fake_sg_permission_rules
            (id, set_id, rule_type, allow, parameter_1, parameter_2, parameter_3, parameter_4,
             retrieve_value, payload)
         SELECT ?1 + ROW_NUMBER() OVER (
                    ORDER BY rule_type,
                             parameter_1 IS NULL, parameter_1, parameter_2 IS NULL, parameter_2,
                             parameter_3 IS NULL, parameter_3, parameter_4 IS NULL, parameter_4,
                             allow, id
                ) - 1, ?2, rule_type, allow,
                parameter_1, parameter_2, parameter_3, parameter_4, retrieve_value, payload
         FROM _fake_sg_permission_rules WHERE set_id = ?3",
        params![next, to, from],
    )?;
    Ok(())
}

/// Remove all of a role's rules.
pub(crate) fn delete_rules(connection: &Connection, set_id: i64) -> schema::Result<()> {
    connection.execute(
        "DELETE FROM _fake_sg_permission_rules WHERE set_id = ?1",
        [set_id],
    )?;
    Ok(())
}

/// Remove a role and its rules.
pub(crate) fn delete(connection: &Connection, set_id: i64) -> schema::Result<()> {
    delete_rules(connection, set_id)?;
    connection.execute(
        "DELETE FROM _fake_sg_permission_roles WHERE set_id = ?1",
        [set_id],
    )?;
    Ok(())
}

/// Change a role's display name and, when given, its description.
pub(crate) fn rename(
    connection: &Connection,
    set_id: i64,
    display_name: Option<&str>,
    description: Option<Option<&str>>,
) -> schema::Result<()> {
    connection.execute(
        "UPDATE _fake_sg_permission_roles SET display_name = ?1 WHERE set_id = ?2",
        params![display_name, set_id],
    )?;
    if let Some(description) = description {
        connection.execute(
            "UPDATE _fake_sg_permission_roles SET description = ?1 WHERE set_id = ?2",
            params![description, set_id],
        )?;
    }
    Ok(())
}

/// Delete one rule by ID, from any role; tell whether it existed.
pub(crate) fn delete_rule(connection: &Connection, id: i64) -> schema::Result<bool> {
    Ok(connection.execute("DELETE FROM _fake_sg_permission_rules WHERE id = ?1", [id])? > 0)
}

/// Tell whether any stored role uses a code.
pub(crate) fn code_taken(connection: &Connection, code: &str) -> schema::Result<bool> {
    Ok(connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM _fake_sg_permission_roles WHERE code = ?1)",
        [code],
        |row| row.get(0),
    )?)
}
