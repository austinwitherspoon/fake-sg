//! REST entity record reads: mapping REST parameters onto the shared read engine.
//!
//! REST reads are answered by the same `read` operation JSON-RPC uses. This
//! module translates validated REST parameters into that operation's
//! parameters, so filters, sorting, paging, permissions, and faults behave
//! the same through both APIs.

use serde_json::{Value, json};

use super::{
    error::RestError,
    params::{DEFAULT_PAGE_SIZE, ReadParams, simple_filters},
};
use crate::schema::Schema;

/// Which fields a read returns when the client sends no `fields` parameter.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum DefaultFields {
    /// List and `_search` reads return only `type`, `id`, and links.
    None,
    /// A single-record read returns every field.
    All,
}

/// Return every API-visible field of an entity type, as `fields=*` requests.
///
/// Only fields with official metadata are listed, which leaves out the
/// internal Connection fields fake-sg infers for hidden relationships.
pub(super) fn all_fields<'a>(schema: &'a Schema, entity_type: &str) -> Vec<&'a str> {
    schema
        .entities
        .get(entity_type)
        .map(|entity| {
            entity
                .fields
                .iter()
                .filter(|(_, field)| field.official_schema().is_some())
                .map(|(name, _)| name.as_str())
                .collect()
        })
        .unwrap_or_default()
}

/// Return the engine filters for a list read's simple `filter[...]` parameters.
///
/// Values are passed as the strings the client sent, never pre-converted, so
/// the engine coerces them exactly as the reference does and reports the
/// same faults for values it cannot use: `abc` for a number field gives
/// `Invalid data for 'number' data type`, an empty value gives `'is'
/// 'relation' expects a 1-element array`, and a link field gets the
/// reference's `expected [Hash, ...] but got String` text. Reads without
/// filters match every record.
pub(super) fn list_filters(params: &ReadParams) -> Result<Value, Box<RestError>> {
    match &params.filter {
        Some(filter) => simple_filters(filter),
        None => Ok(json!([])),
    }
}

/// Build the shared engine's `read` parameters for a REST read.
///
/// `fields` becomes `return_fields`, with each `*` expanded to every field;
/// without `fields`, `default_fields` decides between no fields and all of
/// them. `sort` becomes `sorts` (`-` for descending), `page` becomes
/// `paging` (500 records on page 1 by default), and `options` become
/// `return_only` and `include_archived_projects`. `filters` is already in
/// the engine's filter format.
pub(super) fn engine_read_params(
    schema: &Schema,
    entity_type: &str,
    params: &ReadParams,
    filters: Value,
    default_fields: DefaultFields,
) -> Value {
    let return_fields: Vec<&str> = match (&params.fields, default_fields) {
        (Some(fields), _) => fields
            .iter()
            .flat_map(|field| {
                if field == "*" {
                    all_fields(schema, entity_type)
                } else {
                    vec![field.as_str()]
                }
            })
            .collect(),
        (None, DefaultFields::None) => Vec::new(),
        (None, DefaultFields::All) => all_fields(schema, entity_type),
    };
    let sorts: Vec<Value> = params
        .sort
        .iter()
        .flatten()
        .map(|key| {
            json!({
                "field_name": key.field,
                "direction": if key.descending { "desc" } else { "asc" },
            })
        })
        .collect();
    let mut read = json!({
        "type": entity_type,
        "filters": filters,
        "return_fields": return_fields,
        "sorts": sorts,
        "paging": {
            "entities_per_page": params.page_size.unwrap_or(DEFAULT_PAGE_SIZE),
            "current_page": params.page_number.unwrap_or(1),
        },
        "return_only": params.return_only.as_deref().unwrap_or("active"),
    });
    if let Some(include) = params.include_archived_projects {
        read["include_archived_projects"] = json!(include);
    }
    read
}

#[cfg(test)]
mod tests {
    //! Check the translation of REST read parameters into engine parameters.

    use super::*;
    use crate::{
        rest_api::params::SortKey,
        schema::{Entity, Field, FieldStorage, FieldType, Metadata},
    };

    /// Build a schema with official fields and one internal inferred field.
    fn schema() -> Schema {
        let field = |official: bool| Field {
            display_column_id: None,
            data_type: FieldType::new(
                "text",
                Metadata {
                    official: official.then(|| json!({})),
                    ..Metadata::default()
                },
            )
            .unwrap(),
            display_name: None,
            description: None,
            storage: FieldStorage::None,
        };
        let mut entity = Entity::default();
        entity.fields.insert("code".into(), field(true));
        entity.fields.insert("description".into(), field(true));
        entity
            .fields
            .insert("_fake_sg_links_connections".into(), field(false));
        let mut schema = Schema::default();
        schema.entities.insert("Asset".into(), entity);
        schema
    }

    /// Default to no fields for lists, all fields for single records, and expand `*`.
    #[test]
    fn fields_follow_read_defaults() {
        let schema = schema();
        let params = ReadParams::default();
        let filters = json!([]);
        assert_eq!(
            engine_read_params(
                &schema,
                "Asset",
                &params,
                filters.clone(),
                DefaultFields::None
            )["return_fields"],
            json!([])
        );
        assert_eq!(
            engine_read_params(
                &schema,
                "Asset",
                &params,
                filters.clone(),
                DefaultFields::All
            )["return_fields"],
            json!(["code", "description"])
        );
        let params = ReadParams {
            fields: Some(vec!["id".into(), "*".into(), "project.Project.name".into()]),
            ..ReadParams::default()
        };
        assert_eq!(
            engine_read_params(&schema, "Asset", &params, filters, DefaultFields::All)["return_fields"],
            json!(["id", "code", "description", "project.Project.name"])
        );
    }

    /// Keep simple filter values as strings for engine coercion.
    #[test]
    fn list_filters_keep_strings() {
        assert_eq!(list_filters(&ReadParams::default()).unwrap(), json!([]));
        let Value::Object(filter) = json!({"sg_fake_sg_number": "abc", "project": "1238"}) else {
            unreachable!();
        };
        let params = ReadParams {
            filter: Some(filter),
            ..ReadParams::default()
        };
        assert_eq!(
            list_filters(&params).unwrap(),
            json!({"logical_operator": "and", "conditions": [
                {"path": "sg_fake_sg_number", "relation": "is", "values": ["abc"]},
                {"path": "project", "relation": "is", "values": ["1238"]},
            ]})
        );
    }

    /// Map sorting, paging, and options with the reference defaults.
    #[test]
    fn sort_page_and_options_map_to_engine_names() {
        let schema = schema();
        let defaults = engine_read_params(
            &schema,
            "Asset",
            &ReadParams::default(),
            json!([]),
            DefaultFields::None,
        );
        assert_eq!(
            defaults,
            json!({
                "type": "Asset",
                "filters": [],
                "return_fields": [],
                "sorts": [],
                "paging": {"entities_per_page": 500, "current_page": 1},
                "return_only": "active",
            })
        );
        let params = ReadParams {
            sort: Some(vec![
                SortKey {
                    field: "code".into(),
                    descending: true,
                },
                SortKey {
                    field: "id".into(),
                    descending: false,
                },
            ]),
            page_size: Some(5),
            page_number: Some(3),
            return_only: Some("retired".into()),
            include_archived_projects: Some(false),
            ..ReadParams::default()
        };
        let read = engine_read_params(&schema, "Asset", &params, json!([]), DefaultFields::None);
        assert_eq!(
            read["sorts"],
            json!([
                {"field_name": "code", "direction": "desc"},
                {"field_name": "id", "direction": "asc"},
            ])
        );
        assert_eq!(
            read["paging"],
            json!({"entities_per_page": 5, "current_page": 3})
        );
        assert_eq!(read["return_only"], "retired");
        assert_eq!(read["include_archived_projects"], false);
    }
}
