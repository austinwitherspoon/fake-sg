//! Infer individual connection entities for multi-entity fields with hidden joins.
//!
//! Original server metadata stays unchanged; generated routing and fields are
//! recorded separately so consumers can distinguish inference from observation.

use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    error::Error,
    io,
};

use serde_json::{Value, json};

use crate::schema::{Entity, Field as SchemaField, FieldStorage, FieldType, Metadata, Schema};

use super::is_computed;

type FieldKey = (String, String);
type Result<T> = std::result::Result<T, Box<dyn Error + Send + Sync>>;

/// A server-reported field and its unmodified metadata.
struct Field {
    entity: String,
    name: String,
    data_type: FieldType,
}

impl Field {
    /// Identify a field independently of its display name.
    fn key(&self) -> FieldKey {
        (self.entity.clone(), self.name.clone())
    }

    /// Return the official schema JSON, if present.
    fn official(&self) -> Option<&Value> {
        self.data_type.metadata().official.as_ref()
    }

    /// Return the JavaScript schema JSON, if present.
    fn javascript(&self) -> Option<&Value> {
        self.data_type.metadata().javascript.as_ref()
    }

    /// Return whether this field is a single-entity reference.
    fn is_entity(&self) -> bool {
        matches!(self.data_type, FieldType::Entity(_))
    }

    /// Return whether this field is a multi-entity relationship.
    fn is_multi_entity(&self) -> bool {
        matches!(self.data_type, FieldType::MultiEntity(_))
    }

    /// Return the known connection entity, if the web schema names one.
    fn join(&self) -> Option<&str> {
        self.javascript()?
            .get("through_join_entity_type")?
            .as_str()
            .filter(|name| !name.is_empty())
    }

    /// Read allowed entity types without treating a missing list as an empty list.
    fn allowed_types(&self) -> Result<Option<BTreeSet<String>>> {
        let value = self
            .javascript()
            .and_then(|js| js.get("allowed_entity_types"))
            .filter(|value| !value.is_null())
            .or_else(|| {
                self.official()
                    .and_then(|api| api.pointer("/properties/valid_types/value"))
                    .filter(|value| !value.is_null())
            });
        value
            .map(|value| {
                let values = value.as_array().ok_or_else(|| {
                    io::Error::other(format!(
                        "{}.{} has invalid allowed entity types",
                        self.entity, self.name
                    ))
                })?;
                values
                    .iter()
                    .map(|item| {
                        item.as_str().map(str::to_owned).ok_or_else(|| {
                            io::Error::other(format!(
                                "{}.{} has an invalid allowed entity type",
                                self.entity, self.name
                            ))
                        })
                    })
                    .collect::<std::result::Result<BTreeSet<_>, _>>()
            })
            .transpose()
            .map_err(Into::into)
    }

    /// Collect the possible inverse field references in the server metadata.
    fn references(&self) -> BTreeSet<FieldKey> {
        let mut references = BTreeSet::new();
        let Some(js) = self.javascript() else {
            return references;
        };
        let inverse = js.get("inverse_association");
        let values: Vec<&Value> = match inverse {
            Some(Value::Array(values)) => values.iter().collect(),
            Some(value) => vec![value],
            None => Vec::new(),
        };
        for value in values {
            if let Some((entity, name)) = value.as_str().and_then(|s| s.split_once('.')) {
                references.insert((entity.to_owned(), name.to_owned()));
            }
        }
        for property in ["reverse_of", "parent_of", "flip_side_of", "primary_side_of"] {
            if let Some(value) = js.get(property) {
                let entity = value
                    .get("entity_type_name")
                    .or_else(|| value.get("entity_type"))
                    .and_then(Value::as_str);
                let name = value
                    .get("name")
                    .or_else(|| value.get("field_name"))
                    .and_then(Value::as_str);
                if let (Some(entity), Some(name)) = (entity, name) {
                    references.insert((entity.to_owned(), name.to_owned()));
                }
            }
        }
        references
    }
}

/// Collect the original fields before adding inferred fields to the schema.
fn read_fields(schema: &Schema) -> BTreeMap<FieldKey, Field> {
    let mut fields = BTreeMap::new();
    for (entity, entity_schema) in &schema.entities {
        for (name, original) in &entity_schema.fields {
            let field = Field {
                entity: entity.clone(),
                name: name.clone(),
                data_type: original.data_type.clone(),
            };
            fields.insert(field.key(), field);
        }
    }
    fields
}

/// Recognize reverse lookups of single-entity fields, which do not need a join table.
fn is_single_reverse(field: &Field, fields: &BTreeMap<FieldKey, Field>) -> bool {
    let explicit_reverse = field.javascript().is_some_and(|js| {
        ["reverse_of", "parent_of"]
            .iter()
            .any(|property| js.get(property).is_some_and(|value| !value.is_null()))
    });
    let references = field.references();
    let references_single = references
        .iter()
        .any(|key| fields.get(key).is_some_and(Field::is_entity));
    let references_multi = references
        .iter()
        .any(|key| fields.get(key).is_some_and(Field::is_multi_entity));
    references_single
        || (explicit_reverse && !references_multi)
        || fields
            .values()
            .any(|other| other.is_entity() && other.references().contains(&field.key()))
}

/// Determine whether another multi-entity field is the opposite side of this field.
fn is_peer(field: &Field, other: &Field) -> Result<bool> {
    if field.key() == other.key() || !other.is_multi_entity() {
        return Ok(false);
    }
    if is_computed(&other.data_type, other.javascript()) {
        return Ok(false);
    }
    if field.references().contains(&other.key()) || other.references().contains(&field.key()) {
        return Ok(true);
    }
    let through_field = other
        .javascript()
        .and_then(|js| js.get("through_join_field"))
        .and_then(Value::as_str);
    Ok(other.join().is_some()
        && through_field == Some(field.name.as_str())
        && other
            .allowed_types()?
            .is_some_and(|types| types.contains(&field.entity))
        && field
            .allowed_types()?
            .is_some_and(|types| types.contains(&other.entity)))
}

/// Group linked fields into opposite sides, rejecting inconsistent relationship cycles.
fn relationship_group<'a>(
    field: &'a Field,
    candidates: &[&'a Field],
) -> Result<Option<Vec<(&'a Field, bool)>>> {
    let mut sides = BTreeMap::from([(field.key(), false)]);
    let mut queue = VecDeque::from([field]);
    while let Some(current) = queue.pop_front() {
        let opposite = !sides[&current.key()];
        for other in candidates {
            if !is_peer(current, other)? && !is_peer(other, current)? {
                continue;
            }
            match sides.get(&other.key()) {
                Some(side) if *side != opposite => return Ok(None),
                Some(_) => {}
                None => {
                    sides.insert(other.key(), opposite);
                    queue.push_back(other);
                }
            }
        }
    }
    Ok(Some(
        candidates
            .iter()
            .filter_map(|field| sides.get(&field.key()).map(|side| (*field, *side)))
            .collect(),
    ))
}

/// Find a non-conflicting name using SQLite's case-insensitive identifier rules.
fn unique_name(base: &str, used: &mut BTreeSet<String>) -> String {
    let mut name = base.to_owned();
    while !used.insert(name.to_ascii_lowercase()) {
        name.push('_');
    }
    name
}

/// Insert a synthetic field without claiming it came from the server.
fn insert_field(
    schema: &mut Schema,
    entity: &str,
    name: &str,
    data_type: &str,
    storage: FieldStorage,
    metadata: &Value,
) -> Result<()> {
    let fields = &mut schema
        .entities
        .get_mut(entity)
        .ok_or_else(|| io::Error::other(format!("missing entity {entity:?}")))?
        .fields;
    let field = SchemaField {
        display_column_id: None,
        data_type: FieldType::new(data_type, Metadata::new(None, None, Some(metadata.clone())))?,
        display_name: None,
        description: None,
        storage,
    };
    if fields.insert(name.to_owned(), field).is_some() {
        return Err(io::Error::other(format!("duplicate inferred field {entity}.{name}")).into());
    }
    Ok(())
}

/// Create a connection entity and its ID field when the server omitted its structure.
fn create_entity(schema: &mut Schema, join: &str, synthetic: bool) -> Result<()> {
    let metadata = if synthetic {
        json!({"name": join, "fake_sg_synthetic": true})
    } else {
        json!({"name": join, "fake_sg_inferred": true})
    };
    if schema
        .entities
        .insert(
            join.to_owned(),
            Entity {
                inferred_schema: Some(metadata),
                ..Entity::default()
            },
        )
        .is_some()
    {
        return Err(io::Error::other(format!("duplicate inferred entity {join:?}")).into());
    }
    insert_field(
        schema,
        join,
        "id",
        "number",
        FieldStorage::Scalar("id".to_owned()),
        &json!({"name": "id", "entity_type": join, "data_type": "number", "fake_sg_synthetic": true}),
    )?;
    Ok(())
}

/// Add a synthetic entity reference and its physical type and ID mappings to a join.
fn add_endpoint(
    schema: &mut Schema,
    join: &str,
    preferred_name: &str,
    allowed_types: Option<&BTreeSet<String>>,
    inverse: &[String],
) -> Result<String> {
    let mut used = BTreeSet::from(["id".to_owned()]);
    let entity = schema
        .entities
        .get(join)
        .ok_or_else(|| io::Error::other(format!("missing entity {join:?}")))?;
    for (name, field) in &entity.fields {
        used.insert(name.to_ascii_lowercase());
        match &field.storage {
            FieldStorage::None => {}
            FieldStorage::Scalar(column) => {
                used.insert(column.to_ascii_lowercase());
            }
            FieldStorage::EntityRef {
                type_column,
                id_column,
            } => {
                used.insert(type_column.to_ascii_lowercase());
                used.insert(id_column.to_ascii_lowercase());
            }
        }
    }
    let mut name = preferred_name.to_owned();
    while used.contains(&name.to_ascii_lowercase())
        || used.contains(&format!("{name}__type").to_ascii_lowercase())
        || used.contains(&format!("{name}__id").to_ascii_lowercase())
    {
        name.push('_');
    }
    let type_column = format!("{name}__type");
    let id_column = format!("{name}__id");
    let metadata = json!({
        "name": name,
        "entity_type": join,
        "data_type": "entity",
        "allowed_entity_types": allowed_types,
        "inverse_association": inverse,
        "fake_sg_synthetic": true,
    });
    insert_field(
        schema,
        join,
        &name,
        "entity",
        FieldStorage::EntityRef {
            type_column,
            id_column,
        },
        &metadata,
    )?;
    Ok(name)
}

/// Create a reverse collection for a synthetic endpoint and return its field name.
fn add_backlink(schema: &mut Schema, field: &Field, join: &str, endpoint: &str) -> Result<String> {
    let mut used: BTreeSet<String> = schema
        .entities
        .get(&field.entity)
        .ok_or_else(|| io::Error::other(format!("missing entity {:?}", field.entity)))?
        .fields
        .keys()
        .map(|name| name.to_ascii_lowercase())
        .collect();
    let name = unique_name(&format!("_fake_sg_{}_connections", field.name), &mut used);
    let metadata = json!({
        "name": name,
        "entity_type": field.entity,
        "data_type": "multi_entity",
        "allowed_entity_types": [join],
        "reverse_of": {"entity_type_name": join, "name": endpoint},
        "fake_sg_synthetic": true,
    });
    insert_field(
        schema,
        &field.entity,
        &name,
        "multi_entity",
        FieldStorage::None,
        &metadata,
    )?;
    Ok(name)
}

/// Structured inferred routing metadata for a connection-backed multi-entity field.
struct InferredRoute<'a> {
    join: &'a str,
    through_field: Option<&'a str>,
    source: &'a str,
    target: &'a str,
    inverse: Option<Vec<String>>,
}

impl InferredRoute<'_> {
    /// Serialize this inferred route into the schema's `inferred_schema` JSON shape.
    fn to_json(&self) -> Value {
        let mut metadata = json!({
            "through_join_entity_type": self.join,
            "through_join_field": self.through_field,
            "fake_sg_source_field": self.source,
            "fake_sg_target_field": self.target,
            "fake_sg_inferred": true,
        });
        if let Some(inverse) = &self.inverse {
            metadata["inverse_association"] = json!(inverse);
        }
        metadata
    }
}

/// Record inferred routing while preserving any server-provided routing unchanged.
fn set_routing(
    schema: &mut Schema,
    field: &Field,
    peers: &[&Field],
    join: &str,
    source: &str,
    target: &str,
) -> Result<()> {
    let through_field = match field
        .javascript()
        .and_then(|js| js.get("through_join_field"))
        .and_then(Value::as_str)
        .filter(|name| !name.is_empty())
    {
        Some(name) => name.to_owned(),
        None => add_backlink(schema, field, join, source)?,
    };
    let inverse = if field
        .javascript()
        .and_then(|js| js.get("inverse_association"))
        .is_none()
        && !peers.is_empty()
    {
        Some(
            peers
                .iter()
                .map(|peer| format!("{}.{}", peer.entity, peer.name))
                .collect(),
        )
    } else {
        None
    };
    let metadata = InferredRoute {
        join,
        through_field: Some(&through_field),
        source,
        target,
        inverse,
    }
    .to_json();
    schema
        .entities
        .get_mut(&field.entity)
        .and_then(|entity| entity.fields.get_mut(&field.name))
        .ok_or_else(|| io::Error::other(format!("missing field {}.{}", field.entity, field.name)))?
        .set_inferred_schema(metadata);
    Ok(())
}

/// Generate join tables and metadata for relationships missing an explicit join.
///
/// With `only`, just those fields are given connections; the rest of the
/// schema is already routed (see [`route_added_fields`]).
pub(super) fn create_hidden_connections(
    schema: &mut Schema,
    warnings: &mut Vec<String>,
    only: Option<&BTreeSet<FieldKey>>,
) -> Result<()> {
    let fields = read_fields(schema);
    for field in fields.values().filter(|field| {
        only.is_none_or(|only| only.contains(&field.key()))
            && field.is_multi_entity()
            && field.join().is_none()
            && field.javascript().is_some_and(|js| {
                ["reverse_of", "parent_of"]
                    .iter()
                    .any(|property| js.get(property).is_some_and(|value| !value.is_null()))
            })
            && !field
                .references()
                .iter()
                .any(|key| fields.contains_key(key))
    }) {
        warnings.push(format!(
            "{}.{} has an unresolved reverse field; routing was not inferred",
            field.entity, field.name
        ));
    }
    let candidates: Vec<&Field> = fields
        .values()
        .filter(|field| {
            field.is_multi_entity()
                && !is_computed(&field.data_type, field.javascript())
                && !is_single_reverse(field, &fields)
        })
        .collect();
    let mut used_entities: BTreeSet<String> = schema
        .entities
        .keys()
        .map(|name| name.to_ascii_lowercase())
        .collect();
    let mut processed = BTreeSet::new();
    let mut reused_joins = BTreeSet::new();
    for field in &candidates {
        if field.join().is_some()
            || processed.contains(&field.key())
            || only.is_some_and(|only| !only.contains(&field.key()))
        {
            continue;
        }
        let Some(group) = relationship_group(field, &candidates)? else {
            warnings.push(format!(
                "{}.{} has conflicting reverse relationships; routing was not inferred",
                field.entity, field.name
            ));
            continue;
        };
        let joins: BTreeSet<&str> = group.iter().filter_map(|(peer, _)| peer.join()).collect();
        if joins.len() > 1 {
            warnings.push(format!(
                "{}.{} has multiple possible connection entities; routing was not inferred",
                field.entity, field.name
            ));
            continue;
        }
        let join = if let Some(join) = joins.first() {
            let join = (*join).to_owned();
            if !reused_joins.insert(join.clone()) {
                warnings.push(format!(
                    "{}.{} shares an ambiguous connection entity; routing was not inferred",
                    field.entity, field.name
                ));
                continue;
            }
            if !used_entities.contains(&join.to_ascii_lowercase()) {
                create_entity(schema, &join, false)?;
                used_entities.insert(join.to_ascii_lowercase());
            }
            join
        } else {
            let join = unique_name(
                &format!("FakeSg_{}_{}_Connection", field.entity, field.name),
                &mut used_entities,
            );
            create_entity(schema, &join, true)?;
            join
        };
        let owners: Vec<&Field> = group
            .iter()
            .filter(|(_, side)| !side)
            .map(|(f, _)| *f)
            .collect();
        let targets: Vec<&Field> = group
            .iter()
            .filter(|(_, side)| *side)
            .map(|(f, _)| *f)
            .collect();
        let owner_types: BTreeSet<String> =
            owners.iter().map(|owner| owner.entity.clone()).collect();
        let mut target_types = Some(BTreeSet::new());
        for owner in &owners {
            match (target_types.as_mut(), owner.allowed_types()?) {
                (Some(types), Some(allowed)) => types.extend(allowed),
                (_, None) => target_types = None,
                (None, Some(_)) => {}
            }
        }
        if let Some(types) = &mut target_types {
            for peer in &targets {
                if types.insert(peer.entity.clone()) {
                    warnings.push(format!(
                        "{}.{} has a reverse field on {} not listed among its allowed types",
                        field.entity, field.name, peer.entity
                    ));
                }
            }
        }
        let source = add_endpoint(
            schema,
            &join,
            "_fake_sg_source",
            Some(&owner_types),
            &owners
                .iter()
                .map(|owner| format!("{}.{}", owner.entity, owner.name))
                .collect::<Vec<_>>(),
        )?;
        let target = add_endpoint(
            schema,
            &join,
            "_fake_sg_target",
            target_types.as_ref(),
            &targets
                .iter()
                .map(|peer| format!("{}.{}", peer.entity, peer.name))
                .collect::<Vec<_>>(),
        )?;
        for owner in &owners {
            set_routing(schema, owner, &targets, &join, &source, &target)?;
            processed.insert(owner.key());
        }
        for peer in targets {
            set_routing(schema, peer, &owners, &join, &target, &source)?;
            processed.insert(peer.key());
        }
    }
    Ok(())
}

/// Attach endpoint routing for exposed joins when the web schema identifies both sides.
pub(super) fn route_exposed_connections(schema: &mut Schema) -> Result<()> {
    let fields = read_fields(schema);
    for (field, join) in fields.values().filter_map(|field| {
        if field.is_multi_entity() && !is_computed(&field.data_type, field.javascript()) {
            field.join().map(|join| (field, join))
        } else {
            None
        }
    }) {
        let Some(entity) = schema.entities.get(join) else {
            continue;
        };
        let endpoints: Vec<_> = entity
            .fields
            .iter()
            .filter(|(_, endpoint)| matches!(endpoint.data_type, FieldType::Entity(_)))
            .collect();
        let source_key = format!("{}.{}", field.entity, field.name);
        let matching: Vec<_> = endpoints
            .iter()
            .filter(|(_, endpoint)| {
                [endpoint.javascript_schema(), endpoint.inferred_schema()]
                    .into_iter()
                    .flatten()
                    .any(|metadata| match metadata.get("inverse_association") {
                        Some(Value::String(value)) => value == &source_key,
                        Some(Value::Array(values)) => values.iter().any(|v| v == &source_key),
                        _ => false,
                    })
            })
            .collect();
        if matching.len() != 1 {
            continue;
        }
        let source = matching[0].0.clone();
        let opposite: BTreeSet<String> = field
            .references()
            .iter()
            .map(|(entity, name)| format!("{entity}.{name}"))
            .collect();
        let targets: Vec<_> = endpoints
            .iter()
            .filter(|(name, endpoint)| {
                **name != source
                    && [endpoint.javascript_schema(), endpoint.inferred_schema()]
                        .into_iter()
                        .flatten()
                        .any(|metadata| match metadata.get("inverse_association") {
                            Some(Value::String(value)) => opposite.contains(value),
                            Some(Value::Array(values)) => values
                                .iter()
                                .filter_map(Value::as_str)
                                .any(|value| opposite.contains(value)),
                            _ => false,
                        })
            })
            .collect();
        let target = match targets.as_slice() {
            [target] => target.0.clone(),
            [] if endpoints.len() == 2 => {
                let Some((other_name, _)) = endpoints.iter().find(|(name, _)| **name != source)
                else {
                    continue;
                };
                (*other_name).clone()
            }
            _ => continue,
        };
        if let Some(original) = schema
            .entities
            .get_mut(&field.entity)
            .and_then(|entity| entity.fields.get_mut(&field.name))
            && original.inferred_schema().is_none()
        {
            let through_field = field
                .javascript()
                .and_then(|js| js.get("through_join_field"))
                .and_then(Value::as_str);
            original.set_inferred_schema(
                InferredRoute {
                    join,
                    through_field,
                    source: &source,
                    target: &target,
                    inverse: None,
                }
                .to_json(),
            );
        }
    }

    let mut groups: BTreeMap<String, Vec<&Field>> = BTreeMap::new();
    for (field, join) in fields.values().filter_map(|field| {
        if field.is_multi_entity() && !is_computed(&field.data_type, field.javascript()) {
            field.join().map(|join| (field, join))
        } else {
            None
        }
    }) {
        groups.entry(join.to_owned()).or_default().push(field);
    }
    for (join, group) in groups {
        let mut existing = None;
        for field in &group {
            let Some(schema_field) = schema
                .entities
                .get(&field.entity)
                .and_then(|entity| entity.fields.get(&field.name))
            else {
                continue;
            };
            let FieldType::MultiEntity(metadata) = &schema_field.data_type else {
                continue;
            };
            if let (Some(source), Some(target)) = (
                metadata.inferred_source_field()?,
                metadata.inferred_target_field()?,
            ) {
                existing = Some((*field, source.to_owned(), target.to_owned()));
                break;
            }
        }
        let (source, target, owners, destinations) = if let Some((seed, source, target)) = existing
        {
            let owners = BTreeSet::from([seed.entity.clone()]);
            let Some(destinations) = seed.allowed_types()? else {
                continue;
            };
            (source, target, owners, destinations)
        } else {
            let owner_types: BTreeSet<String> =
                group.iter().map(|field| field.entity.clone()).collect();
            let mut common: Option<BTreeSet<String>> = None;
            let mut destinations = BTreeSet::new();
            let mut complete = true;
            for field in &group {
                let Some(allowed) = field.allowed_types()? else {
                    complete = false;
                    break;
                };
                destinations.extend(allowed.iter().cloned());
                common = Some(match common {
                    Some(previous) => previous.intersection(&allowed).cloned().collect(),
                    None => allowed,
                });
            }
            if !complete
                || common.as_ref().is_none_or(|types| types.len() != 1)
                || !owner_types.is_disjoint(&destinations)
                || schema
                    .entities
                    .get(&join)
                    .is_some_and(|entity| entity.official_schema.is_some())
            {
                continue;
            }
            if !schema.entities.contains_key(&join) {
                create_entity(schema, &join, false)?;
            }
            let source = add_endpoint(
                schema,
                &join,
                "_fake_sg_source",
                Some(&owner_types),
                &group
                    .iter()
                    .map(|field| format!("{}.{}", field.entity, field.name))
                    .collect::<Vec<_>>(),
            )?;
            let target = add_endpoint(schema, &join, "_fake_sg_target", Some(&destinations), &[])?;
            (source, target, owner_types, destinations)
        };
        for field in group {
            let allowed = field.allowed_types()?;
            let Some(allowed) = allowed else { continue };
            let forward =
                !destinations.contains(&field.entity) && !allowed.is_disjoint(&destinations);
            let reverse = destinations.contains(&field.entity) && !allowed.is_disjoint(&owners);
            let (field_source, field_target) = match (forward, reverse) {
                (true, false) => (&source, &target),
                (false, true) => (&target, &source),
                _ => continue,
            };
            let Some(original) = schema
                .entities
                .get_mut(&field.entity)
                .and_then(|entity| entity.fields.get_mut(&field.name))
            else {
                return Err(io::Error::other(format!(
                    "missing source field {}.{}",
                    field.entity, field.name
                ))
                .into());
            };
            if original.inferred_schema().is_none() {
                let through_field = field
                    .javascript()
                    .and_then(|js| js.get("through_join_field"))
                    .and_then(Value::as_str);
                original.set_inferred_schema(
                    InferredRoute {
                        join: &join,
                        through_field,
                        source: field_source,
                        target: field_target,
                        inverse: None,
                    }
                    .to_json(),
                );
            }
        }
    }
    Ok(())
}

/// Route multi-entity fields added to an already-routed schema.
///
/// Enabling an entity type at runtime adds fields such as `tags` (through
/// `Tagging`), `attachments` (through `AttachmentLink`), and addressings
/// (with no exposed join). This gives them the same routing a clone would:
/// hidden relationships among `added` get their own connection entities,
/// exposed joins reuse the endpoints of fields already routed through them,
/// and those endpoints then accept the new owner type. Returns warnings for
/// fields that could not be routed.
pub(crate) fn route_added_fields(
    schema: &mut Schema,
    added: &BTreeSet<FieldKey>,
) -> Result<Vec<String>> {
    let mut warnings = Vec::new();
    create_hidden_connections(schema, &mut warnings, Some(added))?;
    route_exposed_connections(schema)?;
    for (entity, name) in added {
        let Some(field) = schema
            .entities
            .get(entity)
            .and_then(|owner| owner.fields.get(name))
        else {
            continue;
        };
        let FieldType::MultiEntity(metadata) = &field.data_type else {
            continue;
        };
        let (Some(join), Some(source)) = (
            metadata.inferred_connection()?.map(str::to_owned),
            metadata.inferred_source_field()?.map(str::to_owned),
        ) else {
            if !is_computed(&field.data_type, field.javascript_schema()) {
                warnings.push(format!("{entity}.{name} could not be routed"));
            }
            continue;
        };
        let Some(endpoint) = schema
            .entities
            .get_mut(&join)
            .and_then(|join| join.fields.get_mut(&source))
        else {
            continue;
        };
        let Some(mut inferred) = endpoint.inferred_schema().cloned() else {
            continue;
        };
        let key = format!("{entity}.{name}");
        if let Some(Value::Array(types)) = inferred.get_mut("allowed_entity_types")
            && !types.iter().any(|item| item == entity.as_str())
        {
            types.push(json!(entity));
        }
        if let Some(Value::Array(inverse)) = inferred.get_mut("inverse_association")
            && !inverse.iter().any(|item| *item == key)
        {
            inverse.push(json!(key));
        }
        endpoint.set_inferred_schema(inferred);
    }
    Ok(warnings)
}

/// Identify dynamic reverse collections that derive from single-entity references.
///
/// Matches [`is_single_reverse`] for fields without a join table, including
/// explicit `reverse_of`/`parent_of` fields whose forward entity is disabled
/// or omitted from the schema, so record cloning does not abort expecting a
/// connection table.
pub(super) fn single_reverse_fields(schema: &Schema) -> BTreeSet<FieldKey> {
    let fields = read_fields(schema);
    fields
        .values()
        .filter(|field| {
            field.is_multi_entity() && field.join().is_none() && is_single_reverse(field, &fields)
        })
        .map(Field::key)
        .collect()
}

/// Resolve an unambiguous single-entity field backing a dynamic reverse collection.
///
/// A field that doesn't accept the owner's type still counts when the
/// collection names it and nothing else fits. `Version.tasks` needs this: it
/// is the inverse of `Task.entity`, which lists Version among its types only
/// on sites that turned Tasks on for Versions.
pub(crate) fn single_reverse_route(
    schema: &Schema,
    owner: &str,
    name: &str,
) -> Result<Option<FieldKey>> {
    let fields = read_fields(schema);
    let key = (owner.to_owned(), name.to_owned());
    let Some(reverse) = fields.get(&key).filter(|field| field.is_multi_entity()) else {
        return Ok(None);
    };
    let references = reverse.references();
    let allowed = reverse.allowed_types()?;
    let mut candidates = BTreeSet::new();
    let mut named = BTreeSet::new();
    for (candidate_key, candidate) in &fields {
        if candidate.is_entity()
            && (references.contains(candidate_key) || candidate.references().contains(&key))
            && allowed
                .as_ref()
                .is_none_or(|types| types.contains(&candidate.entity))
        {
            if candidate
                .allowed_types()?
                .as_ref()
                .is_none_or(|types| types.contains(owner))
            {
                candidates.insert(candidate_key.clone());
            } else if references.contains(candidate_key) {
                named.insert(candidate_key.clone());
            }
        }
    }
    if candidates.is_empty() {
        candidates = named;
    }
    if candidates.len() > 1 {
        return Err(io::Error::other(format!(
            "{owner}.{name} has ambiguous single-entity reverse routing"
        ))
        .into());
    }
    Ok(candidates.into_iter().next())
}
