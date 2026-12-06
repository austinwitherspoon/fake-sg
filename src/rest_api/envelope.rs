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

/// Wrap one engine record in the REST record envelope.
///
/// `type` and `id` move to the top level; the remaining fields are split
/// into `attributes` and `relationships` (each relationship as
/// `{"data": value}`).
pub(super) fn record(schema: &Schema, entity_type: &str, mut row: Map<String, Value>) -> Value {
    let id = row.remove("id").unwrap_or(Value::Null);
    let kind = row
        .remove("type")
        .unwrap_or_else(|| Value::String(entity_type.to_owned()));
    let mut attributes = Map::new();
    let mut relationships = Map::new();
    for (field, value) in row {
        if is_relationship(schema, entity_type, &field) {
            relationships.insert(field, json!({"data": value}));
        } else {
            attributes.insert(field, value);
        }
    }
    json!({
        "type": kind,
        "attributes": attributes,
        "relationships": relationships,
        "id": id,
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
        let mut asset = Entity::default();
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
        let record = record(&schema(), "Asset", row);
        assert_eq!(
            record,
            json!({
                "type": "Asset",
                "attributes": {
                    "code": "hero",
                    "project.Project.created_by": {"type": "HumanUser", "id": 3, "name": "U"},
                    "unknown": 1,
                },
                "relationships": {
                    "project": {"data": {"type": "Project", "id": 2, "name": "P"}},
                    "shots": {"data": []},
                },
                "id": 7,
            })
        );
        assert_eq!(
            record.as_object().unwrap().keys().collect::<Vec<_>>(),
            ["type", "attributes", "relationships", "id"]
        );
    }
}
