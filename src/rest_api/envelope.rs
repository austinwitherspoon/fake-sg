//! REST response envelopes: records split into attributes and relationships, and links.
//!
//! The engine returns flat records (`{"type", "id", field: value, ...}`), the
//! same values JSON-RPC sends. The REST API wraps each one as
//! `{"type", "attributes", "relationships", "id", "links"}`, in that key
//! order: direct entity and multi-entity fields become relationships, and
//! every other field, including dotted fields of any type, is an attribute.

use serde_json::{Map, Value, json};

use crate::schema::Schema;

/// Return whether a returned field is a direct entity or multi-entity link.
///
/// Dotted paths are always attributes, even when they end at a link, and
/// fields the schema does not know are treated as attributes.
fn is_relationship(schema: &Schema, entity_type: &str, field: &str) -> bool {
    !field.contains('.')
        && schema
            .entities
            .get(entity_type)
            .and_then(|entity| entity.fields.get(field))
            .is_some_and(|field| matches!(field.data_type.as_str(), "entity" | "multi_entity"))
}

/// Return the path segment REST links use for an entity type (`assets`).
///
/// This is the clone's `name_pluralized_underscored`, which keeps irregular
/// and custom-entity plurals exact. A type without JavaScript metadata falls
/// back to its own name, which REST paths also accept.
pub(super) fn entity_segment<'a>(schema: &'a Schema, entity_type: &'a str) -> &'a str {
    schema
        .entities
        .get(entity_type)
        .and_then(|entity| entity.name_pluralized_underscored())
        .unwrap_or(entity_type)
}

/// Build a relationship's `{"data", "links"}` value.
///
/// `self` points at the relationships endpoint for this field. A non-null
/// single-entity value also gets `related`, the linked record's own link;
/// multi-entity values never do. Link values keep every key the engine
/// returned, such as `name` or the extra keys of `open_notes` items.
fn relationship(
    schema: &Schema,
    prefix: &str,
    record_path: &str,
    field: &str,
    value: Value,
) -> Value {
    let mut links = Map::new();
    links.insert(
        "self".into(),
        json!(format!("{record_path}/relationships/{field}")),
    );
    if let Value::Object(target) = &value
        && let (Some(kind), Some(id)) =
            (target.get("type").and_then(Value::as_str), target.get("id"))
    {
        links.insert(
            "related".into(),
            json!(format!(
                "{prefix}/entity/{}/{id}",
                entity_segment(schema, kind)
            )),
        );
    }
    json!({"data": value, "links": links})
}

/// Wrap one engine record in the REST record envelope.
///
/// `type` and `id` move to the top level; the remaining fields are split
/// into `attributes` and `relationships`, and `links.self` points at the
/// record through its canonical plural (`/entity/assets/7`), whatever entity
/// path the client used. `prefix` is the version prefix
/// the client called (`/api/v1.1`), which every link repeats.
pub(super) fn record(
    schema: &Schema,
    prefix: &str,
    entity_type: &str,
    mut row: Map<String, Value>,
) -> Value {
    let id = row.remove("id").unwrap_or(Value::Null);
    let kind = row
        .remove("type")
        .unwrap_or_else(|| Value::String(entity_type.to_owned()));
    let record_path = format!(
        "{prefix}/entity/{}/{id}",
        entity_segment(schema, entity_type)
    );
    let mut attributes = Map::new();
    let mut relationships = Map::new();
    for (field, value) in row {
        if is_relationship(schema, entity_type, &field) {
            let value = relationship(schema, prefix, &record_path, &field, value);
            relationships.insert(field, value);
        } else {
            attributes.insert(field, value);
        }
    }
    json!({
        "type": kind,
        "attributes": attributes,
        "relationships": relationships,
        "id": id,
        "links": {"self": record_path},
    })
}

#[cfg(test)]
mod tests {
    //! Check record splitting and key order.

    use super::*;
    use crate::schema::{Entity, Field, FieldStorage, FieldType, Metadata};

    /// Build a field of one data type with no storage.
    fn field(data_type: &str) -> Field {
        Field {
            display_column_id: None,
            data_type: FieldType::new(data_type, Metadata::default()).unwrap(),
            display_name: None,
            description: None,
            storage: FieldStorage::None,
        }
    }

    /// Build an Asset schema with scalar, entity, and multi-entity fields.
    pub(super) fn schema() -> Schema {
        let mut asset = Entity {
            javascript_schema: Some(json!({"name_pluralized_underscored": "assets"})),
            ..Entity::default()
        };
        for (name, data_type) in [
            ("code", "text"),
            ("image", "image"),
            ("project", "entity"),
            ("shots", "multi_entity"),
            ("open_notes", "multi_entity"),
        ] {
            asset.fields.insert(name.into(), field(data_type));
        }
        let mut schema = Schema::default();
        schema.entities.insert("Asset".into(), asset);
        schema.entities.insert(
            "Project".into(),
            Entity {
                javascript_schema: Some(json!({"name_pluralized_underscored": "projects"})),
                ..Entity::default()
            },
        );
        schema
    }

    /// Put links in relationships and everything else, including dotted links, in attributes.
    #[test]
    fn records_split_by_data_type() {
        let Value::Object(row) = json!({
            "type": "Asset",
            "id": 7,
            "code": "hero",
            "project": {"type": "Project", "id": 2, "name": "P"},
            "shots": [],
            "project.Project.created_by": {"type": "HumanUser", "id": 3, "name": "U"},
            "unknown": 1,
        }) else {
            unreachable!();
        };
        let record = record(&schema(), "/api/v1.1", "Asset", row);
        assert_eq!(
            record["attributes"],
            json!({
                "code": "hero",
                "project.Project.created_by": {"type": "HumanUser", "id": 3, "name": "U"},
                "unknown": 1,
            })
        );
        assert_eq!(
            record["relationships"]
                .as_object()
                .unwrap()
                .keys()
                .collect::<Vec<_>>(),
            ["project", "shots"]
        );
        assert_eq!(
            record.as_object().unwrap().keys().collect::<Vec<_>>(),
            ["type", "attributes", "relationships", "id", "links"]
        );
    }

    /// Link records through the clone's plural, including irregular and custom ones.
    #[test]
    fn record_self_links_use_the_clone_plural() {
        let mut schema = schema();
        for (kind, plural) in [
            ("EventLogEntry", "event_log_entries"),
            ("CustomNonProjectEntity01", "custom_non_project_entity01s"),
        ] {
            schema.entities.insert(
                kind.into(),
                Entity {
                    javascript_schema: Some(json!({"name_pluralized_underscored": plural})),
                    ..Entity::default()
                },
            );
            let Value::Object(row) = json!({"type": kind, "id": 3}) else {
                unreachable!();
            };
            assert_eq!(
                record(&schema, "/api/v1.1", kind, row)["links"],
                json!({"self": format!("/api/v1.1/entity/{plural}/3")})
            );
        }
        let Value::Object(row) = json!({"type": "Unlisted", "id": 3}) else {
            unreachable!();
        };
        assert_eq!(
            record(&schema, "/api/v1", "Unlisted", row)["links"]["self"],
            "/api/v1/entity/Unlisted/3"
        );
    }

    /// Link every relationship to its endpoint and non-null single links to their records.
    #[test]
    fn relationships_have_self_and_related_links() {
        let Value::Object(row) = json!({
            "type": "Asset",
            "id": 7,
            "project": {"type": "Project", "id": 2, "name": "P"},
            "shots": [{"type": "Shot", "id": 4, "name": "S"}],
            "open_notes": [{"type": "Note", "id": 5, "name": "N", "subject": "x", "created_at": "2026-12-06 03:45:24 UTC"}],
        }) else {
            unreachable!();
        };
        let record = record(&schema(), "/api/v1", "Asset", row);
        assert_eq!(
            record["relationships"],
            json!({
                "project": {
                    "data": {"type": "Project", "id": 2, "name": "P"},
                    "links": {
                        "self": "/api/v1/entity/assets/7/relationships/project",
                        "related": "/api/v1/entity/projects/2",
                    },
                },
                "shots": {
                    "data": [{"type": "Shot", "id": 4, "name": "S"}],
                    "links": {"self": "/api/v1/entity/assets/7/relationships/shots"},
                },
                "open_notes": {
                    "data": [{"type": "Note", "id": 5, "name": "N", "subject": "x", "created_at": "2026-12-06 03:45:24 UTC"}],
                    "links": {"self": "/api/v1/entity/assets/7/relationships/open_notes"},
                },
            })
        );
        let Value::Object(row) = json!({"type": "Asset", "id": 7, "project": null}) else {
            unreachable!();
        };
        assert_eq!(
            record_value(&schema(), row)["relationships"]["project"],
            json!({"data": null, "links": {"self": "/api/v1.1/entity/assets/7/relationships/project"}})
        );
    }

    /// Wrap a row with the default version prefix.
    fn record_value(schema: &Schema, row: Map<String, Value>) -> Value {
        record(schema, "/api/v1.1", "Asset", row)
    }
}
