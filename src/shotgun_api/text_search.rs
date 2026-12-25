//! Shotgun `text_search` (`query_display_name_cache`) RPC implementation.
//!
//! Searches across one or more entity types by display name (and linked entity
//! display names or user logins), applies per-entity filters and `project_ids`
//! scoping, excludes retired records, archived projects (unless explicitly
//! requested), and draft Notes, and ranks matches using Shotgun's
//! `display_name_caches` ordering.

use std::collections::{BTreeMap, BTreeSet};

use rusqlite::{Connection, params_from_iter, types::Value as SqlValue};
use serde_json::{Map, Value, json};

use crate::{
    database::Database,
    preferences::SitePreferences,
    schema::{self, Entity, Schema},
};

use super::{
    identity::Claim,
    read::{
        ReadResult, ReadStyle, SqlExpr, compile_filter_value, entity_columns, fault,
        has_retired_table, lookup_display_name, path_exists, register_read_functions, ruby_value,
        validate_filters,
    },
};

/// Default maximum number of matches returned when `max_results` is omitted or `null`.
const DEFAULT_MAX_RESULTS: usize = 25;

/// Execute a Shotgun `query_display_name_cache` (`text_search`) RPC request.
pub(super) fn text_search(
    schema: &Schema,
    database: &Database,
    params: Option<&Value>,
    claim: Option<&Claim>,
) -> ReadResult<Value> {
    let mut database = database.open_read_only()?;
    let transaction = database.transaction()?;
    super::write::initialize_actor(schema, &transaction, claim)?;
    super::user_state::initialize(&transaction)?;
    let result = text_search_in_transaction(schema, &transaction, params)?;
    transaction.commit()?;
    Ok(result)
}

/// Execute `query_display_name_cache` inside an existing read transaction.
fn text_search_in_transaction(
    schema: &Schema,
    transaction: &Connection,
    params: Option<&Value>,
) -> ReadResult<Value> {
    register_read_functions(transaction)?;
    let prefs = SitePreferences::load(transaction)?;
    let params_val = params.unwrap_or(&Value::Null);
    let Some(params_obj) = params_val.as_object() else {
        return Err(fault("Invalid query_display_name_cache parameters"));
    };

    // Validate `text` parameter: must be a string of at least 3 characters (before trimming).
    let Some(raw_text) = params_obj.get("text").and_then(Value::as_str) else {
        return Err(fault(format!(
            "API query_display_name_cache() 'text' missing:\n{}",
            ruby_value(params_val)
        )));
    };
    let rest = params_obj
        .get("_fake_sg_rest")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    // REST checks its filters like a read does, before anything else; JSON-RPC
    // searches don't check them (see `settle_unknown_fields`).
    if rest && let Some(types) = params_obj.get("entity_types").and_then(Value::as_object) {
        for (etype, filters) in types {
            if let Some(entity) = schema.entities.get(etype) {
                validate_filters(
                    schema,
                    etype,
                    entity,
                    filters,
                    ReadStyle::Rest,
                    "_text_search",
                )?;
            }
        }
    }
    let min_len = if rest { 2 } else { 3 };
    if raw_text.chars().count() < min_len {
        return Err(fault(format!(
            "API query_display_name_cache() query text too short! must be {min_len} or more characters :\n{}",
            ruby_value(params_val)
        )));
    }

    // Validate `max_results`.
    let max_results = match params_obj.get("max_results") {
        None | Some(Value::Null) => DEFAULT_MAX_RESULTS,
        Some(Value::Number(n)) => {
            let Some(v) = n.as_i64() else {
                return Err(fault(
                    "API query_display_name_cache() 'max_results' must be an integer",
                ));
            };
            if v < 0 {
                return Err(fault(
                    "API query_display_name_cache() 'max_results' must not be negative",
                ));
            }
            v as usize
        }
        Some(_) => {
            return Err(fault(
                "API query_display_name_cache() 'max_results' must be an integer",
            ));
        }
    };

    // Parse `project_ids`.
    let project_ids: BTreeSet<i64> = match params_obj.get("project_ids") {
        None | Some(Value::Null) => BTreeSet::new(),
        Some(Value::Array(items)) => items.iter().filter_map(Value::as_i64).collect(),
        Some(_) => {
            return Err(fault(
                "API query_display_name_cache() 'project_ids' must be an array",
            ));
        }
    };

    // Validate `entity_types` keys and collect per-entity filter objects.
    let target_entities: Vec<(&str, &Entity, Option<&Value>)> =
        match params_obj.get("entity_types").and_then(Value::as_object) {
            Some(map) if !map.is_empty() => {
                let mut targets = Vec::with_capacity(map.len());
                for (etype, filter_val) in map {
                    let Some((key, entity)) = schema
                        .entities
                        .get_key_value(etype)
                        .filter(|(k, e)| e.official_schema.is_some() && prefs.is_entity_enabled(k))
                    else {
                        return Err(fault(format!(
                            "API query_display_name_cache() invalid entity type. Found: {etype}"
                        )));
                    };
                    if !filter_val.is_object() {
                        return Err(fault(format!(
                            "API query_display_name_cache() invalid filter for {key}"
                        )));
                    }
                    targets.push((key.as_str(), entity, Some(filter_val)));
                }
                targets
            }
            _ => schema
                .entities
                .iter()
                .filter(|(etype, entity)| {
                    entity.official_schema.is_some()
                        && prefs.is_entity_enabled(etype)
                        && !etype.ends_with("Connection")
                        && entity.fields.contains_key("cached_display_name")
                })
                .map(|(etype, entity)| (etype.as_str(), entity, None))
                .collect(),
        };

    // Tokenize search text: HTML-escape, lowercase, split on whitespace.
    let terms: Vec<String> = html_escape(raw_text)
        .to_lowercase()
        .split_whitespace()
        .map(str::to_owned)
        .collect();

    if terms.is_empty() || max_results == 0 {
        return Ok(json!({
            "matches": [],
            "terms": terms,
        }));
    }

    let has_retired = has_retired_table(transaction)?;
    let clock: String = transaction.query_row("SELECT datetime('now')", [], |row| row.get(0))?;
    let permissions = super::permissions::ReadPermissions::load(schema, transaction)?;
    let archived_projects = load_archived_project_ids(schema, transaction)?;
    let mut display_cache: BTreeMap<(String, i64), Option<String>> = BTreeMap::new();
    let mut candidates: Vec<MatchCandidate> = Vec::new();

    for (etype, entity, filter_opt) in target_entities {
        if !table_exists(transaction, etype)? {
            continue;
        }
        let visibility = if let Some(permissions) = &permissions {
            if permissions.entity_rule(etype)?.is_some() {
                continue;
            }
            permissions.condition(schema, etype, &clock, has_retired)?
        } else {
            None
        };
        collect_entity_matches(
            schema,
            transaction,
            etype,
            entity,
            filter_opt,
            &terms,
            &project_ids,
            &archived_projects,
            &clock,
            has_retired,
            visibility,
            &mut display_cache,
            &mut candidates,
        )?;
    }

    // Rank candidates using Shotgun's `display_name_caches` ORDER BY expression:
    // 1. POSITION(first_term IN match_text) ASC
    // 2. POSITION('\n' IN REPLACE(match_text, first_term, '')) ASC
    // 3. LOWER(match_text) ASC
    // 4. id ASC
    let first_term = &terms[0];
    candidates.sort_by(|a, b| {
        let a_pos1 = a.match_text.find(first_term).unwrap_or(usize::MAX);
        let b_pos1 = b.match_text.find(first_term).unwrap_or(usize::MAX);
        let a_pos2 = a
            .match_text
            .replace(first_term, "")
            .find('\n')
            .map_or(0, |p| p + 1);
        let b_pos2 = b
            .match_text
            .replace(first_term, "")
            .find('\n')
            .map_or(0, |p| p + 1);
        a_pos1
            .cmp(&b_pos1)
            .then_with(|| a_pos2.cmp(&b_pos2))
            .then_with(|| a.match_text.cmp(&b.match_text))
            .then_with(|| a.entity_type.cmp(&b.entity_type))
            .then_with(|| a.id.cmp(&b.id))
    });

    candidates.truncate(max_results);
    let matches: Vec<Value> = candidates
        .into_iter()
        .map(MatchCandidate::into_json)
        .collect();

    Ok(json!({
        "matches": matches,
        "terms": terms,
    }))
}

/// One matching entity record prior to final ranking and serialization.
struct MatchCandidate {
    id: i64,
    entity_type: String,
    name: String,
    project_id: Option<i64>,
    links: [String; 2],
    status: Option<String>,
    image: Option<Option<String>>,
    match_text: String,
}

impl MatchCandidate {
    /// Convert this candidate into Shotgun's wire JSON match object.
    fn into_json(self) -> Value {
        let mut obj = Map::new();
        obj.insert("id".to_owned(), json!(self.id));
        obj.insert("type".to_owned(), json!(self.entity_type));
        obj.insert("name".to_owned(), json!(self.name));
        obj.insert("project_id".to_owned(), json!(self.project_id));
        obj.insert("links".to_owned(), json!(self.links));
        obj.insert("status".to_owned(), json!(self.status));
        if let Some(image_val) = self.image {
            obj.insert("image".to_owned(), json!(image_val));
        }
        Value::Object(obj)
    }
}

/// Escape HTML metacharacters to match Shotgun's `text_search` term sanitization.
fn html_escape(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            _ => out.push(ch),
        }
    }
    out
}

/// Check whether the SQLite table for `entity_type` exists in the database.
fn table_exists(transaction: &Connection, entity_type: &str) -> ReadResult<bool> {
    let exists: bool = transaction.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1)",
        [entity_type],
        |row| row.get(0),
    )?;
    Ok(exists)
}

/// Load IDs of all archived projects so they can be excluded when `project_ids` is empty.
fn load_archived_project_ids(
    schema: &Schema,
    transaction: &Connection,
) -> ReadResult<BTreeSet<i64>> {
    let Some(project) = schema.entities.get("Project") else {
        return Ok(BTreeSet::new());
    };
    if !table_exists(transaction, "Project")? {
        return Ok(BTreeSet::new());
    }
    let Some(archived_col) = project
        .fields
        .get("archived")
        .and_then(|f| f.storage.scalar_column())
    else {
        return Ok(BTreeSet::new());
    };
    let mut stmt = transaction.prepare(&format!(
        "SELECT id FROM \"Project\" WHERE {} = 1",
        schema::quote(archived_col)
    ))?;
    let ids = stmt
        .query_map([], |row| row.get::<_, i64>(0))?
        .collect::<std::result::Result<BTreeSet<_>, _>>()?;
    Ok(ids)
}

/// Replace conditions on fields that don't exist with one that always or never matches.
///
/// Instead of faulting, the source's JSON-RPC search treats such a field, `tag_list` included, as
/// if it held whatever it is compared with, though never null: only null
/// comparisons and negative relations fail.
fn settle_unknown_fields(schema: &Schema, etype: &str, entity: &Entity, node: &mut Value) {
    match node {
        Value::Array(nodes) => {
            for node in nodes {
                settle_unknown_fields(schema, etype, entity, node);
            }
        }
        Value::Object(object) => {
            if let Some(conditions) = object.get_mut("conditions") {
                settle_unknown_fields(schema, etype, entity, conditions);
                return;
            }
            let Some(path) = object.get("path").and_then(Value::as_str) else {
                return;
            };
            if path_exists(schema, etype, entity, path) {
                return;
            }
            let relation = object.get("relation").and_then(Value::as_str).unwrap_or("");
            let negative = relation.starts_with("not_") || relation.contains("_not");
            let null = matches!(
                object
                    .get("values")
                    .and_then(Value::as_array)
                    .map(Vec::as_slice),
                Some([Value::Null])
            );
            let operator = if negative == null { "and" } else { "or" };
            // An empty `and` group matches everything, and an empty `or` group nothing.
            *node = json!({"logical_operator": operator, "conditions": []});
        }
        _ => {}
    }
}

/// Query one entity type and append all records matching `terms` and filters to `candidates`.
#[allow(
    clippy::too_many_arguments,
    reason = "Entity search requires schema, transaction, entity metadata, filters, terms, project scoping, and caches"
)]
fn collect_entity_matches(
    schema: &Schema,
    transaction: &Connection,
    etype: &str,
    entity: &Entity,
    filter_opt: Option<&Value>,
    terms: &[String],
    project_ids: &BTreeSet<i64>,
    archived_projects: &BTreeSet<i64>,
    clock: &str,
    has_retired: bool,
    visibility: Option<SqlExpr>,
    display_cache: &mut BTreeMap<(String, i64), Option<String>>,
    candidates: &mut Vec<MatchCandidate>,
) -> ReadResult<()> {
    let Some(display_col) = entity
        .fields
        .get("cached_display_name")
        .and_then(|f| f.storage.scalar_column())
    else {
        return Ok(());
    };

    let project_col = if etype == "Project" {
        Some("id")
    } else {
        entity
            .fields
            .get("project")
            .and_then(|f| f.storage.entity_columns())
            .map(|(_, id_col)| id_col)
    };
    let status_col = entity
        .fields
        .get("sg_status_list")
        .and_then(|f| f.storage.scalar_column());
    let has_image_field = entity.fields.contains_key("image");
    let image_col = entity
        .fields
        .get("image")
        .and_then(|f| f.storage.scalar_column());
    let entity_link_cols = entity
        .fields
        .get("entity")
        .and_then(|f| entity_columns(f).ok());
    let login_col = if etype == "HumanUser" {
        entity
            .fields
            .get("login")
            .and_then(|f| f.storage.scalar_column())
    } else {
        None
    };
    let folder_col = if etype == "Page" {
        entity
            .fields
            .get("folder")
            .and_then(|f| f.storage.scalar_column())
    } else {
        None
    };

    let mut select_parts = vec![
        "t.id".to_owned(),
        format!("t.{}", schema::quote(display_col)),
        project_col.map_or_else(|| "NULL".to_owned(), |c| format!("t.{}", schema::quote(c))),
        status_col.map_or_else(|| "NULL".to_owned(), |c| format!("t.{}", schema::quote(c))),
        image_col.map_or_else(|| "NULL".to_owned(), |c| format!("t.{}", schema::quote(c))),
    ];
    if let Some((kind_col, id_col)) = entity_link_cols {
        select_parts.push(format!("t.{}", schema::quote(kind_col)));
        select_parts.push(format!("t.{}", schema::quote(id_col)));
    } else if let Some(column) = login_col.or(folder_col) {
        select_parts.push(format!("t.{}", schema::quote(column)));
        select_parts.push("NULL".to_owned());
    } else {
        select_parts.push("NULL".to_owned());
        select_parts.push("NULL".to_owned());
    }

    let mut where_expr = SqlExpr::raw("1");
    if let Some(visibility) = visibility {
        where_expr.push_sql(" AND (");
        where_expr.push_expr(visibility);
        where_expr.push_sql(")");
    }

    // Exclude retired records.
    if has_retired {
        where_expr.push_sql(
            " AND NOT EXISTS (SELECT 1 FROM _fake_sg_retired_entities r WHERE r.entity_type = ",
        );
        where_expr.push_param(SqlValue::Text(etype.to_owned()));
        where_expr.push_sql(" AND r.entity_id = t.id)");
    }

    // Exclude archived Projects themselves.
    if etype == "Project"
        && let Some(arch_col) = entity
            .fields
            .get("archived")
            .and_then(|f| f.storage.scalar_column())
    {
        where_expr.push_sql(&format!(
            " AND (t.{} IS NULL OR t.{} = 0)",
            schema::quote(arch_col),
            schema::quote(arch_col)
        ));
    }

    // Exclude draft Notes.
    if etype == "Note"
        && let Some(pub_col) = entity
            .fields
            .get("publish_status")
            .and_then(|f| f.storage.scalar_column())
    {
        where_expr.push_sql(&format!(" AND t.{} IS NOT 'draft'", schema::quote(pub_col)));
    }

    // Only Pages people browse are searchable: reports, project pages, and
    // global entity pages, not layout defaults, app panes, trash, or admin pages.
    if etype == "Page"
        && let Some(category_col) = entity
            .fields
            .get("ui_category")
            .and_then(|f| f.storage.scalar_column())
    {
        where_expr.push_sql(&format!(
            " AND t.{} IN ('reports', 'project', 'global_report')",
            schema::quote(category_col)
        ));
    }

    // Apply project_ids or archived-project exclusion.
    if !project_ids.is_empty() {
        if let Some(pcol) = project_col {
            if etype == "Project" {
                where_expr.push_sql(&format!(" AND t.{} IN (", schema::quote(pcol)));
            } else {
                where_expr.push_sql(&format!(
                    " AND (t.{} IS NULL OR t.{} IN (",
                    schema::quote(pcol),
                    schema::quote(pcol)
                ));
            }
            for (idx, &pid) in project_ids.iter().enumerate() {
                if idx > 0 {
                    where_expr.push_sql(", ");
                }
                where_expr.push_param(SqlValue::Integer(pid));
            }
            if etype == "Project" {
                where_expr.push_sql(")");
            } else {
                where_expr.push_sql("))");
            }
        }
    } else if !archived_projects.is_empty()
        && let Some(pcol) = project_col
        && etype != "Project"
    {
        where_expr.push_sql(&format!(
            " AND (t.{} IS NULL OR t.{} NOT IN (",
            schema::quote(pcol),
            schema::quote(pcol)
        ));
        for (idx, &pid) in archived_projects.iter().enumerate() {
            if idx > 0 {
                where_expr.push_sql(", ");
            }
            where_expr.push_param(SqlValue::Integer(pid));
        }
        where_expr.push_sql("))");
    }

    // Apply entity-specific filter if provided and non-empty.
    if let Some(filter_val) = filter_opt {
        let has_conditions = filter_val
            .get("conditions")
            .and_then(Value::as_array)
            .is_some_and(|c| !c.is_empty());
        if has_conditions {
            let mut filter_val = filter_val.clone();
            settle_unknown_fields(schema, etype, entity, &mut filter_val);
            let expr =
                compile_filter_value(schema, etype, entity, &filter_val, clock, has_retired)?;
            where_expr.push_sql(" AND (");
            where_expr.push_expr(expr);
            where_expr.push_sql(")");
        }
    }

    let sql = format!(
        "SELECT {} FROM {} t WHERE {}",
        select_parts.join(", "),
        schema::quote(etype),
        where_expr.sql
    );
    let mut stmt = transaction.prepare(&sql)?;
    let rows = stmt
        .query_map(params_from_iter(&where_expr.params), |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, Option<String>>(1)?,
                row.get::<_, Option<i64>>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, Option<String>>(4)?,
                row.get::<_, SqlValue>(5)?,
                row.get::<_, SqlValue>(6)?,
            ))
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;

    for (id, display_opt, project_id, status, image_val, link_a, link_b) in rows {
        let Some(name) = display_opt.filter(|s| !s.is_empty()) else {
            continue;
        };
        let links = if entity_link_cols.is_some() {
            match (&link_a, &link_b) {
                (SqlValue::Text(kind), SqlValue::Integer(target_id)) => {
                    let retired = has_retired && is_retired(transaction, kind, *target_id)?;
                    if retired {
                        [String::new(), String::new()]
                    } else if let Some(target_name) =
                        cached_display(schema, transaction, display_cache, kind, *target_id)?
                    {
                        [kind.clone(), target_name]
                    } else {
                        [String::new(), String::new()]
                    }
                }
                _ => [String::new(), String::new()],
            }
        } else if login_col.is_some() {
            match link_a {
                SqlValue::Text(login) if !login.is_empty() => ["HumanUser".to_owned(), login],
                _ => [String::new(), String::new()],
            }
        } else if etype == "Page" {
            // Pages name their project, or "Global" when they have none,
            // followed by their folder.
            let context = match project_id {
                None => Some("Global".to_owned()),
                Some(pid) => cached_display(schema, transaction, display_cache, "Project", pid)?,
            };
            match (context, link_a) {
                (Some(context), SqlValue::Text(folder)) if !folder.is_empty() => {
                    ["Page".to_owned(), format!("{context} / {folder}")]
                }
                (Some(context), _) => ["Page".to_owned(), context],
                (None, _) => [String::new(), String::new()],
            }
        } else {
            [String::new(), String::new()]
        };

        let match_text = if links[1].is_empty() {
            name.to_lowercase()
        } else {
            format!("{}\n{}", name.to_lowercase(), links[1].to_lowercase())
        };

        if terms.iter().all(|term| match_text.contains(term.as_str())) {
            candidates.push(MatchCandidate {
                id,
                entity_type: etype.to_owned(),
                name,
                project_id,
                links,
                status,
                image: if has_image_field {
                    Some(image_val)
                } else {
                    None
                },
                match_text,
            });
        }
    }

    Ok(())
}

/// Check whether a referenced entity row is retired.
fn is_retired(transaction: &Connection, kind: &str, id: i64) -> ReadResult<bool> {
    let retired: bool = transaction.query_row(
        "SELECT EXISTS(SELECT 1 FROM _fake_sg_retired_entities WHERE entity_type = ?1 AND entity_id = ?2)",
        (kind, id),
        |row| row.get(0),
    )?;
    Ok(retired)
}

/// Look up and cache a linked entity's display name for the duration of one search.
fn cached_display(
    schema: &Schema,
    transaction: &Connection,
    cache: &mut BTreeMap<(String, i64), Option<String>>,
    kind: &str,
    id: i64,
) -> ReadResult<Option<String>> {
    let key = (kind.to_owned(), id);
    if let Some(cached) = cache.get(&key) {
        return Ok(cached.clone());
    }
    let name = lookup_display_name(schema, transaction, kind, id)?;
    cache.insert(key, name.clone());
    Ok(name)
}
