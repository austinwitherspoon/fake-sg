//! Fetch source records and store their values in the cloned SQLite database.

use std::{
    collections::{BTreeMap, BTreeSet},
    io,
};

use rusqlite::{Transaction, params_from_iter, types::Value as SqlValue};
use serde_json::{Map, Value, json};

use crate::schema::{self, Entity, FieldStorage, FieldType, Schema};

use super::{ApiFault, CloneProgress, Source, connections, is_computed, is_stored_query_field};

/// An entity identity as returned by the source API.
type Link = (String, i64);
/// Connection endpoint names and their corresponding entity identities.
type Edge = (String, Link, String, Link);

/// Routing through two named entity-reference fields in a connection table.
#[derive(Clone)]
struct Route {
    join: String,
    source: String,
    target: String,
    symmetric: bool,
}

/// Collected connection records and relationship payloads for a single clone.
struct Edges<'a> {
    routes: &'a BTreeMap<(String, String), Route>,
    layouts: &'a BTreeMap<String, BTreeSet<(String, String)>>,
    single_reverses: &'a BTreeSet<(String, String)>,
    inferred: BTreeMap<String, BTreeSet<Edge>>,
    direct: BTreeMap<String, BTreeMap<Edge, i64>>,
    unresolved: BTreeMap<(String, String), BTreeSet<Link>>,
}

/// Active or retired record visibility requested from Shotgun during cloning.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RecordState {
    Active,
    Retired,
}

impl RecordState {
    /// Return the Shotgun wire `return_only` string for this state.
    fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Retired => "retired",
        }
    }

    /// Return whether records in this state are retired.
    fn is_retired(self) -> bool {
        self == Self::Retired
    }
}

/// A validated source record carrying its positive ID and JSON object map.
struct ValidatedRecord<'a> {
    id: i64,
    fields: &'a serde_json::Map<String, Value>,
}

/// Collect connection routes that schema inference could identify unambiguously.
fn routes(schema: &Schema) -> schema::Result<BTreeMap<(String, String), Route>> {
    let mut routes = BTreeMap::new();
    for (entity_name, entity) in &schema.entities {
        for (name, field) in &entity.fields {
            let FieldType::MultiEntity(metadata) = &field.data_type else {
                continue;
            };
            let (Some(join), Some(source), Some(target)) = (
                metadata.inferred_connection()?,
                metadata.inferred_source_field()?,
                metadata.inferred_target_field()?,
            ) else {
                continue;
            };
            let self_key = format!("{entity_name}.{name}");
            let symmetric = metadata
                .javascript_inverse_associations()?
                .is_some_and(|peers| peers.contains(&self_key.as_str()));
            routes.insert(
                (entity_name.clone(), name.clone()),
                Route {
                    join: join.to_owned(),
                    source: source.to_owned(),
                    target: target.to_owned(),
                    symmetric,
                },
            );
        }
    }
    Ok(routes)
}

/// Group connection routes by their physical endpoint fields.
fn layouts(
    routes: &BTreeMap<(String, String), Route>,
) -> BTreeMap<String, BTreeSet<(String, String)>> {
    let mut layouts: BTreeMap<String, BTreeSet<(String, String)>> = BTreeMap::new();
    for route in routes.values() {
        let pair = if route.source < route.target {
            (route.source.clone(), route.target.clone())
        } else {
            (route.target.clone(), route.source.clone())
        };
        layouts.entry(route.join.clone()).or_default().insert(pair);
    }
    layouts
}

/// Initialize retirement tracking and connection constraints for an empty clone.
pub(super) fn initialize_empty(schema: &Schema, database: &Transaction<'_>) -> schema::Result<()> {
    ensure_connection_constraints(schema, database)
}

/// Create the retirement catalog used by cloned and newly created records.
fn create_retirement_catalog(database: &Transaction<'_>) -> schema::Result<()> {
    database.execute_batch(
        "CREATE TABLE IF NOT EXISTS _fake_sg_retired_entities (
            entity_type TEXT NOT NULL, entity_id INTEGER NOT NULL,
            PRIMARY KEY (entity_type, entity_id)
        );
        CREATE TABLE IF NOT EXISTS _fake_sg_retirement_times (
            entity_type TEXT NOT NULL, entity_id INTEGER NOT NULL, retired_at INTEGER NOT NULL,
            PRIMARY KEY (entity_type, entity_id)
        );",
    )?;
    Ok(())
}

/// Record when each cloned retired record was retired, using the source event log.
///
/// Shotgun's API hides `retirement_date`, but every retirement logs a
/// `Shotgun_{Type}_Retirement` event whose `meta.retirement_date` holds it to
/// the second. Project revival restores project records retired in that same
/// second, so storing these times lets `revive()` restore records that were
/// retired with their Project before the clone. The event's entity reads as
/// null while the record is retired, so events are found by type and matched
/// on `meta`; the latest event wins because a revived record may have been
/// retired again. Records whose events were trimmed keep no time. A source
/// that refuses event log reads produces a warning instead of times.
fn copy_retirement_times(
    source: &Source,
    database: &Transaction<'_>,
    warnings: &mut Vec<String>,
) -> schema::Result<()> {
    let mut retired: BTreeMap<String, BTreeSet<i64>> = BTreeMap::new();
    {
        let mut statement =
            database.prepare("SELECT entity_type, entity_id FROM _fake_sg_retired_entities")?;
        let rows = statement.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
        for row in rows {
            let (kind, id): (String, i64) = row?;
            retired.entry(kind).or_default().insert(id);
        }
    }
    let kinds: Vec<&String> = retired.keys().collect();
    if !kinds.is_empty() {
        source.report(CloneProgress::Status {
            message: "Copying retirement times...",
        });
    }
    let mut latest: BTreeMap<(String, i64), (i64, i64)> = BTreeMap::new();
    for chunk in kinds.chunks(50) {
        let event_types: Vec<String> = chunk
            .iter()
            .map(|kind| format!("Shotgun_{kind}_Retirement"))
            .collect();
        let request = json!({
            "type": "EventLogEntry",
            "return_fields": ["event_type", "meta"],
            "filters": {"logical_operator": "and", "conditions": [
                {"path": "event_type", "relation": "in", "values": event_types}
            ]},
            "return_only": "active"
        });
        let events = match source.read_all(&request, "EventLogEntry") {
            Ok(events) => events,
            Err(error) if error.downcast_ref::<ApiFault>().is_some() => {
                warnings.push(format!(
                    "EventLogEntry could not be read ({error}); revive() can't restore records retired with their Project before the clone"
                ));
                return Ok(());
            }
            Err(error) => return Err(error),
        };
        for event in events {
            let (Some(event_id), Some(meta)) = (
                event.get("id").and_then(Value::as_i64),
                event.get("meta").filter(|meta| {
                    meta.get("type").and_then(Value::as_str) == Some("entity_retirement")
                }),
            ) else {
                continue;
            };
            let (Some(kind), Some(id), Some(date)) = (
                meta.get("entity_type").and_then(Value::as_str),
                meta.get("entity_id").and_then(Value::as_i64),
                meta.get("retirement_date").and_then(Value::as_str),
            ) else {
                continue;
            };
            if event.get("event_type").and_then(Value::as_str)
                != Some(format!("Shotgun_{kind}_Retirement").as_str())
                || !retired.get(kind).is_some_and(|ids| ids.contains(&id))
            {
                continue;
            }
            let Ok(time) = chrono::NaiveDateTime::parse_from_str(date, "%Y-%m-%d %H:%M:%S UTC")
            else {
                continue;
            };
            let key = (kind.to_owned(), id);
            if latest.get(&key).is_none_or(|(seen, _)| *seen < event_id) {
                latest.insert(key, (event_id, time.and_utc().timestamp()));
            }
        }
    }
    for ((kind, id), (_, time)) in latest {
        database.execute(
            "INSERT OR REPLACE INTO _fake_sg_retirement_times (entity_type, entity_id, retired_at)
             VALUES (?1, ?2, ?3)",
            (kind, id, time),
        )?;
    }
    Ok(())
}

/// Put endpoint names in a stable order without losing their direction or roles.
fn edge(source: &str, mut a: Link, target: &str, mut b: Link, symmetric: bool) -> Edge {
    let (source, target) = if source < target {
        (source, target)
    } else {
        std::mem::swap(&mut a, &mut b);
        (target, source)
    };
    if symmetric && a > b {
        std::mem::swap(&mut a, &mut b);
    }
    (source.to_owned(), a, target.to_owned(), b)
}

/// Extract an identity from a validated entity reference.
fn link(value: &Value) -> schema::Result<Link> {
    match reference(value)? {
        (SqlValue::Text(kind), SqlValue::Integer(id)) => Ok((kind, id)),
        _ => Err(io::Error::other("expected a non-null entity reference").into()),
    }
}

/// Include exposed connection types when both endpoint types are in the selected set.
fn selected_types(
    schema: &Schema,
    routes: &BTreeMap<(String, String), Route>,
    layouts: &BTreeMap<String, BTreeSet<(String, String)>>,
    selected: &BTreeSet<String>,
) -> schema::Result<BTreeSet<String>> {
    let mut included: BTreeSet<String> = selected
        .iter()
        .filter(|name| !layouts.contains_key(*name))
        .cloned()
        .collect();
    loop {
        let mut added = false;
        for (join, pairs) in layouts {
            let Some(entity) = schema.entities.get(join) else {
                return Err(io::Error::other(format!("missing connection entity {join}")).into());
            };
            if entity.official_schema.is_none() || included.contains(join) {
                continue;
            }
            if !routes
                .iter()
                .any(|((owner, _), route)| route.join == *join && included.contains(owner))
            {
                continue;
            }
            for (source, target) in pairs {
                if endpoint_type_included(entity, join, source, routes, &included)?
                    && endpoint_type_included(entity, join, target, routes, &included)?
                {
                    included.insert(join.clone());
                    added = true;
                    break;
                }
            }
        }
        if !added {
            return Ok(included);
        }
    }
}

/// Check whether an endpoint can refer to an included type using schema and route metadata.
fn endpoint_type_included(
    entity: &Entity,
    join: &str,
    endpoint: &str,
    routes: &BTreeMap<(String, String), Route>,
    included: &BTreeSet<String>,
) -> schema::Result<bool> {
    if routes.iter().any(|((owner, _), route)| {
        route.join == join && route.source == endpoint && included.contains(owner)
    }) {
        return Ok(true);
    }
    let field = entity
        .fields
        .get(endpoint)
        .ok_or_else(|| io::Error::other(format!("connection {join} has no endpoint {endpoint}")))?;
    let FieldType::Entity(metadata) = &field.data_type else {
        return Err(io::Error::other(format!(
            "connection {join}.{endpoint} is not an entity field"
        ))
        .into());
    };
    Ok(metadata
        .allowed_types()?
        .is_some_and(|types| types.into_iter().any(|kind| included.contains(kind))))
}

/// Determine whether the exact referenced entity record has been copied.
fn is_copied(copied: &BTreeMap<String, BTreeSet<i64>>, link: &Link) -> bool {
    copied.get(&link.0).is_some_and(|ids| ids.contains(&link.1))
}

/// Keep a direct connection only when a complete endpoint pair was copied.
fn connection_endpoints_copied(
    row: &Value,
    layouts: &BTreeSet<(String, String)>,
    copied: &BTreeMap<String, BTreeSet<i64>>,
) -> schema::Result<bool> {
    for (source, target) in layouts {
        let a = row.get(source).ok_or_else(|| {
            io::Error::other(format!("connection record is missing endpoint {source}"))
        })?;
        let b = row.get(target).ok_or_else(|| {
            io::Error::other(format!("connection record is missing endpoint {target}"))
        })?;
        if a.is_null() || b.is_null() {
            continue;
        }
        if is_copied(copied, &link(a)?) && is_copied(copied, &link(b)?) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Clear single-entity links whose exact destination records were not copied.
fn prune_references(
    database: &Transaction<'_>,
    schema: &Schema,
    copied: &BTreeMap<String, BTreeSet<i64>>,
) -> schema::Result<()> {
    for entity_name in copied.keys() {
        let entity = &schema.entities[entity_name];
        for field in entity.fields.values() {
            if matches!(
                field.data_type,
                FieldType::Addressing(_) | FieldType::TagList(_)
            ) {
                if let Some(column) = field.storage.scalar_column() {
                    prune_legacy_links(database, entity_name, column, copied)?;
                }
                continue;
            }
            let Some((kind, id)) = field.storage.entity_columns() else {
                continue;
            };
            let table = schema::quote(entity_name);
            let kind = schema::quote(kind);
            let id = schema::quote(id);
            let mut query = database.prepare(&format!(
                "SELECT id, {kind}, {id} FROM {table} WHERE {kind} IS NOT NULL"
            ))?;
            let rows = query
                .query_map([], |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, i64>(2)?,
                    ))
                })?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            for (record, target_type, target_id) in rows {
                if !is_copied(copied, &(target_type, target_id)) {
                    database.execute(
                        &format!("UPDATE {table} SET {kind}=NULL, {id}=NULL WHERE id=?1"),
                        [record],
                    )?;
                }
            }
        }
    }
    Ok(())
}

/// Filter legacy multi-link JSON fields while preserving their stored representation.
fn prune_legacy_links(
    database: &Transaction<'_>,
    entity: &str,
    column: &str,
    copied: &BTreeMap<String, BTreeSet<i64>>,
) -> schema::Result<()> {
    let table = schema::quote(entity);
    let column = schema::quote(column);
    let mut statement = database.prepare(&format!(
        "SELECT id, {column} FROM {table} WHERE {column} IS NOT NULL"
    ))?;
    let rows = statement
        .query_map([], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    for (id, value) in rows {
        let value: Value = serde_json::from_str(&value)?;
        let values = value.as_array().ok_or_else(|| {
            io::Error::other(format!(
                "read {entity}.{column}: expected a list of entities"
            ))
        })?;
        let mut retained = Vec::new();
        for value in values {
            if is_copied(copied, &link(value)?) {
                retained.push(value);
            }
        }
        if retained.len() != values.len() {
            database.execute(
                &format!("UPDATE {table} SET {column}=?1 WHERE id=?2"),
                (serde_json::to_string(&retained)?, id),
            )?;
        }
    }
    Ok(())
}

/// Read API-visible entity types and insert their active records, plus retired
/// records when `include_retired` is true.
///
/// When `selected` is `None`, entity types in `excluded` are skipped.
pub(super) fn copy(
    source: &Source,
    schema: &Schema,
    database: &Transaction<'_>,
    warnings: &mut Vec<String>,
    selected: Option<&BTreeSet<String>>,
    excluded: &BTreeSet<String>,
    include_retired: bool,
) -> schema::Result<()> {
    let routes = routes(schema)?;
    let layouts = layouts(&routes);
    let single_reverses = connections::single_reverse_fields(schema);
    let mut edges = Edges {
        routes: &routes,
        layouts: &layouts,
        single_reverses: &single_reverses,
        inferred: BTreeMap::new(),
        direct: BTreeMap::new(),
        unresolved: BTreeMap::new(),
    };
    let included = selected
        .map(|selected| selected_types(schema, &routes, &layouts, selected))
        .transpose()?;
    let mut copied: BTreeMap<String, BTreeSet<i64>> = BTreeMap::new();
    let mut pending = Vec::new();
    let mut deferred_tables: Vec<(String, usize)> = Vec::new();
    create_retirement_catalog(database)?;
    let tables_to_copy: Vec<(&String, &Entity)> = schema
        .entities
        .iter()
        .filter(|(name, entity)| {
            entity.official_schema.is_some()
                && match &included {
                    Some(included) => included.contains(*name),
                    None => !excluded.contains(*name),
                }
        })
        .collect();
    let total_tables = tables_to_copy.len();
    for (index, (name, entity)) in tables_to_copy.into_iter().enumerate() {
        let table_index = index + 1;
        source.report(CloneProgress::CopyingTable {
            entity_type: name.clone(),
            table_index,
            total_tables,
        });
        let mut fields: Vec<&str> = entity
            .fields
            .iter()
            .filter(|(field_name, field)| {
                field.official_schema().is_some()
                    && (!is_computed(&field.data_type, field.javascript_schema())
                        || is_stored_query_field(name, field_name))
            })
            .map(|(name, _)| name.as_str())
            .collect();
        let mut states = vec![RecordState::Active];
        if include_retired
            && entity
                .javascript_schema
                .as_ref()
                .and_then(|v| v.get("retireable"))
                .and_then(Value::as_bool)
                != Some(false)
        {
            states.push(RecordState::Retired);
        }
        let deferred_connection = selected.is_some() && layouts.contains_key(name);
        let mut active_rows = 0usize;
        let mut retired_rows = 0usize;
        let mut omitted = BTreeSet::new();
        let mut skipped_for_permissions = false;
        'states: for state in states {
            let mut page = 1u64;
            loop {
                let result = match read_page(source, name, state, page, &mut fields, warnings) {
                    Ok(result) => result,
                    Err(error) if super::is_permission_fault(error.as_ref()) => {
                        let message = format!(
                            "{name} could not be read due to permissions ({error}); its records were skipped"
                        );
                        source.report(CloneProgress::Warning {
                            message: message.clone(),
                        });
                        warnings.push(message);
                        skipped_for_permissions = true;
                        break 'states;
                    }
                    Err(error) => return Err(error),
                };
                let rows = result
                    .get("entities")
                    .and_then(Value::as_array)
                    .ok_or_else(|| io::Error::other(format!("read {name}: missing entities")))?;
                for row in rows {
                    let record = validate_record(name, row)?;
                    warn_omitted_fields(name, &record, &fields, &mut omitted, warnings);
                    if deferred_connection {
                        pending.push((
                            name,
                            entity,
                            row.clone(),
                            state.is_retired(),
                            fields.clone(),
                        ));
                        continue;
                    }
                    insert_record(database, name, entity, &record, state.is_retired(), &fields)?;
                    if state.is_retired() {
                        retired_rows += 1;
                    } else {
                        active_rows += 1;
                        edges.collect(name, entity, &record)?;
                    }
                    if selected.is_some() {
                        copied.entry(name.clone()).or_default().insert(record.id);
                    }
                }
                let paging = result.get("paging_info").ok_or_else(|| {
                    io::Error::other(format!("read {name}: missing paging information"))
                })?;
                let current = paging.get("current_page").and_then(Value::as_u64);
                let count = paging.get("page_count").and_then(Value::as_u64);
                if page == 1 && count == Some(0) && current == Some(0) && rows.is_empty() {
                    break;
                }
                let Some(count) = count.filter(|_| current == Some(page)) else {
                    return Err(io::Error::other(format!(
                        "read {name}: invalid paging information"
                    ))
                    .into());
                };
                if page >= count {
                    break;
                }
                if rows.is_empty() {
                    return Err(io::Error::other(format!(
                        "read {name}: empty page before the last page"
                    ))
                    .into());
                }
                page += 1;
            }
        }
        if !skipped_for_permissions {
            if deferred_connection {
                deferred_tables.push((name.clone(), table_index));
            } else {
                source.report(CloneProgress::CopiedTable {
                    entity_type: name.clone(),
                    active_rows,
                    retired_rows,
                    table_index,
                    total_tables,
                });
            }
        }
    }
    if selected.is_some() {
        let mut deferred_counts: BTreeMap<String, (usize, usize)> = BTreeMap::new();
        loop {
            let mut remaining = Vec::new();
            let mut inserted = false;
            for (name, entity, row, retired, fields) in pending {
                if connection_endpoints_copied(&row, &layouts[name], &copied)? {
                    let record = validate_record(name, &row)?;
                    insert_record(database, name, entity, &record, retired, &fields)?;
                    let counts = deferred_counts.entry(name.clone()).or_default();
                    if retired {
                        counts.1 += 1;
                    } else {
                        counts.0 += 1;
                        edges.collect(name, entity, &record)?;
                    }
                    copied.entry(name.clone()).or_default().insert(record.id);
                    inserted = true;
                } else {
                    remaining.push((name, entity, row, retired, fields));
                }
            }
            if !inserted {
                break;
            }
            pending = remaining;
        }
        for (name, table_index) in deferred_tables {
            let (active_rows, retired_rows) = deferred_counts.get(&name).copied().unwrap_or((0, 0));
            source.report(CloneProgress::CopiedTable {
                entity_type: name,
                active_rows,
                retired_rows,
                table_index,
                total_tables,
            });
        }
    }
    source.report(CloneProgress::FinishedTables { total_tables });
    for (join, inferred) in edges.inferred {
        let entity = schema.entities.get(&join).ok_or_else(|| {
            io::Error::other(format!(
                "connection entity {join} is missing from the schema"
            ))
        })?;
        let mut next_id = -1;
        for edge in inferred {
            if selected.is_some() && (!is_copied(&copied, &edge.1) || !is_copied(&copied, &edge.3))
            {
                continue;
            }
            if edges
                .direct
                .get(&join)
                .is_some_and(|rows| rows.contains_key(&edge))
            {
                continue;
            }
            insert_edge(database, &join, entity, &edge, next_id)?;
            if selected.is_some() {
                copied.entry(join.clone()).or_default().insert(next_id);
            }
            next_id -= 1;
        }
    }
    if selected.is_some() {
        prune_references(database, schema, &copied)?;
    }
    copy_retirement_times(source, database, warnings)?;
    ensure_connection_constraints(schema, database)?;
    let unresolved: Vec<_> = edges
        .unresolved
        .into_iter()
        .filter(|(_, links)| {
            selected.is_none() || links.iter().any(|link| is_copied(&copied, link))
        })
        .map(|((entity, field), _)| format!("{entity}.{field}"))
        .collect();
    if !unresolved.is_empty() {
        let fields = unresolved.join(", ");
        return Err(io::Error::other(format!(
            "relationship data has no unambiguous connection routing: {fields}"
        ))
        .into());
    }
    Ok(())
}

/// Return whether Shotgun enforces an active unique index on this connection table.
///
/// A Task can have the same assignee twice: reviving it restores its old
/// assignments beside any made while it was retired.
pub(crate) fn has_unique_connection_constraint(join: &str) -> bool {
    !matches!(
        join,
        "AppWelcomeUserConnection"
            | "AssetEpisodeConnection"
            | "AssetLevelConnection"
            | "ProjectTaskTemplateConnection"
            | "PipelineConfigurationUserConnection"
            | "PublishedFileDependency"
            | "ApiUserProjectConnection"
            | "FakeSg_Task_task_assignees_Connection"
    )
}

/// Install active-connection uniqueness guards, upgrading earlier clone databases atomically.
pub(crate) fn ensure_connection_constraints(
    schema: &Schema,
    database: &Transaction<'_>,
) -> schema::Result<()> {
    let installed: bool = database.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='_fake_sg_connection_constraints_v5')",
        [],
        |row| row.get(0),
    )?;
    if installed {
        return Ok(());
    }
    create_retirement_catalog(database)?;
    let routes = routes(schema)?;
    let layouts = layouts(&routes);
    let mut statement = database.prepare(
        "SELECT name FROM sqlite_master WHERE type='trigger' AND (
            name GLOB '_fake_sg_connection_insert_*'
            OR name GLOB '_fake_sg_connection_update_*'
            OR name GLOB '_fake_sg_connection_revive_*'
        )",
    )?;
    let old_triggers = statement
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    drop(statement);
    for name in old_triggers {
        database.execute_batch(&format!("DROP TRIGGER {}", schema::quote(&name)))?;
    }
    let mut statement = database.prepare(
        "SELECT name FROM sqlite_master WHERE type='index' AND (
            name GLOB '_fake_sg_connection_unique_*'
            OR name GLOB '_fake_sg_connection_lookup_*'
        )",
    )?;
    let old_indexes = statement
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    drop(statement);
    for name in old_indexes {
        database.execute_batch(&format!("DROP INDEX {}", schema::quote(&name)))?;
    }
    for (number, (join, pair)) in layouts
        .iter()
        .flat_map(|(join, pairs)| pairs.iter().map(move |pair| (join, pair)))
        .enumerate()
    {
        let entity = &schema.entities[join];
        let (source_type, source_id) = endpoint_columns(join, entity, &pair.0)?;
        let (target_type, target_id) = endpoint_columns(join, entity, &pair.1)?;
        let columns = [source_type, source_id, target_type, target_id].map(schema::quote);
        let table = schema::quote(join);
        database.execute_batch(&format!(
            "CREATE INDEX {} ON {table} ({});",
            schema::quote(&format!("_fake_sg_connection_lookup_{number}")),
            columns.join(", "),
        ))?;
        if !has_unique_connection_constraint(join) {
            continue;
        }
        let symmetric = routes.values().any(|route| {
            route.join == *join
                && route.symmetric
                && ((route.source == pair.0 && route.target == pair.1)
                    || (route.source == pair.1 && route.target == pair.0))
        });
        let matches = |a: &str, b: &str| {
            let forward = columns
                .iter()
                .map(|column| format!("{a}.{column} = {b}.{column}"))
                .collect::<Vec<_>>()
                .join(" AND ");
            if symmetric {
                let reverse = (0..4)
                    .map(|i| format!("{a}.{} = {b}.{}", columns[i], columns[(i + 2) % 4]))
                    .collect::<Vec<_>>()
                    .join(" AND ");
                format!("(({forward}) OR ({reverse}))")
            } else {
                format!("({forward})")
            }
        };
        let join_literal = format!("'{}'", join.replace('\'', "''"));
        let active = |alias: &str| {
            format!(
                "NOT EXISTS (SELECT 1 FROM _fake_sg_retired_entities r WHERE r.entity_type = {join_literal} AND r.entity_id = {alias}.id)"
            )
        };
        let duplicate: bool = database.query_row(
            &format!(
                "SELECT EXISTS(SELECT 1 FROM {table} a JOIN {table} b ON a.id < b.id AND {} WHERE {} AND {})",
                matches("a", "b"), active("a"), active("b")
            ),
            [],
            |row| row.get(0),
        )?;
        if duplicate {
            return Err(io::Error::other(format!(
                "connection {join} has duplicate active endpoint pairs"
            ))
            .into());
        }
        let duplicate_insert = format!(
            "EXISTS (SELECT 1 FROM {table} c WHERE {} AND {})",
            matches("c", "NEW"),
            active("c")
        );
        let duplicate_update = format!(
            "{} AND EXISTS (SELECT 1 FROM {table} c WHERE c.id != NEW.id AND {} AND {})",
            active("NEW"),
            matches("c", "NEW"),
            active("c")
        );
        let duplicate_revive = format!(
            "OLD.entity_type = {join_literal} AND EXISTS (SELECT 1 FROM {table} restored JOIN {table} c ON c.id != restored.id AND {} WHERE restored.id = OLD.entity_id AND {})",
            matches("c", "restored"),
            active("c")
        );
        database.execute_batch(&format!(
            "CREATE TRIGGER {} BEFORE INSERT ON {table}
             BEGIN SELECT RAISE(ABORT, '_fake_sg_duplicate_connection') WHERE {duplicate_insert}; END;
             CREATE TRIGGER {} BEFORE UPDATE ON {table}
             BEGIN SELECT RAISE(ABORT, '_fake_sg_duplicate_connection') WHERE {duplicate_update}; END;
             CREATE TRIGGER {} BEFORE DELETE ON _fake_sg_retired_entities
             BEGIN SELECT RAISE(ABORT, '_fake_sg_duplicate_connection') WHERE {duplicate_revive}; END;",
            schema::quote(&format!("_fake_sg_connection_insert_{number}")),
            schema::quote(&format!("_fake_sg_connection_update_{number}")),
            schema::quote(&format!("_fake_sg_connection_revive_{number}")),
        ))?;
    }
    database.execute_batch(
        "CREATE TABLE _fake_sg_connection_constraints_v5 (version INTEGER NOT NULL)",
    )?;
    Ok(())
}

/// Request one page, isolating built-in fields that cause a specific source read fault.
fn read_page(
    source: &Source,
    entity: &str,
    state: RecordState,
    page: u64,
    fields: &mut Vec<&str>,
    warnings: &mut Vec<String>,
) -> schema::Result<Value> {
    let request = |fields: &[&str]| {
        source.rpc(
            "read",
            Some(&json!({
                "type": entity,
                "return_fields": fields,
                "filters": {"logical_operator": "and", "conditions": []},
                "return_only": state.as_str(),
                "paging": {"entities_per_page": super::CLONE_READ_PAGE_SIZE, "current_page": page},
                "return_paging_info": true,
            })),
        )
    };
    let request_rows_for_ids = |row_ids: &[i64], fields: &[&str]| {
        source.read_all(
            &json!({
                "type": entity,
                "return_fields": fields,
                "filters": {
                    "logical_operator": "and",
                    "conditions": [{"path": "id", "relation": "in", "values": row_ids}],
                },
                "return_only": state.as_str(),
            }),
            entity,
        )
    };
    let request_row_field = |row_id: i64, field: &str| {
        source.rpc(
            "read",
            Some(&json!({
                "type": entity,
                "return_fields": [field],
                "filters": {
                    "logical_operator": "and",
                    "conditions": [{"path": "id", "relation": "is", "values": [row_id]}],
                },
                "return_only": state.as_str(),
                "paging": {"entities_per_page": 1, "current_page": 1},
                "return_paging_info": true,
            })),
        )
    };
    match request(fields) {
        Ok(result) => Ok(result),
        Err(original) => {
            let is_read_fault = |error: &schema::Result<Value>| {
                error.as_ref().err().is_some_and(|error| {
                    error.downcast_ref::<ApiFault>().is_some_and(|fault| {
                        fault.code == Some(104)
                            && fault.message.starts_with("API read() CRUD ERROR #10:")
                    }) || super::is_permission_fault(error.as_ref())
                })
            };
            if !original.downcast_ref::<ApiFault>().is_some_and(|fault| {
                fault.code == Some(104) && fault.message.starts_with("API read() CRUD ERROR #10:")
            }) {
                return Err(original);
            }
            let mut failed = Vec::new();
            for field in fields.iter().copied().filter(|field| *field != "id") {
                let result = request(&[field]);
                if is_read_fault(&result) {
                    failed.push(field);
                } else {
                    result?;
                }
            }
            if failed.is_empty() {
                return Err(original);
            }

            let id_page = request(&["id"])?;
            let id_rows = id_page
                .get("entities")
                .and_then(Value::as_array)
                .ok_or_else(|| io::Error::other(format!("read {entity}: missing entities")))?;
            let mut page_ids = Vec::new();
            for row in id_rows {
                page_ids.push(validate_record(entity, row)?.id);
            }

            let mut failed_row_ids_by_field: BTreeMap<String, BTreeSet<i64>> = BTreeMap::new();
            for field in &failed {
                let mut failed_row_ids = BTreeSet::new();
                for row_id in &page_ids {
                    let row_result = request_row_field(*row_id, field);
                    if is_read_fault(&row_result) {
                        let error_text = row_result
                            .as_ref()
                            .err()
                            .map(|error| error.to_string())
                            .unwrap_or_else(|| "No source error message was captured.".to_owned());
                        failed_row_ids.insert(*row_id);
                        source.report(CloneProgress::RowWarning {
                            message: format!(
                                "{entity}.{field} failed for row id {row_id} on {} page {page}; value could not be copied. Source error: {error_text}",
                                state.as_str(),
                            ),
                        });
                    } else {
                        row_result?;
                    }
                }

                let failed_row_count = failed_row_ids.len();
                warnings.push(format!(
                    "{entity}.{field} errored out while reading on the source shotgun server for {failed_row_count} rows; these values were skipped."
                ));
                failed_row_ids_by_field.insert((*field).to_owned(), failed_row_ids);
            }

            let base_fields: Vec<&str> = fields
                .iter()
                .copied()
                .filter(|field| !failed.contains(field))
                .collect();
            let base_result = request(&base_fields)?;
            let base_rows = base_result
                .get("entities")
                .and_then(Value::as_array)
                .ok_or_else(|| io::Error::other(format!("read {entity}: missing entities")))?;
            let mut rows_by_id: BTreeMap<i64, Map<String, Value>> = BTreeMap::new();
            for row in base_rows {
                let record = validate_record(entity, row)?;
                rows_by_id.insert(record.id, record.fields.clone());
            }

            for (field, failed_row_ids) in &failed_row_ids_by_field {
                let readable_ids: Vec<i64> = page_ids
                    .iter()
                    .copied()
                    .filter(|row_id| !failed_row_ids.contains(row_id))
                    .collect();
                if readable_ids.is_empty() {
                    continue;
                }
                for id_chunk in readable_ids.chunks(super::CLONE_READ_PAGE_SIZE as usize) {
                    let field_rows = request_rows_for_ids(id_chunk, &[field.as_str()])?;
                    for row in field_rows {
                        let record = validate_record(entity, &row)?;
                        if let Some(value) = record.fields.get(field)
                            && let Some(base_row) = rows_by_id.get_mut(&record.id)
                        {
                            base_row.insert(field.to_owned(), value.clone());
                        }
                    }
                }
            }

            // Explicitly clear any failed row values so over-returned source fields are not copied.
            for (field, failed_row_ids) in &failed_row_ids_by_field {
                for row_id in failed_row_ids {
                    if let Some(base_row) = rows_by_id.get_mut(row_id) {
                        base_row.insert(field.clone(), Value::Null);
                    }
                }
            }

            let mut repaired_rows = Vec::with_capacity(page_ids.len());
            for row_id in page_ids {
                let row = rows_by_id.remove(&row_id).ok_or_else(|| {
                    io::Error::other(format!(
                        "read {entity}: row {row_id} was not returned after recovering source read faults"
                    ))
                })?;
                repaired_rows.push(Value::Object(row));
            }
            let mut repaired = base_result;
            repaired
                .as_object_mut()
                .ok_or_else(|| io::Error::other(format!("read {entity}: expected result object")))?
                .insert("entities".to_owned(), Value::Array(repaired_rows));
            Ok(repaired)
        }
    }
}

impl Edges<'_> {
    /// Collect both directly queried connection records and multi-entity payloads.
    fn collect(
        &mut self,
        entity: &str,
        entity_schema: &Entity,
        record: &ValidatedRecord<'_>,
    ) -> schema::Result<()> {
        let id = record.id;
        if let Some(layouts) = self.layouts.get(entity) {
            for (source, target) in layouts {
                let (Some(a), Some(b)) = (record.fields.get(source), record.fields.get(target))
                else {
                    continue;
                };
                if a.is_null() || b.is_null() {
                    continue;
                }
                let symmetric = self.routes.values().any(|route| {
                    route.join == entity
                        && route.symmetric
                        && ((route.source == *source && route.target == *target)
                            || (route.source == *target && route.target == *source))
                });
                let key = edge(source, link(a)?, target, link(b)?, symmetric);
                if self
                    .direct
                    .entry(entity.to_owned())
                    .or_default()
                    .insert(key, id)
                    .is_some()
                    && has_unique_connection_constraint(entity)
                {
                    return Err(io::Error::other(format!(
                        "read {entity}: multiple connection records have the same endpoints"
                    ))
                    .into());
                }
            }
        }
        for (name, value) in record.fields {
            let key = (entity.to_owned(), name.clone());
            if !entity_schema
                .fields
                .get(name)
                .is_some_and(|field| matches!(field.data_type, FieldType::MultiEntity(_)))
            {
                continue;
            }
            if value.is_null() {
                continue;
            }
            let values = value.as_array().ok_or_else(|| {
                io::Error::other(format!("read {entity}.{name}: expected a list of entities"))
            })?;
            let Some(route) = self.routes.get(&key) else {
                for value in values {
                    let target = link(value)?;
                    if !self.single_reverses.contains(&key) {
                        self.unresolved
                            .entry(key.clone())
                            .or_default()
                            .insert(target);
                    }
                }
                continue;
            };
            for value in values {
                self.inferred
                    .entry(route.join.clone())
                    .or_default()
                    .insert(edge(
                        &route.source,
                        (entity.to_owned(), id),
                        &route.target,
                        link(value)?,
                        route.symmetric,
                    ));
            }
        }
        Ok(())
    }
}

/// Insert one inferred connection using a negative ID so source IDs remain unchanged.
fn insert_edge(
    database: &Transaction<'_>,
    join: &str,
    entity: &Entity,
    (source, a, target, b): &Edge,
    id: i64,
) -> schema::Result<()> {
    let (a_type, a_id) = endpoint_columns(join, entity, source)?;
    let (b_type, b_id) = endpoint_columns(join, entity, target)?;
    database.execute(
        &format!(
            "INSERT INTO {} (id, {}, {}, {}, {}) VALUES (?1, ?2, ?3, ?4, ?5)",
            schema::quote(join),
            schema::quote(a_type),
            schema::quote(a_id),
            schema::quote(b_type),
            schema::quote(b_id),
        ),
        rusqlite::params![id, a.0, a.1, b.0, b.1],
    )?;
    Ok(())
}

/// Find the physical columns belonging to a connection endpoint.
fn endpoint_columns<'a>(
    join: &str,
    entity: &'a Entity,
    name: &str,
) -> schema::Result<(&'a str, &'a str)> {
    let field = entity
        .fields
        .get(name)
        .ok_or_else(|| io::Error::other(format!("connection {join} has no endpoint {name}")))?;
    field.storage.entity_columns().ok_or_else(|| {
        io::Error::other(format!("connection {join}.{name} has no entity columns")).into()
    })
}

/// Convert a server value into a SQLite value, retaining structured values as JSON.
fn scalar(value: &Value) -> schema::Result<SqlValue> {
    Ok(match value {
        Value::Null => SqlValue::Null,
        Value::Bool(value) => SqlValue::Integer(i64::from(*value)),
        Value::Number(value) => {
            if let Some(value) = value.as_i64() {
                SqlValue::Integer(value)
            } else if value.as_u64().is_some() {
                return Err(io::Error::other("integer exceeds SQLite's range").into());
            } else if let Some(value) = value.as_f64().filter(|value| value.is_finite()) {
                SqlValue::Real(value)
            } else {
                return Err(io::Error::other("number cannot be stored in SQLite").into());
            }
        }
        Value::String(value) => SqlValue::Text(value.clone()),
        Value::Array(_) | Value::Object(_) => SqlValue::Text(serde_json::to_string(value)?),
    })
}

/// Validate a single-entity reference and split it into its type and ID columns.
fn reference(value: &Value) -> schema::Result<(SqlValue, SqlValue)> {
    if value.is_null() {
        return Ok((SqlValue::Null, SqlValue::Null));
    }
    let kind = value
        .get("type")
        .and_then(Value::as_str)
        .filter(|kind| !kind.is_empty())
        .ok_or_else(|| io::Error::other("entity reference is missing its type"))?;
    let id = value
        .get("id")
        .and_then(Value::as_i64)
        .filter(|id| *id > 0)
        .ok_or_else(|| io::Error::other("entity reference is missing a valid ID"))?;
    Ok((SqlValue::Text(kind.to_owned()), SqlValue::Integer(id)))
}

/// Validate the identity of a source record even when it will be filtered out.
fn validate_record<'a>(entity_name: &str, row: &'a Value) -> schema::Result<ValidatedRecord<'a>> {
    let fields = row
        .as_object()
        .ok_or_else(|| io::Error::other(format!("read {entity_name}: record is not an object")))?;
    let id = fields
        .get("id")
        .and_then(Value::as_i64)
        .filter(|id| *id > 0)
        .ok_or_else(|| io::Error::other(format!("read {entity_name}: invalid record ID")))?;
    if fields.get("type").and_then(Value::as_str) != Some(entity_name) {
        return Err(io::Error::other(format!("read {entity_name}: invalid record type")).into());
    }
    Ok(ValidatedRecord { id, fields })
}

/// Record a one-time warning for any requested field omitted by the source server.
fn warn_omitted_fields<'a>(
    entity_name: &str,
    record: &ValidatedRecord<'_>,
    requested_fields: &[&'a str],
    omitted: &mut BTreeSet<&'a str>,
    warnings: &mut Vec<String>,
) {
    for &field in requested_fields {
        if !record.fields.contains_key(field) && omitted.insert(field) {
            warnings.push(format!(
                "{entity_name}.{field} was omitted by the source server; its values could not be copied"
            ));
        }
    }
}

/// Insert one source record using only the schema's physical column mappings.
fn insert_record(
    database: &Transaction<'_>,
    entity_name: &str,
    entity: &Entity,
    record: &ValidatedRecord<'_>,
    retired: bool,
    requested_fields: &[&str],
) -> schema::Result<()> {
    let id = record.id;
    let object = record.fields;
    let mut columns = BTreeMap::from([("id".to_owned(), SqlValue::Integer(id))]);
    for (name, field) in &entity.fields {
        if name == "id"
            || field.official_schema().is_none()
            || !requested_fields.contains(&name.as_str())
        {
            continue;
        }
        let Some(value) = object.get(name) else {
            continue;
        };
        match &field.storage {
            FieldStorage::None => {}
            FieldStorage::Scalar(column) => {
                let stored = match &field.data_type {
                    _ if value.is_null() => SqlValue::Null,
                    FieldType::Jsonb(_) | FieldType::Serializable(_) => {
                        SqlValue::Text(serde_json::to_string(value)?)
                    }
                    // The API returns these text fields as decoded JSON documents.
                    _ if crate::shotgun_api::json_text::is_json_text_field(entity_name, name) => {
                        SqlValue::Text(serde_json::to_string(value)?)
                    }
                    // The API only returns a mask, so cloned users and scripts have no password.
                    data_type
                        if crate::credentials::is_credential_field(
                            entity_name,
                            name,
                            data_type,
                        ) =>
                    {
                        SqlValue::Null
                    }
                    FieldType::Footage(_) => {
                        let prefs = crate::preferences::SitePreferences::load(database)?;
                        let fmt = prefs.format_footage_fields();
                        let fpf = prefs.frames_per_foot();
                        let frames = crate::shotgun_api::footage::parse_formatted_with(
                            value, fmt, fpf,
                        )
                        .ok_or_else(|| {
                            io::Error::other(format!(
                                "read {entity_name}: footage field {name} has unsupported value {value} for format `{fmt}` ({fpf} frames per foot)"
                            ))
                        })?;
                        SqlValue::Integer(frames)
                    }
                    _ => scalar(value)?,
                };
                columns.insert(column.clone(), stored);
            }
            FieldStorage::EntityRef {
                type_column,
                id_column,
            } => {
                let (kind_value, id_value) = reference(value)?;
                columns.insert(type_column.clone(), kind_value);
                columns.insert(id_column.clone(), id_value);
            }
        }
    }
    let names = columns
        .keys()
        .map(|name| schema::quote(name))
        .collect::<Vec<_>>()
        .join(", ");
    let placeholders = vec!["?"; columns.len()].join(", ");
    database.execute(
        &format!(
            "INSERT INTO {} ({names}) VALUES ({placeholders})",
            schema::quote(entity_name)
        ),
        params_from_iter(columns.values()),
    )?;
    if retired {
        database.execute(
            "INSERT INTO _fake_sg_retired_entities (entity_type, entity_id) VALUES (?1, ?2)",
            (entity_name, id),
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    //! Verify record cloning invariants for relationships, scalar values, and numeric bounds.

    use super::*;
    use crate::schema::{Field, Metadata};
    use rusqlite::Connection;

    /// Detect symmetric multi-entity relationships even when `inverse_association` is an array.
    #[test]
    fn routes_detects_symmetric_array_inverse_association() {
        let mut schema = Schema::default();
        schema.entities.insert(
            "Asset".into(),
            Entity {
                official_schema: Some(json!({})),
                fields: BTreeMap::from([(
                    "related".into(),
                    Field {
                        display_column_id: None,
                        data_type: FieldType::new(
                            "multi_entity",
                            Metadata::new(
                                Some(json!({})),
                                Some(json!({"inverse_association": ["Asset.related"]})),
                                Some(json!({
                                    "through_join_entity_type": "AssetLink",
                                    "fake_sg_source_field": "src",
                                    "fake_sg_target_field": "dst"
                                })),
                            ),
                        )
                        .unwrap(),
                        display_name: None,
                        description: None,
                        storage: FieldStorage::None,
                    },
                )]),
                ..Entity::default()
            },
        );
        let parsed = routes(&schema).unwrap();
        assert!(parsed[&("Asset".into(), "related".into())].symmetric);
    }

    /// Schema-only clones enforce connection uniqueness and provide retirement tracking.
    #[test]
    fn empty_clone_initializes_connection_constraints() {
        let endpoint = |name: &str| Field {
            display_column_id: None,
            data_type: FieldType::new("entity", Metadata::default()).unwrap(),
            display_name: None,
            description: None,
            storage: FieldStorage::EntityRef {
                type_column: format!("{name}_type"),
                id_column: format!("{name}_id"),
            },
        };
        let mut schema = Schema::default();
        schema.entities.insert(
            "AssetLink".into(),
            Entity {
                fields: BTreeMap::from([
                    ("src".into(), endpoint("src")),
                    ("dst".into(), endpoint("dst")),
                ]),
                ..Entity::default()
            },
        );
        schema.entities.insert(
            "Asset".into(),
            Entity {
                fields: BTreeMap::from([(
                    "related".into(),
                    Field {
                        display_column_id: None,
                        data_type: FieldType::new(
                            "multi_entity",
                            Metadata::new(
                                Some(json!({})),
                                Some(json!({"inverse_association": ["Asset.related"]})),
                                Some(json!({
                                    "through_join_entity_type": "AssetLink",
                                    "fake_sg_source_field": "src",
                                    "fake_sg_target_field": "dst"
                                })),
                            ),
                        )
                        .unwrap(),
                        display_name: None,
                        description: None,
                        storage: FieldStorage::None,
                    },
                )]),
                ..Entity::default()
            },
        );
        let mut database = rusqlite::Connection::open_in_memory().unwrap();
        let transaction = database.transaction().unwrap();
        transaction.execute_batch("CREATE TABLE AssetLink (id INTEGER PRIMARY KEY, src_type TEXT, src_id INTEGER, dst_type TEXT, dst_id INTEGER)").unwrap();
        initialize_empty(&schema, &transaction).unwrap();
        transaction
            .execute(
                "INSERT INTO _fake_sg_retired_entities VALUES ('Asset', 1)",
                [],
            )
            .unwrap();
        transaction
            .execute(
                "INSERT INTO AssetLink VALUES (1, 'Asset', 1, 'Asset', 2)",
                [],
            )
            .unwrap();
        assert!(
            transaction
                .execute(
                    "INSERT INTO AssetLink VALUES (2, 'Asset', 2, 'Asset', 1)",
                    []
                )
                .is_err()
        );
        transaction
            .execute(
                "INSERT INTO AssetLink VALUES (3, 'Asset', 1, 'Asset', 3)",
                [],
            )
            .unwrap();
        transaction
            .execute(
                "INSERT INTO _fake_sg_retired_entities VALUES ('AssetLink', 1)",
                [],
            )
            .unwrap();
        transaction
            .execute(
                "INSERT INTO AssetLink VALUES (2, 'Asset', 2, 'Asset', 1)",
                [],
            )
            .unwrap();
        assert!(transaction.execute(
            "DELETE FROM _fake_sg_retired_entities WHERE entity_type = 'AssetLink' AND entity_id = 1",
            [],
        ).is_err());
    }

    /// Non-unique connection tables such as AppWelcomeUserConnection allow duplicate active pairs.
    #[test]
    fn non_unique_connection_allows_duplicate_active_endpoints() {
        let endpoint = |name: &str| Field {
            display_column_id: None,
            data_type: FieldType::new("entity", Metadata::default()).unwrap(),
            display_name: None,
            description: None,
            storage: FieldStorage::EntityRef {
                type_column: format!("{name}_type"),
                id_column: format!("{name}_id"),
            },
        };
        let mut schema = Schema::default();
        schema.entities.insert(
            "AppWelcomeUserConnection".into(),
            Entity {
                fields: BTreeMap::from([
                    ("app_welcome".into(), endpoint("app_welcome")),
                    ("user".into(), endpoint("user")),
                ]),
                ..Entity::default()
            },
        );
        schema.entities.insert(
            "HumanUser".into(),
            Entity {
                fields: BTreeMap::from([(
                    "app_welcomes".into(),
                    Field {
                        display_column_id: None,
                        data_type: FieldType::new(
                            "multi_entity",
                            Metadata::new(
                                Some(json!({})),
                                Some(json!({})),
                                Some(json!({
                                    "through_join_entity_type": "AppWelcomeUserConnection",
                                    "fake_sg_source_field": "user",
                                    "fake_sg_target_field": "app_welcome"
                                })),
                            ),
                        )
                        .unwrap(),
                        display_name: None,
                        description: None,
                        storage: FieldStorage::None,
                    },
                )]),
                ..Entity::default()
            },
        );
        let parsed_routes = routes(&schema).unwrap();
        let parsed_layouts = layouts(&parsed_routes);
        let single_reverses = BTreeSet::new();
        let mut edges = Edges {
            routes: &parsed_routes,
            layouts: &parsed_layouts,
            single_reverses: &single_reverses,
            inferred: BTreeMap::new(),
            direct: BTreeMap::new(),
            unresolved: BTreeMap::new(),
        };
        let connection_entity = &schema.entities["AppWelcomeUserConnection"];
        let first = json!({
            "type": "AppWelcomeUserConnection",
            "id": 320,
            "app_welcome": {"type": "AppWelcome", "id": 8},
            "user": {"type": "HumanUser", "id": 295}
        });
        let second = json!({
            "type": "AppWelcomeUserConnection",
            "id": 321,
            "app_welcome": {"type": "AppWelcome", "id": 8},
            "user": {"type": "HumanUser", "id": 295}
        });
        let first_fields = first.as_object().unwrap();
        let second_fields = second.as_object().unwrap();
        edges
            .collect(
                "AppWelcomeUserConnection",
                connection_entity,
                &ValidatedRecord {
                    id: 320,
                    fields: first_fields,
                },
            )
            .unwrap();
        edges
            .collect(
                "AppWelcomeUserConnection",
                connection_entity,
                &ValidatedRecord {
                    id: 321,
                    fields: second_fields,
                },
            )
            .unwrap();

        let mut database = rusqlite::Connection::open_in_memory().unwrap();
        let transaction = database.transaction().unwrap();
        transaction
            .execute_batch(
                "CREATE TABLE AppWelcomeUserConnection (
                    id INTEGER PRIMARY KEY,
                    app_welcome_type TEXT,
                    app_welcome_id INTEGER,
                    user_type TEXT,
                    user_id INTEGER
                )",
            )
            .unwrap();
        transaction
            .execute(
                "INSERT INTO AppWelcomeUserConnection VALUES (320, 'AppWelcome', 8, 'HumanUser', 295)",
                [],
            )
            .unwrap();
        transaction
            .execute(
                "INSERT INTO AppWelcomeUserConnection VALUES (321, 'AppWelcome', 8, 'HumanUser', 295)",
                [],
            )
            .unwrap();
        ensure_connection_constraints(&schema, &transaction).unwrap();
        transaction
            .execute(
                "INSERT INTO AppWelcomeUserConnection VALUES (322, 'AppWelcome', 8, 'HumanUser', 295)",
                [],
            )
            .unwrap();
    }

    /// Reject non-finite floating-point values that SQLite cannot round-trip cleanly.
    #[test]
    fn scalar_rejects_non_finite_float() {
        let huge: Value = serde_json::from_str("1e500").unwrap();
        assert!(scalar(&huge).is_err());
    }

    /// Keep JSONB strings and other scalar values encoded as JSON when cloning records.
    #[test]
    fn clone_jsonb_values_preserves_json_types() {
        let entity = Entity {
            fields: BTreeMap::from([(
                "meta".into(),
                Field {
                    display_column_id: None,
                    data_type: FieldType::new("jsonb", Metadata::new(Some(json!({})), None, None))
                        .unwrap(),
                    display_name: None,
                    description: None,
                    storage: FieldStorage::Scalar("meta".into()),
                },
            )]),
            ..Entity::default()
        };
        let mut database = Connection::open_in_memory().unwrap();
        database
            .execute("CREATE TABLE Note (id INTEGER PRIMARY KEY, meta TEXT)", [])
            .unwrap();
        let transaction = database.transaction().unwrap();
        for (index, value) in [json!("string"), json!(true), json!(42), json!({"a": 1})]
            .into_iter()
            .enumerate()
        {
            let id = (index + 1) as i64;
            let row = json!({"id": id, "type": "Note", "meta": value});
            let record = validate_record("Note", &row).unwrap();
            insert_record(&transaction, "Note", &entity, &record, false, &["meta"]).unwrap();
            let stored: String = transaction
                .query_row("SELECT meta FROM Note WHERE id = ?", [id], |row| row.get(0))
                .unwrap();
            assert_eq!(serde_json::from_str::<Value>(&stored).unwrap(), value);
        }
    }

    /// Store cloned footage as frames, serializable values as JSON, and no password.
    #[test]
    fn clone_converts_footage_serializable_and_password_values() {
        let field = |kind: &str, column: &str| Field {
            display_column_id: None,
            data_type: FieldType::new(kind, Metadata::new(Some(json!({})), None, None)).unwrap(),
            display_name: None,
            description: None,
            storage: FieldStorage::Scalar(column.into()),
        };
        let entity = Entity {
            fields: BTreeMap::from([
                ("length".into(), field("footage", "length")),
                ("meta".into(), field("serializable", "meta")),
                ("password_proxy".into(), field("password", "password_proxy")),
            ]),
            ..Entity::default()
        };
        let mut database = Connection::open_in_memory().unwrap();
        database
            .execute(
                "CREATE TABLE Asset (id INTEGER PRIMARY KEY, length INTEGER, meta TEXT, password_proxy TEXT)",
                [],
            )
            .unwrap();
        let transaction = database.transaction().unwrap();
        let fields = ["length", "meta", "password_proxy"];
        let row = json!({
            "id": 1, "type": "Asset", "length": "-1-13", "meta": "text", "password_proxy": "*******",
        });
        let record = validate_record("Asset", &row).unwrap();
        insert_record(&transaction, "Asset", &entity, &record, false, &fields).unwrap();
        let stored: (i64, String, Option<String>) = transaction
            .query_row(
                "SELECT length, meta, password_proxy FROM Asset WHERE id = 1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(stored, (-3, "\"text\"".to_owned(), None));
        let other = json!({"id": 2, "type": "Asset", "length": "10+05", "meta": null, "password_proxy": null});
        let record = validate_record("Asset", &other).unwrap();
        let error =
            insert_record(&transaction, "Asset", &entity, &record, false, &fields).unwrap_err();
        assert!(error.to_string().contains("format `10-05`"), "{error}");
    }

    /// Warn once and store NULL when the source server omits a requested field from read rows.
    #[test]
    fn omitted_source_field_warns_once_and_inserts_null() {
        let field = |kind: &str, column: &str| Field {
            display_column_id: None,
            data_type: FieldType::new(kind, Metadata::new(Some(json!({})), None, None)).unwrap(),
            display_name: None,
            description: None,
            storage: FieldStorage::Scalar(column.into()),
        };
        let entity = Entity {
            fields: BTreeMap::from([
                ("code".into(), field("text", "code")),
                ("sg_asset_type".into(), field("list", "sg_asset_type")),
            ]),
            ..Entity::default()
        };
        let mut database = Connection::open_in_memory().unwrap();
        database
            .execute(
                "CREATE TABLE Asset (id INTEGER PRIMARY KEY, code TEXT, sg_asset_type TEXT)",
                [],
            )
            .unwrap();
        let transaction = database.transaction().unwrap();
        let fields = ["code", "sg_asset_type"];
        let mut omitted = BTreeSet::new();
        let mut warnings = Vec::new();
        for (id, code) in [(1, "Hero"), (2, "Prop")] {
            let row = json!({"id": id, "type": "Asset", "code": code});
            let record = validate_record("Asset", &row).unwrap();
            warn_omitted_fields("Asset", &record, &fields, &mut omitted, &mut warnings);
            insert_record(&transaction, "Asset", &entity, &record, false, &fields).unwrap();
        }
        assert_eq!(
            warnings,
            vec![
                "Asset.sg_asset_type was omitted by the source server; its values could not be copied"
            ]
        );
        let stored: Vec<(i64, String, Option<String>)> = transaction
            .prepare("SELECT id, code, sg_asset_type FROM Asset ORDER BY id")
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(
            stored,
            vec![(1, "Hero".to_owned(), None), (2, "Prop".to_owned(), None)]
        );
    }
}
