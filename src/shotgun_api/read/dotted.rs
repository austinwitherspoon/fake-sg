//! Resolve and query dotted field paths such as `entity.Shot.sg_sequence.Sequence.code`.
//!
//! A dotted path alternates link fields and entity type names and ends at a
//! field of the last entity type. Each link may be a single-entity or a
//! multi-entity field, and the final field may be a scalar or another link.
//! This module checks a path against the schema once and turns it into SQL for
//! filters and returned fields, following observed Shotgun behavior:
//!
//! - A link to a type the field does not allow never matches, as if it were empty.
//! - Filters through multi-entity links match when any linked record matches.
//!   Negative relations are tested as "no linked record matches the positive
//!   relation", so records without links match them.
//! - Returned fields through a multi-entity link are left out of the result.

use super::filter::{LinkContext, entity_filter, multi_filter, scalar_filter};
use super::{
    EntityRelation, MultiRoute, ParsedRelation, ReadResult, Relation, SqlExpr,
    connection_visibility, entity_columns, fault, field, multi_route, route_source,
};
use crate::schema::{self, Entity, FieldType, Schema};
use crate::shotgun_api::derived::{self, scalar_sql};
use rusqlite::types::Value as SqlValue;
use serde_json::Value;

/// One link step of a dotted path.
pub(in crate::shotgun_api) enum Hop<'a> {
    /// A single-entity link stored in a type and ID column pair.
    Single {
        kind_column: &'a str,
        id_column: &'a str,
        target: &'a str,
        /// False when the link field does not allow `target`; such a hop never matches.
        allowed: bool,
        /// A visibility condition applied only to returned values, not filters.
        visibility: Option<SqlExpr>,
    },
    /// A multi-entity link read through its connection route.
    Multi {
        owner: &'a str,
        route: MultiRoute<'a>,
        target: &'a str,
    },
}

/// A dotted path checked against the schema.
pub(in crate::shotgun_api) struct DottedPath<'a> {
    /// Link steps from the queried entity to the leaf entity.
    pub(in crate::shotgun_api) hops: Vec<Hop<'a>>,
    /// Entity type name that owns the final field.
    pub(in crate::shotgun_api) owner: &'a str,
    /// Schema of the entity type that owns the final field.
    pub(in crate::shotgun_api) entity: &'a Entity,
    /// Final field name, which may be `id`.
    pub(in crate::shotgun_api) leaf: &'a str,
}

/// Why a dotted path cannot be used, matching Shotgun's two fault kinds.
pub(in crate::shotgun_api) enum PathError {
    /// An entity type or field does not exist, or a middle field is not a link.
    Missing,
    /// The path is incomplete, or a multi-entity link names a type it does not allow.
    Unreadable,
}

impl<'a> DottedPath<'a> {
    /// Check each part of `path` against the schema, starting at the queried entity.
    ///
    /// Returns `Ok(Err(..))` for paths Shotgun rejects, and `Err` only for
    /// unexpected schema problems such as missing connection routing.
    pub(in crate::shotgun_api) fn resolve(
        schema: &'a Schema,
        root: &'a str,
        root_entity: &'a Entity,
        path: &'a str,
    ) -> ReadResult<Result<Self, PathError>> {
        let parts: Vec<&str> = path.split('.').collect();
        let mut owner = root;
        let mut entity = root_entity;
        let mut hops = Vec::new();
        let mut index = 0;
        loop {
            let name = parts[index];
            if index + 1 == parts.len() {
                if name != "id" && !entity.fields.contains_key(name) {
                    return Ok(Err(PathError::Missing));
                }
                return Ok(Ok(Self {
                    hops,
                    owner,
                    entity,
                    leaf: name,
                }));
            }
            let Some(link) = entity.fields.get(name) else {
                return Ok(Err(PathError::Missing));
            };
            let allowed_types = match &link.data_type {
                FieldType::Entity(metadata) => metadata.allowed_types()?,
                FieldType::MultiEntity(metadata) => metadata.allowed_types()?,
                // Pipeline step columns hold the entity's Tasks on that Step.
                FieldType::PivotColumn(_) => Some(vec!["Task"]),
                _ => return Ok(Err(PathError::Missing)),
            };
            if index + 2 == parts.len() || derived::unfollowable(owner, name) {
                return Ok(Err(PathError::Unreadable));
            }
            let target_name = parts[index + 1];
            let Some((target, target_entity)) = schema
                .entities
                .get_key_value(target_name)
                .filter(|(_, target)| target.official_schema.is_some())
            else {
                return Ok(Err(PathError::Missing));
            };
            let allowed = allowed_types.is_none_or(|types| types.contains(&target_name));
            if matches!(link.data_type, FieldType::Entity(_)) {
                let (kind_column, id_column) = entity_columns(link)?;
                hops.push(Hop::Single {
                    kind_column,
                    id_column,
                    target,
                    allowed,
                    visibility: None,
                });
            } else {
                if !allowed {
                    return Ok(Err(PathError::Unreadable));
                }
                hops.push(Hop::Multi {
                    owner,
                    route: multi_route(schema, owner, name, link)?,
                    target,
                });
            }
            owner = target;
            entity = target_entity;
            index += 2;
        }
    }

    /// Whether any hop goes through a multi-entity link.
    pub(in crate::shotgun_api) fn has_multi_hop(&self) -> bool {
        self.hops.iter().any(|hop| matches!(hop, Hop::Multi { .. }))
    }

    /// Whether every single-entity hop names a type its field allows.
    pub(in crate::shotgun_api) fn all_allowed(&self) -> bool {
        self.hops
            .iter()
            .all(|hop| !matches!(hop, Hop::Single { allowed: false, .. }))
    }

    /// Null out a projected path when any linked entity type is hidden.
    pub(super) fn hide_denied_entities(
        &mut self,
        permissions: &super::super::permissions::ReadPermissions,
        schema: &Schema,
        clock: &str,
        has_retired_table: bool,
    ) -> ReadResult<()> {
        for hop in &mut self.hops {
            if let Hop::Single {
                target,
                allowed,
                visibility,
                ..
            } = hop
            {
                if permissions.entity_rule(target)?.is_some() {
                    *allowed = false;
                } else {
                    *visibility =
                        permissions.condition(schema, target, clock, has_retired_table)?;
                }
            }
        }
        Ok(())
    }

    /// The final field's type, or `None` for `id`.
    pub(in crate::shotgun_api) fn leaf_type(&self) -> ReadResult<Option<&'a FieldType>> {
        if self.leaf == "id" {
            return Ok(None);
        }
        Ok(Some(&field(self.entity, self.leaf)?.data_type))
    }
}

/// Build a correlated scalar subquery that reads `column` after single-entity hops.
///
/// The value is `NULL` when a link is empty, points at another type, or
/// points at a retired record. Callers must only pass single-entity hops.
pub(in crate::shotgun_api) fn scalar_through(
    hops: &[Hop<'_>],
    alias: &str,
    column: &str,
    has_retired_table: bool,
) -> ReadResult<SqlExpr> {
    resolve_through(
        hops,
        alias,
        &|alias| Ok(format!("{alias}.{}", schema::quote(column))),
        0,
        has_retired_table,
    )
}

/// Build SQL for a field of an entity type's row, which may be `id` or computed.
pub(in crate::shotgun_api) fn leaf_sql(
    schema: &Schema,
    owner: &str,
    entity: &Entity,
    leaf: &str,
    alias: &str,
) -> ReadResult<String> {
    if leaf == "id" {
        return Ok(format!("{alias}.id"));
    }
    scalar_sql(schema, owner, entity, leaf, alias)
}

/// Build a correlated scalar subquery for a path's final field.
///
/// `leaf` is the owning type's name, its schema, and the field, which may be
/// computed on read. See [`scalar_through`] for when the value is `NULL`.
pub(in crate::shotgun_api) fn leaf_through(
    schema: &Schema,
    hops: &[Hop<'_>],
    alias: &str,
    leaf: (&str, &Entity, &str),
    has_retired_table: bool,
) -> ReadResult<SqlExpr> {
    let (owner, entity, name) = leaf;
    resolve_through(
        hops,
        alias,
        &|alias| leaf_sql(schema, owner, entity, name, alias),
        0,
        has_retired_table,
    )
}

/// Build SQL for the value a read returns for a field of an entity type's row.
///
/// Reads show a checkbox without a value as unchecked, while filters, sorts,
/// and groups tell the two apart.
pub(in crate::shotgun_api) fn shown_sql(
    schema: &Schema,
    owner: &str,
    entity: &Entity,
    leaf: &str,
    alias: &str,
) -> ReadResult<String> {
    let sql = leaf_sql(schema, owner, entity, leaf, alias)?;
    let checkbox = entity
        .fields
        .get(leaf)
        .is_some_and(|field| matches!(field.data_type, FieldType::Checkbox(_)));
    Ok(if checkbox {
        format!("COALESCE({sql}, 0)")
    } else {
        sql
    })
}

/// Build a correlated scalar subquery for the value a read returns for a path's final field.
///
/// This is [`leaf_through`] with [`shown_sql`] at its end.
pub(in crate::shotgun_api) fn shown_through(
    schema: &Schema,
    hops: &[Hop<'_>],
    alias: &str,
    leaf: (&str, &Entity, &str),
    has_retired_table: bool,
) -> ReadResult<SqlExpr> {
    let (owner, entity, name) = leaf;
    resolve_through(
        hops,
        alias,
        &|alias| shown_sql(schema, owner, entity, name, alias),
        0,
        has_retired_table,
    )
}

/// Follow single-entity hops one nesting level at a time, giving each target
/// its own SQL alias, and read `leaf` from the last row.
fn resolve_through(
    hops: &[Hop<'_>],
    alias: &str,
    leaf: &dyn Fn(&str) -> ReadResult<String>,
    depth: usize,
    has_retired_table: bool,
) -> ReadResult<SqlExpr> {
    let Some((hop, rest)) = hops.split_first() else {
        return Ok(SqlExpr::raw(leaf(alias)?));
    };
    let Hop::Single {
        kind_column,
        id_column,
        target,
        allowed,
        visibility,
    } = hop
    else {
        return Err(fault(
            "Dotted values cannot pass through multi-entity links",
        ));
    };
    let child = format!("d{depth}");
    let inner = resolve_through(rest, &child, leaf, depth + 1, has_retired_table)?;
    let mut expr = SqlExpr::raw("(SELECT ");
    expr.push_expr(inner);
    expr.push_sql(&format!(" FROM {} {child} WHERE ", schema::quote(target)));
    expr.push_expr(single_join(
        alias,
        &child,
        kind_column,
        id_column,
        target,
        *allowed,
        has_retired_table,
    ));
    if let Some(condition) = visibility {
        expr.push_sql(&format!(
            " AND EXISTS (SELECT 1 FROM {} t WHERE t.id = {child}.id AND (",
            schema::quote(target)
        ));
        expr.push_expr(condition.clone());
        expr.push_sql("))");
    }
    expr.push_sql(")");
    Ok(expr)
}

/// Build a SQL expression giving why a returned dotted value could not follow its links.
///
/// The REST API reports these per row in `statuses`, as observed on the
/// reference: `blocked_entity` when the first link points at a retired or
/// hidden record, `no_bubble_source` when it is empty or of another type
/// or a later link cannot be followed for any reason, and `NULL` when every
/// link reaches a record. Callers must only pass single-entity hops.
pub(in crate::shotgun_api) fn bubble_status(
    hops: &[Hop<'_>],
    alias: &str,
    has_retired_table: bool,
) -> ReadResult<SqlExpr> {
    let Some(Hop::Single {
        kind_column,
        id_column,
        target,
        allowed,
        ..
    }) = hops.first()
    else {
        return Err(fault("Dotted statuses need a single-entity first link"));
    };
    let mut expr = SqlExpr::raw(format!(
        "CASE WHEN NOT EXISTS (SELECT 1 FROM {} b WHERE ",
        schema::quote(target)
    ));
    expr.push_expr(single_join(
        alias,
        "b",
        kind_column,
        id_column,
        target,
        *allowed,
        false,
    ));
    expr.push_sql(") THEN 'no_bubble_source' WHEN (");
    expr.push_expr(scalar_through(&hops[..1], alias, "id", has_retired_table)?);
    expr.push_sql(") IS NULL THEN 'blocked_entity' WHEN (");
    expr.push_expr(scalar_through(hops, alias, "id", has_retired_table)?);
    expr.push_sql(") IS NULL THEN 'no_bubble_source' END");
    Ok(expr)
}

/// Join condition from `alias`'s single-entity link to the target row `child`.
fn single_join(
    alias: &str,
    child: &str,
    kind_column: &str,
    id_column: &str,
    target: &str,
    allowed: bool,
    has_retired_table: bool,
) -> SqlExpr {
    let kind = format!("{alias}.{}", schema::quote(kind_column));
    let id = format!("{alias}.{}", schema::quote(id_column));
    let mut expr = SqlExpr::raw(format!("{kind} IS "));
    expr.push_param(SqlValue::Text(target.to_owned()));
    expr.push_sql(&format!(" AND {child}.id = {id}"));
    if !allowed {
        expr.push_sql(" AND 0");
    }
    if has_retired_table {
        expr.push_sql(&format!(
            " AND NOT EXISTS (SELECT 1 FROM _fake_sg_retired_entities r WHERE r.entity_type = {kind} AND r.entity_id = {id})"
        ));
    }
    expr
}

/// Build an `EXISTS` query that walks every hop and tests `leaf` on the final row.
///
/// `leaf` receives the SQL alias of the row that owns the final field.
fn exists_through(
    hops: &[Hop<'_>],
    alias: &str,
    depth: usize,
    has_retired_table: bool,
    leaf: &dyn Fn(&str) -> ReadResult<SqlExpr>,
) -> ReadResult<SqlExpr> {
    let Some((hop, rest)) = hops.split_first() else {
        return leaf(alias);
    };
    let child = format!("d{depth}");
    let mut expr = SqlExpr::raw("EXISTS (SELECT 1 FROM ");
    match hop {
        Hop::Single {
            kind_column,
            id_column,
            target,
            allowed,
            ..
        } => {
            expr.push_sql(&format!("{} {child} WHERE ", schema::quote(target)));
            expr.push_expr(single_join(
                alias,
                &child,
                kind_column,
                id_column,
                target,
                *allowed,
                has_retired_table,
            ));
        }
        Hop::Multi {
            owner,
            route,
            target,
        } => {
            let connection = format!("c{depth}");
            expr.push_sql(&format!(
                "{} {connection} JOIN {} {child} ON {connection}.{} IS ",
                route_source(route),
                schema::quote(target),
                schema::quote(route.target_type),
            ));
            expr.push_param(SqlValue::Text((*target).to_owned()));
            expr.push_sql(&format!(
                " AND {child}.id = {connection}.{} WHERE {connection}.{} IS ",
                schema::quote(route.target_id),
                schema::quote(route.source_type),
            ));
            expr.push_param(SqlValue::Text((*owner).to_owned()));
            expr.push_sql(&format!(
                " AND {connection}.{} = {alias}.id",
                schema::quote(route.source_id)
            ));
            if has_retired_table {
                expr.push_sql(&connection_visibility(route, &connection));
            }
        }
    }
    expr.push_sql(" AND (");
    expr.push_expr(exists_through(
        rest,
        &child,
        depth + 1,
        has_retired_table,
        leaf,
    )?);
    expr.push_sql("))");
    Ok(expr)
}

/// Build the filter for one dotted condition on the queried entity `root`.
#[allow(
    clippy::too_many_arguments,
    reason = "The filter needs schema, root entity, condition, and reference clock"
)]
pub(super) fn filter(
    schema: &Schema,
    root: &str,
    root_entity: &Entity,
    path: &str,
    relation: ParsedRelation<'_>,
    values: &[Value],
    clock: &str,
    has_retired_table: bool,
) -> ReadResult<SqlExpr> {
    let dotted = match DottedPath::resolve(schema, root, root_entity, path)? {
        Ok(dotted) => dotted,
        Err(PathError::Missing) => {
            return Err(super::validate::missing_field_fault(
                root,
                &super::validate::Condition {
                    path,
                    relation: relation.as_str(),
                    values,
                },
            ));
        }
        Err(PathError::Unreadable) => {
            return Err(super::validate::crud_error(root));
        }
    };
    let owner = dotted.owner;
    let entity = dotted.entity;
    let leaf = dotted.leaf;
    let leaf_type = dotted.leaf_type()?;
    match leaf_type {
        Some(FieldType::Entity(_) | FieldType::MultiEntity(_)) => {
            let link = field(entity, leaf)?;
            let (positive, negate) = positive_link_relation(relation, values);
            let is_multi = matches!(link.data_type, FieldType::MultiEntity(_));
            let predicate = |alias: &str| {
                let context = LinkContext {
                    root,
                    owner,
                    alias,
                    path,
                };
                if is_multi {
                    multi_filter(schema, context, link, positive, values, has_retired_table)
                } else {
                    entity_filter(schema, context, link, positive, values, has_retired_table)
                }
            };
            let matched = exists_through(&dotted.hops, "t", 0, has_retired_table, &predicate)?;
            Ok(negated(matched, negate))
        }
        // An empty `contains` matches every record and `not_contains` none, and an
        // empty `starts_with` or `ends_with` matches any record with a linked target.
        Some(FieldType::Text(_) | FieldType::List(_) | FieldType::StatusList(_))
            if !dotted.has_multi_hop()
                && values == [Value::String(String::new())]
                && matches!(
                    relation,
                    ParsedRelation::Known(
                        Relation::Contains
                            | Relation::NotContains
                            | Relation::StartsWith
                            | Relation::EndsWith
                    )
                ) =>
        {
            Ok(match relation {
                ParsedRelation::Known(Relation::Contains) => SqlExpr::raw("1"),
                ParsedRelation::Known(Relation::NotContains) => SqlExpr::raw("0"),
                _ => SqlExpr::wrap(
                    "(",
                    scalar_through(&dotted.hops, "t", "id", has_retired_table)?,
                    " IS NOT NULL)",
                ),
            })
        }
        _ if !dotted.has_multi_hop() => {
            let column = leaf_through(
                schema,
                &dotted.hops,
                "t",
                (owner, entity, leaf),
                has_retired_table,
            )?;
            scalar_filter(
                root, owner, entity, leaf, path, relation, values, clock, column,
            )
        }
        _ => {
            let empty_value = values == [Value::String(String::new())];
            // Shotgun treats empty containment operands as constants on dotted JSONB paths.
            if matches!(leaf_type, Some(FieldType::Jsonb(_))) && empty_value {
                match relation {
                    ParsedRelation::Known(Relation::Contains) => return Ok(SqlExpr::raw("1")),
                    ParsedRelation::Known(Relation::NotContains) => {
                        return Ok(SqlExpr::raw("0"));
                    }
                    _ => {}
                }
            }
            let text_like = matches!(
                leaf_type,
                Some(
                    FieldType::Text(_)
                        | FieldType::List(_)
                        | FieldType::StatusList(_)
                        | FieldType::Date(_)
                )
            );
            // Shotgun treats an empty text or date operand as null through multi-entity
            // links, so `in` and `not_in` behave like `is` and `is_not` null.
            if text_like && empty_value {
                match relation {
                    ParsedRelation::Known(Relation::Contains) => return Ok(SqlExpr::raw("1")),
                    ParsedRelation::Known(Relation::NotContains) => {
                        return Ok(SqlExpr::raw("0"));
                    }
                    _ => {}
                }
            }
            let null_value = [Value::Null];
            let (relation, values) = match (leaf_type, relation, empty_value) {
                (
                    Some(FieldType::Jsonb(_) | FieldType::EntityType(_)),
                    ParsedRelation::Known(Relation::Is | Relation::IsNot),
                    true,
                ) => (relation, null_value.as_slice()),
                (_, ParsedRelation::Known(Relation::Is | Relation::In), true) if text_like => {
                    (ParsedRelation::Known(Relation::Is), null_value.as_slice())
                }
                (_, ParsedRelation::Known(Relation::IsNot | Relation::NotIn), true)
                    if text_like =>
                {
                    (
                        ParsedRelation::Known(Relation::IsNot),
                        null_value.as_slice(),
                    )
                }
                _ => (relation, values),
            };
            let Some((positive, negate)) = positive_scalar_relation(relation, values) else {
                // Report the leaf type's own fault for relations it does not support.
                scalar_filter(
                    root,
                    owner,
                    entity,
                    leaf,
                    path,
                    relation,
                    values,
                    clock,
                    SqlExpr::raw("NULL"),
                )?;
                return Err(fault(format!(
                    "Dotted multi-entity filter {:?} is not implemented",
                    relation.as_str()
                )));
            };
            let predicate = |alias: &str| {
                scalar_filter(
                    root,
                    owner,
                    entity,
                    leaf,
                    path,
                    positive,
                    values,
                    clock,
                    SqlExpr::raw(leaf_sql(schema, owner, entity, leaf, alias)?),
                )
            };
            let matched = exists_through(&dotted.hops, "t", 0, has_retired_table, &predicate)?;
            Ok(negated(matched, negate))
        }
    }
}

/// Wrap an expression in `NOT (...)` when `negate` is set.
fn negated(expr: SqlExpr, negate: bool) -> SqlExpr {
    if negate {
        SqlExpr::wrap("NOT (", expr, ")")
    } else {
        expr
    }
}

/// Turn a link relation into its positive form and whether to negate the match.
///
/// Through links, Shotgun tests negative relations as "no reachable record
/// matches the positive relation", so missing links match them.
fn positive_link_relation<'a>(
    relation: ParsedRelation<'a>,
    values: &[Value],
) -> (ParsedRelation<'a>, bool) {
    let null = values == [Value::Null];
    match EntityRelation::from_parsed(relation) {
        Some(EntityRelation::Is) if null => (ParsedRelation::Known(Relation::IsNot), true),
        // `open_notes` counts different Notes for these, so the relation is kept.
        Some(EntityRelation::TypeIs) if null => (ParsedRelation::Known(Relation::TypeIsNot), true),
        Some(EntityRelation::IsNot | EntityRelation::TypeIsNot) if null => (relation, false),
        Some(EntityRelation::IsNot) => (ParsedRelation::Known(Relation::Is), true),
        Some(EntityRelation::NotIn) => (ParsedRelation::Known(Relation::In), true),
        Some(EntityRelation::TypeIsNot) => (ParsedRelation::Known(Relation::TypeIs), true),
        Some(EntityRelation::NameNotContains) => {
            (ParsedRelation::Known(Relation::NameContains), true)
        }
        _ => (relation, false),
    }
}

/// Turn a scalar relation into its positive form and whether to negate the match.
///
/// Returns `None` for relations Shotgun does not accept through multi-entity links.
fn positive_scalar_relation<'a>(
    relation: ParsedRelation<'a>,
    values: &[Value],
) -> Option<(ParsedRelation<'a>, bool)> {
    let null = values == [Value::Null];
    Some(match relation {
        ParsedRelation::Known(Relation::IsNot) if null => (relation, false),
        ParsedRelation::Known(Relation::Is) if null => {
            (ParsedRelation::Known(Relation::IsNot), true)
        }
        ParsedRelation::Known(Relation::IsNot) => (ParsedRelation::Known(Relation::Is), true),
        ParsedRelation::Known(Relation::NotContains) => {
            (ParsedRelation::Known(Relation::Contains), true)
        }
        ParsedRelation::Known(Relation::NotIn) => (ParsedRelation::Known(Relation::In), true),
        ParsedRelation::Known(Relation::NotInLast) => {
            (ParsedRelation::Known(Relation::InLast), true)
        }
        ParsedRelation::Known(Relation::NotInNext) => {
            (ParsedRelation::Known(Relation::InNext), true)
        }
        ParsedRelation::Known(
            Relation::Is
            | Relation::Contains
            | Relation::StartsWith
            | Relation::EndsWith
            | Relation::GreaterThan
            | Relation::LessThan
            | Relation::Between
            | Relation::In
            | Relation::InLast
            | Relation::InNext
            | Relation::InCalendarDay
            | Relation::InCalendarWeek
            | Relation::InCalendarMonth
            | Relation::InCalendarYear,
        ) => (relation, false),
        ParsedRelation::Known(
            Relation::NotBetween
            | Relation::TypeIs
            | Relation::TypeIsNot
            | Relation::NameIs
            | Relation::NameContains
            | Relation::NameNotContains,
        )
        | ParsedRelation::Unknown(_) => return None,
    })
}
