//! REST response envelopes: records split into attributes and relationships, and links.
//!
//! The engine returns flat records (`{"type", "id", field: value, ...}`), the
//! same values JSON-RPC sends. The REST API wraps each one as
//! `{"type", "attributes", "relationships", "id", "links"}`, in that key
//! order: direct entity and multi-entity fields become relationships, and
//! every other field, including dotted fields of any type, is an attribute.

use serde_json::{Map, Value, json};

use super::params::{DEFAULT_PAGE_SIZE, ReadParams};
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
/// into `attributes` and `relationships`, each in the source's schema field
/// order with dotted fields last, and `links.self` points at the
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
    // Schema fields follow the source's field order; dotted and unknown fields follow them.
    let mut ordered = Map::with_capacity(row.len());
    for name in schema.ordered_fields(entity_type) {
        if let Some(value) = row.remove(name) {
            ordered.insert(name.to_owned(), value);
        }
    }
    ordered.extend(row);
    let mut attributes = Map::new();
    let mut relationships = Map::new();
    for (field, value) in ordered {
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

/// Escape one query component like Ruby's `CGI.escape`.
///
/// Letters, digits, `_`, `.`, `-`, and `~` stay as they are, a space becomes
/// `+`, and every other byte is percent-encoded in upper case, so `,`, `*`,
/// and brackets become `%2C`, `%2A`, `%5B`, and `%5D`.
fn cgi_escape(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for byte in text.bytes() {
        match byte {
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'_' | b'.' | b'-' | b'~' => {
                escaped.push(char::from(byte));
            }
            b' ' => escaped.push('+'),
            _ => escaped.push_str(&format!("%{byte:02X}")),
        }
    }
    escaped
}

/// List the recognized read parameters of `params` as query pairs.
///
/// Only parameters the reference echoes appear, with the values it
/// validated: comma-joined `fields` and `sort`, raw `filter[...]` values,
/// coerced `page` integers, and options as `true`/`false` or the
/// `return_only` value. Unknown parameters and options are left out.
fn query_pairs(params: &ReadParams) -> Vec<(String, String)> {
    let mut pairs = Vec::new();
    if let Some(fields) = &params.fields {
        pairs.push(("fields".to_owned(), fields.join(",")));
    }
    for (path, value) in params.filter.iter().flatten() {
        if let Some(value) = value.as_str() {
            pairs.push((format!("filter[{path}]"), value.to_owned()));
        }
    }
    if let Some(sort) = &params.sort {
        let keys: Vec<String> = sort
            .iter()
            .map(|key| format!("{}{}", if key.descending { "-" } else { "" }, key.field))
            .collect();
        pairs.push(("sort".to_owned(), keys.join(",")));
    }
    if let Some(size) = params.page_size {
        pairs.push(("page[size]".to_owned(), size.to_string()));
    }
    if let Some(number) = params.page_number {
        pairs.push(("page[number]".to_owned(), number.to_string()));
    }
    if let Some(include) = params.include_archived_projects {
        pairs.push((
            "options[include_archived_projects]".to_owned(),
            include.to_string(),
        ));
    }
    if let Some(return_only) = &params.return_only {
        pairs.push(("options[return_only]".to_owned(), return_only.clone()));
    }
    pairs
}

/// Append a canonical query to `path`, as Rails' `Hash#to_query` builds it.
///
/// Each pair is escaped as `key=value` and the encoded pairs are sorted as
/// strings before joining, so `fields` comes before `filter%5B...`. A path
/// with no pairs gets no `?`.
pub(super) fn canonical_link(path: &str, pairs: &[(String, String)]) -> String {
    let mut encoded: Vec<String> = pairs
        .iter()
        .map(|(key, value)| format!("{}={}", cgi_escape(key), cgi_escape(value)))
        .collect();
    encoded.sort();
    if encoded.is_empty() {
        path.to_owned()
    } else {
        format!("{path}?{}", encoded.join("&"))
    }
}

/// Return the canonical `self` link for a read with these parameters.
pub(super) fn self_link(path: &str, params: &ReadParams) -> String {
    canonical_link(path, &query_pairs(params))
}

/// Build a collection's `links`: `self`, an always-present `next`, and `prev` after page 1.
///
/// `shown` holds the parameters the links repeat. `self` includes `page`
/// only when the client sent it, while `next` and `prev` always carry both
/// `page[number]` and `page[size]` (500 unless the client chose a size).
/// `next` appears even on the last or an empty page.
pub(super) fn collection_links(path: &str, shown: &ReadParams) -> Value {
    let size = shown.page_size.unwrap_or(DEFAULT_PAGE_SIZE);
    let number = shown.page_number.unwrap_or(1);
    let page_link = |page: i64| {
        let params = ReadParams {
            page_size: Some(size),
            page_number: Some(page),
            ..shown.clone()
        };
        self_link(path, &params)
    };
    let mut links = Map::new();
    links.insert("self".into(), json!(self_link(path, shown)));
    links.insert("next".into(), json!(page_link(number.saturating_add(1))));
    if number > 1 {
        links.insert("prev".into(), json!(page_link(number - 1)));
    }
    Value::Object(links)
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

    /// Parse and validate a list query as the read handlers do.
    fn list_params(query: &str) -> ReadParams {
        crate::rest_api::params::validate_read(
            &crate::rest_api::params::parse_query(query),
            crate::rest_api::params::ReadKind::List,
        )
        .unwrap()
    }

    /// Canonicalize queries like the reference: sorted, escaped, coerced, and filtered.
    #[test]
    fn collection_links_match_reference_examples() {
        let path = "/api/v1.1/entity/assets";
        assert_eq!(
            collection_links(
                path,
                &list_params(
                    "filter[code]=synthetic rest&unknown=a+b&fields=code,description&sort=code&options[bogus]=1"
                )
            ),
            json!({
                "self": "/api/v1.1/entity/assets?fields=code%2Cdescription&filter%5Bcode%5D=synthetic+rest&sort=code",
                "next": "/api/v1.1/entity/assets?fields=code%2Cdescription&filter%5Bcode%5D=synthetic+rest&page%5Bnumber%5D=2&page%5Bsize%5D=500&sort=code",
            })
        );
        assert_eq!(
            collection_links(
                path,
                &list_params(
                    "filter[id]=0&fields=id,*&page[size]=%2B5&options[include_archived_projects]=Y"
                )
            ),
            json!({
                "self": "/api/v1.1/entity/assets?fields=id%2C%2A&filter%5Bid%5D=0&options%5Binclude_archived_projects%5D=true&page%5Bsize%5D=5",
                "next": "/api/v1.1/entity/assets?fields=id%2C%2A&filter%5Bid%5D=0&options%5Binclude_archived_projects%5D=true&page%5Bnumber%5D=2&page%5Bsize%5D=5",
            })
        );
        assert_eq!(
            collection_links(path, &list_params("filter[id]=0&page[number]=3")),
            json!({
                "self": "/api/v1.1/entity/assets?filter%5Bid%5D=0&page%5Bnumber%5D=3",
                "next": "/api/v1.1/entity/assets?filter%5Bid%5D=0&page%5Bnumber%5D=4&page%5Bsize%5D=500",
                "prev": "/api/v1.1/entity/assets?filter%5Bid%5D=0&page%5Bnumber%5D=2&page%5Bsize%5D=500",
            })
        );
        assert_eq!(
            collection_links("/api/v1/entity/assets/_search", &ReadParams::default()),
            json!({
                "self": "/api/v1/entity/assets/_search",
                "next": "/api/v1/entity/assets/_search?page%5Bnumber%5D=2&page%5Bsize%5D=500",
            })
        );
        assert_eq!(
            self_link(
                path,
                &list_params("filter[id]=1, 2&sort=-project.Project.name,id")
            ),
            "/api/v1.1/entity/assets?filter%5Bid%5D=1%2C+2&sort=-project.Project.name%2Cid"
        );
    }

    /// Escape like Ruby's CGI.escape, keeping only unreserved characters.
    #[test]
    fn query_components_escape_like_cgi() {
        assert_eq!(cgi_escape("a b,*[]~-._é"), "a+b%2C%2A%5B%5D~-._%C3%A9");
    }

    /// Emit fields in the recorded schema order, with dotted fields after them.
    #[test]
    fn fields_follow_schema_order() {
        let mut schema = schema();
        schema.field_order.insert(
            "Asset".into(),
            vec![
                "shots".into(),
                "image".into(),
                "project".into(),
                "code".into(),
            ],
        );
        let Value::Object(row) = json!({
            "type": "Asset",
            "id": 7,
            "project.Project.code": "P",
            "code": "hero",
            "project": null,
            "open_notes": [],
            "image": null,
            "shots": [],
        }) else {
            unreachable!();
        };
        let record = record(&schema, "/api/v1.1", "Asset", row);
        assert_eq!(
            record["attributes"]
                .as_object()
                .unwrap()
                .keys()
                .collect::<Vec<_>>(),
            ["image", "code", "project.Project.code"]
        );
        assert_eq!(
            record["relationships"]
                .as_object()
                .unwrap()
                .keys()
                .collect::<Vec<_>>(),
            ["shots", "project", "open_notes"]
        );
    }

    /// Wrap a row with the default version prefix.
    fn record_value(schema: &Schema, row: Map<String, Value>) -> Value {
        record(schema, "/api/v1.1", "Asset", row)
    }
}
