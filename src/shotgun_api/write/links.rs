//! Read and reconcile routed multi-entity fields through their Connection rows.

use rusqlite::Transaction;
use serde_json::Value;

use super::{
    entity_hash, fault, illegal_link, initialize_id_sequence, is_api_entity, link_type_error,
    next_id, playlist_lock_state, touch_updated_at, validate_cross_project_link,
};
use crate::shotgun_api::read::ReadError;
use crate::{
    preferences::SitePreferences,
    schema::{self, Field, FieldType, Schema},
};

/// Read the active `(entity_type, entity_id)` targets of a routed multi-entity field.
pub(in crate::shotgun_api) fn read_multi_links(
    schema: &Schema,
    transaction: &Transaction<'_>,
    owner: &str,
    owner_id: i64,
    field_name: &str,
) -> Result<Option<Vec<(String, i64)>>, ReadError> {
    let Some(field) = schema
        .entities
        .get(owner)
        .and_then(|entity| entity.fields.get(field_name))
    else {
        return Ok(None);
    };
    if !matches!(field.data_type, FieldType::MultiEntity(_)) {
        return Ok(None);
    }
    let route = crate::shotgun_api::read::multi_route(schema, owner, field_name, field)?;
    let has_retirement: bool = transaction.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='_fake_sg_retired_entities')",
        [],
        |row| row.get(0),
    )?;
    let source_type = schema::quote(route.source_type);
    let source_id = schema::quote(route.source_id);
    let target_type = schema::quote(route.target_type);
    let target_id = schema::quote(route.target_id);
    let visibility = if has_retirement {
        crate::shotgun_api::read::connection_visibility(&route, "c")
    } else {
        String::new()
    };
    let active_connection = if has_retirement {
        " AND NOT EXISTS (SELECT 1 FROM _fake_sg_retired_entities r WHERE r.entity_type = ?3 AND r.entity_id = c.id)"
    } else {
        " AND ?3 IS NOT NULL"
    };
    let source = crate::shotgun_api::read::route_source(&route);
    let mut statement = transaction.prepare(&format!(
        "SELECT c.{target_type}, c.{target_id} FROM {source} c \
         WHERE c.{source_type} = ?1 AND c.{source_id} = ?2{active_connection}{visibility}"
    ))?;
    let rows = statement
        .query_map((owner, owner_id, route.join), |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(Some(rows))
}

/// Reconcile a routed multi-entity field without replacing unchanged Connection rows.
#[allow(clippy::too_many_arguments)]
pub(super) fn update_multi(
    schema: &Schema,
    transaction: &Transaction<'_>,
    owner: &str,
    owner_id: i64,
    field: &schema::Field,
    entry: &Value,
    method: &str,
    prefs: &SitePreferences,
    owner_project_id: Option<i64>,
    permissions: Option<&crate::shotgun_api::permissions::ReadPermissions>,
) -> Result<bool, ReadError> {
    let field_name = entry
        .get("field_name")
        .and_then(Value::as_str)
        .ok_or_else(|| fault("Mutation field name must be a string"))?;
    if !matches!(field.data_type, FieldType::MultiEntity(_)) {
        return Err(fault("Not a multi-entity field"));
    }
    let mode = entry
        .get("multi_entity_update_mode")
        .map_or(Some("set"), Value::as_str)
        .filter(|mode| matches!(*mode, "set" | "add" | "remove"))
        .ok_or_else(|| {
            fault(format!(
                "API {method}() invalid/missing string 'multi_entity_update_mode':\n{}",
                crate::shotgun_api::read::ruby_value(entry)
            ))
        })?;
    let value = entry
        .get("value")
        .ok_or_else(|| fault("Mutation field value is missing"))?;
    let links = value.as_array().ok_or_else(|| {
        crate::shotgun_api::fault::invalid_field_type(
            method, owner, field_name, "[Array]", "[Array]", value,
        )
    })?;
    let has_retirement: bool = transaction.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='_fake_sg_retired_entities')",
        [],
        |row| row.get(0),
    )?;
    let visibility_clock = if permissions.is_some() && !links.is_empty() {
        Some(transaction.query_row("SELECT datetime('now')", [], |row| row.get::<_, String>(0))?)
    } else {
        None
    };
    let mut desired = std::collections::BTreeSet::new();
    for link in links {
        let (kind, id) = entity_hash(schema, method, link)?;
        if let Some(detail) = link_type_error(method, owner, field_name, field, kind, false)? {
            return Err(crate::shotgun_api::fault::crud_failure(
                "update",
                5,
                format!("Update failed for [{owner}.{field_name}]: {detail}"),
            ));
        }
        if id <= 0 {
            return Err(illegal_link(owner, field_name));
        }
        let exists: bool = transaction.query_row(
            &format!(
                "SELECT EXISTS(SELECT 1 FROM {} WHERE id = ?1)",
                schema::quote(kind)
            ),
            [id],
            |row| row.get(0),
        )?;
        let retired = has_retirement && transaction.query_row(
            "SELECT EXISTS(SELECT 1 FROM _fake_sg_retired_entities WHERE entity_type = ?1 AND entity_id = ?2)",
            (kind, id),
            |row| row.get::<_, bool>(0),
        )?;
        if !exists || retired {
            return Err(illegal_link(owner, field_name));
        }
        if let (Some(permissions), Some(clock)) = (permissions, &visibility_clock)
            && !permissions.record_visible(schema, transaction, kind, id, clock, has_retirement)?
        {
            return Err(illegal_link(owner, field_name));
        }
        desired.insert((kind.to_owned(), id));
    }
    let route = crate::shotgun_api::read::multi_route(schema, owner, field_name, field)?;
    let table = schema::quote(route.join);
    if route.reverse_columns.is_none() {
        initialize_id_sequence(transaction, route.join)?;
    } else if desired.iter().any(|(kind, _)| kind != route.join) {
        return Err(illegal_link(owner, field_name));
    }
    let source_type = schema::quote(route.source_type);
    let source_id = schema::quote(route.source_id);
    let target_type = schema::quote(route.target_type);
    let target_id = schema::quote(route.target_id);
    let visibility = if has_retirement {
        crate::shotgun_api::read::connection_visibility(&route, "c")
    } else {
        String::new()
    };
    let active_connection = if has_retirement {
        " AND NOT EXISTS (SELECT 1 FROM _fake_sg_retired_entities r WHERE r.entity_type = ?3 AND r.entity_id = c.id)"
    } else {
        " AND ?3 IS NOT NULL"
    };
    let source = crate::shotgun_api::read::route_source(&route);
    let mut statement = transaction.prepare(&format!(
        "SELECT c.id, c.{target_type}, c.{target_id}, (1 {visibility}) FROM {source} c WHERE c.{source_type} = ?1 AND c.{source_id} = ?2{active_connection}"
    ))?;
    let rows = statement
        .query_map((owner, owner_id, route.join), |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, bool>(3)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    drop(statement);
    let mut existing = std::collections::BTreeMap::new();
    for (id, kind, target, visible) in rows {
        if existing.insert((kind, target), (id, visible)).is_some() {
            return Err(fault(format!(
                "Duplicate connection for {owner}.{field_name}"
            )));
        }
    }
    let mut changed = false;
    if mode != "add" {
        for (link, (id, visible)) in &existing {
            let remove = if mode == "set" {
                !desired.contains(link)
            } else {
                desired.contains(link)
            };
            if remove && *visible {
                if let Some((kind, target)) = route.reverse_columns {
                    // Phases unlinked here are destroyed once their events are logged.
                    transaction.execute(
                        &format!(
                            "UPDATE {table} SET {} = NULL, {} = NULL WHERE id = ?1",
                            schema::quote(kind),
                            schema::quote(target)
                        ),
                        [id],
                    )?;
                    touch_updated_at(&schema.entities[route.join], transaction, route.join, *id)?;
                } else {
                    if prefs.generate_events_on_join_model_deletion()
                        && is_api_entity(schema, route.join)
                    {
                        let conn_project = crate::shotgun_api::event_log::entity_project_id(
                            schema,
                            transaction,
                            owner,
                            owner_id,
                        )?;
                        crate::shotgun_api::event_log::log_join_model_deletion(
                            schema,
                            transaction,
                            route.join,
                            *id,
                            owner,
                            owner_id,
                            field_name,
                            &link.0,
                            link.1,
                            conn_project,
                        )?;
                    }
                    transaction.execute(&format!("DELETE FROM {table} WHERE id = ?1"), [id])?;
                }
                changed = true;
            }
        }
    }
    if mode == "remove"
        && route.join == "Phase"
        && let Some((kind_column, id_column)) = route.reverse_columns
    {
        // The source destroys the named Phases even when another Project has them.
        for (_, id) in desired.iter().filter(|link| !existing.contains_key(link)) {
            transaction.execute(
                &format!(
                    "UPDATE {table} SET {} = NULL, {} = NULL WHERE id = ?1",
                    schema::quote(kind_column),
                    schema::quote(id_column)
                ),
                [id],
            )?;
        }
    }
    if mode != "remove" {
        let enforce_polymorphic = prefs.enforce_type_validation_polymorphic_multi_entities_fields();
        let check_projects = prefs.enable_projects_checks_on_entity_field_updates();
        for (kind, id) in &desired {
            if !existing.contains_key(&(kind.clone(), *id)) {
                if enforce_polymorphic
                    && let Some(detail) =
                        link_type_error(method, owner, field_name, field, kind, true)?
                {
                    return Err(crate::shotgun_api::fault::crud_failure(
                        "update",
                        5,
                        format!("Update failed for [{owner}.{field_name}]: {detail}"),
                    ));
                }
                if check_projects {
                    validate_cross_project_link(
                        schema,
                        transaction,
                        owner,
                        owner_project_id,
                        field_name,
                        kind,
                        *id,
                    )?;
                }
            }
            if existing.contains_key(&(kind.clone(), *id)) {
                continue;
            }
            if owner == "Version"
                && kind == "Playlist"
                && let Some(playlist) = schema.entities.get("Playlist")
                && let Some((true, code)) = playlist_lock_state(playlist, transaction, *id)?
            {
                return Err(crate::shotgun_api::fault::crud_failure(
                    method,
                    104,
                    format!(
                        "The Playlist {code} is locked, so no new Version can be connected to it."
                    ),
                ));
            }
            if let Some((kind_column, id_column)) = route.reverse_columns {
                transaction.execute(
                    &format!(
                        "UPDATE {table} SET {} = ?1, {} = ?2 WHERE id = ?3",
                        schema::quote(kind_column),
                        schema::quote(id_column)
                    ),
                    (owner, owner_id, id),
                )?;
                touch_updated_at(&schema.entities[route.join], transaction, route.join, *id)?;
            } else {
                let connection_id = next_id(transaction, route.join)?;
                transaction.execute(
                    &format!("INSERT INTO {table} (id, {source_type}, {source_id}, {target_type}, {target_id}) VALUES (?1, ?2, ?3, ?4, ?5)"),
                    rusqlite::params![connection_id, owner, owner_id, kind, id],
                )?;
                if route.join == "TaskDependency" {
                    crate::shotgun_api::dependency::initialize_connection(
                        schema,
                        transaction,
                        connection_id,
                    )?;
                }
                if (route.join.ends_with("Connection")
                    || matches!(route.join, "NoteLink" | "TaskDependency"))
                    && schema
                        .entities
                        .get(route.join)
                        .is_some_and(|entity| entity.javascript_schema.is_some())
                {
                    let conn_project = crate::shotgun_api::event_log::entity_project_id(
                        schema,
                        transaction,
                        owner,
                        owner_id,
                    )?;
                    crate::shotgun_api::event_log::log_entity_new(
                        schema,
                        transaction,
                        route.join,
                        connection_id,
                        conn_project,
                    )?;
                }
            }
            changed = true;
        }
    }
    Ok(changed)
}

/// Tell whether a multi-entity field lists records that point back at its owner.
///
/// Such a field stores nothing itself: changing it changes the listed records.
pub(in crate::shotgun_api) fn is_reverse_link(
    schema: &Schema,
    owner: &str,
    field_name: &str,
    field: &Field,
) -> Result<bool, ReadError> {
    Ok(
        crate::shotgun_api::read::multi_route(schema, owner, field_name, field)?
            .reverse_columns
            .is_some(),
    )
}
