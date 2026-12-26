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

/// Encode one parameter like Rails' `Object#to_query`.
///
/// Strings and other scalars become `key=value`. An array becomes one
/// `key[]=item` pair per item, kept together in the array's order, which is
/// how `_search` links repeat `fields` and `sort` arrays from the body.
pub(super) fn to_query(key: &str, value: &Value) -> String {
    match value {
        Value::Array(items) if !items.is_empty() => items
            .iter()
            .map(|item| to_query(&format!("{key}[]"), item))
            .collect::<Vec<_>>()
            .join("&"),
        Value::Array(_) => format!("{}=", cgi_escape(&format!("{key}[]"))),
        Value::String(text) => format!("{}={}", cgi_escape(key), cgi_escape(text)),
        Value::Null => format!("{}=", cgi_escape(key)),
        other => format!("{}={}", cgi_escape(key), cgi_escape(&other.to_string())),
    }
}

/// List the recognized read parameters of `params` as encoded query entries.
///
/// Only parameters the reference echoes appear, with the values it
/// validated: `fields` and `sort` as sent (a string or an array), raw
/// `filter[...]` values, coerced `page` integers, and options as
/// `true`/`false` or the `return_only` value. Unknown parameters and
/// options are left out.
fn query_entries(params: &ReadParams) -> Vec<String> {
    let mut entries = Vec::new();
    if let Some(fields) = &params.fields_param {
        entries.push(to_query("fields", fields));
    }
    for (path, value) in params.filter.iter().flatten() {
        if let Some(value) = value.as_str() {
            entries.push(to_query(&format!("filter[{path}]"), &json!(value)));
        }
    }
    if let Some(sort) = &params.sort_param {
        entries.push(to_query("sort", sort));
    }
    if let Some(size) = params.page_size {
        entries.push(to_query("page[size]", &json!(size)));
    }
    if let Some(number) = params.page_number {
        entries.push(to_query("page[number]", &json!(number)));
    }
    if let Some(include) = params.include_archived_projects {
        entries.push(to_query(
            "options[include_archived_projects]",
            &json!(include),
        ));
    }
    if let Some(return_only) = &params.return_only {
        entries.push(to_query("options[return_only]", &json!(return_only)));
    }
    if let Some(offset) = params.local_timezone_offset {
        entries.push(to_query("options[local_timezone_offset]", &json!(offset)));
    }
    entries
}

/// Append a canonical query to `path`, as Rails' `Hash#to_query` builds it.
///
/// The encoded entries are sorted as strings before joining, so `fields`
/// comes before `filter%5B...`; an array's pairs stay together in their
/// order. A path with no entries gets no `?`.
pub(super) fn canonical_link(path: &str, mut entries: Vec<String>) -> String {
    entries.sort();
    if entries.is_empty() {
        path.to_owned()
    } else {
        format!("{path}?{}", entries.join("&"))
    }
}

/// Return the canonical `self` link for a read with these parameters.
pub(super) fn self_link(path: &str, params: &ReadParams) -> String {
    canonical_link(path, query_entries(params))
}

/// Build a collection's `links`: `self`, an always-present `next`, and `prev` after page 1.
///
/// `shown` holds the parameters the links repeat, and `effective` the
/// parameters the read used. They differ for `_search`, whose links repeat
/// only the URL query's parameters while its body can change the page. `self`
/// includes `page` only when `shown` has it, while `next` and `prev` always
/// carry both `page[number]` and `page[size]` from the effective page (500
/// records on page 1 by default). `next` appears even on the last or an
/// empty page.
pub(super) fn collection_links(path: &str, shown: &ReadParams, effective: &ReadParams) -> Value {
    let size = effective.page_size.unwrap_or(DEFAULT_PAGE_SIZE);
    let number = effective.page_number.unwrap_or(1);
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

    /// Build a list read's collection links from a raw query string.
    fn links(path: &str, query: &str) -> Value {
        let params = list_params(query);
        collection_links(path, &params, &params)
    }

    /// Repeat `_search` arrays as Rails `key[]` pairs in their original order.
    #[test]
    fn search_links_repeat_arrays_in_order() {
        let mut shown = ReadParams {
            fields_param: Some(json!(["id", "code"])),
            sort_param: Some(json!("-id")),
            return_only: Some("active".into()),
            page_number: Some(2),
            ..ReadParams::default()
        };
        let effective = shown.clone();
        assert_eq!(
            collection_links("/api/v1.1/entity/assets/_search", &shown, &effective),
            json!({
                "self": "/api/v1.1/entity/assets/_search?fields%5B%5D=id&fields%5B%5D=code&options%5Breturn_only%5D=active&page%5Bnumber%5D=2&sort=-id",
                "next": "/api/v1.1/entity/assets/_search?fields%5B%5D=id&fields%5B%5D=code&options%5Breturn_only%5D=active&page%5Bnumber%5D=3&page%5Bsize%5D=500&sort=-id",
                "prev": "/api/v1.1/entity/assets/_search?fields%5B%5D=id&fields%5B%5D=code&options%5Breturn_only%5D=active&page%5Bnumber%5D=1&page%5Bsize%5D=500&sort=-id",
            })
        );
        // A body `page` replaces the URL's page hash, and links follow it.
        shown = ReadParams {
            page_size: Some(1),
            ..ReadParams::default()
        };
        assert_eq!(
            collection_links("/api/v1.1/entity/assets/_search", &shown, &shown),
            json!({
                "self": "/api/v1.1/entity/assets/_search?page%5Bsize%5D=1",
                "next": "/api/v1.1/entity/assets/_search?page%5Bnumber%5D=2&page%5Bsize%5D=1",
            })
        );
    }

    /// Canonicalize queries like the reference: sorted, escaped, coerced, and filtered.
    #[test]
    fn collection_links_match_reference_examples() {
        let path = "/api/v1.1/entity/assets";
        assert_eq!(
            links(
                path,
                "filter[code]=synthetic rest&unknown=a+b&fields=code,description&sort=code&options[bogus]=1"
            ),
            json!({
                "self": "/api/v1.1/entity/assets?fields=code%2Cdescription&filter%5Bcode%5D=synthetic+rest&sort=code",
                "next": "/api/v1.1/entity/assets?fields=code%2Cdescription&filter%5Bcode%5D=synthetic+rest&page%5Bnumber%5D=2&page%5Bsize%5D=500&sort=code",
            })
        );
        assert_eq!(
            links(
                path,
                "filter[id]=0&fields=id,*&page[size]=%2B5&options[include_archived_projects]=Y"
            ),
            json!({
                "self": "/api/v1.1/entity/assets?fields=id%2C%2A&filter%5Bid%5D=0&options%5Binclude_archived_projects%5D=true&page%5Bsize%5D=5",
                "next": "/api/v1.1/entity/assets?fields=id%2C%2A&filter%5Bid%5D=0&options%5Binclude_archived_projects%5D=true&page%5Bnumber%5D=2&page%5Bsize%5D=5",
            })
        );
        assert_eq!(
            links(path, "filter[id]=0&page[number]=3"),
            json!({
                "self": "/api/v1.1/entity/assets?filter%5Bid%5D=0&page%5Bnumber%5D=3",
                "next": "/api/v1.1/entity/assets?filter%5Bid%5D=0&page%5Bnumber%5D=4&page%5Bsize%5D=500",
                "prev": "/api/v1.1/entity/assets?filter%5Bid%5D=0&page%5Bnumber%5D=2&page%5Bsize%5D=500",
            })
        );
        assert_eq!(
            links("/api/v1/entity/assets/_search", ""),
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
