//! Read supported Shotgun fields from a cloned SQLite database.

use std::{collections::BTreeSet, io, path::Path};

use rusqlite::{Connection, OpenFlags, params_from_iter, types::Value as SqlValue};
use serde_json::{Map, Value, json};

use crate::schema::{self, Entity, Field, FieldType, Schema};

/// Return an explicit fault for an unsupported or malformed read request.
fn fault(message: impl Into<String>) -> Box<dyn std::error::Error + Send + Sync> {
    io::Error::other(message.into()).into()
}

/// Resolve a requested field against the loaded schema instead of trusting SQL identifiers.
fn field<'a>(entity: &'a Entity, name: &str) -> schema::Result<&'a Field> {
    entity
        .fields
        .get(name)
        .ok_or_else(|| fault(format!("Unknown field {name:?}")))
}

/// Resolve a stored scalar column, rejecting fields whose values cannot yet be returned.
fn scalar_column<'a>(entity: &'a Entity, name: &str) -> schema::Result<&'a str> {
    if name == "id" {
        return Ok("id");
    }
    let field = field(entity, name)?;
    if !matches!(
        field.data_type,
        FieldType::Text(_)
            | FieldType::Checkbox(_)
            | FieldType::Number(_)
            | FieldType::Float(_)
            | FieldType::Currency(_)
            | FieldType::Duration(_)
            | FieldType::Percent(_)
            | FieldType::Timecode(_)
            | FieldType::List(_)
            | FieldType::StatusList(_)
            | FieldType::Date(_)
            | FieldType::DateTime(_)
    ) {
        return Err(fault(format!("Reading field {name:?} is not implemented")));
    }
    field
        .value_column
        .as_deref()
        .ok_or_else(|| fault(format!("Field {name:?} has no stored value")))
}

/// Build a parameterized filter expression for supported fields and nested groups.
fn filter(
    schema: &Schema,
    entity_name: &str,
    entity: &Entity,
    condition: &Value,
    parameters: &mut Vec<SqlValue>,
) -> schema::Result<String> {
    if let Some(conditions) = condition.get("conditions") {
        let conditions = conditions
            .as_array()
            .ok_or_else(|| fault("Filter conditions must be a list"))?;
        let operator = match condition.get("logical_operator").and_then(Value::as_str) {
            Some("and") => " AND ",
            Some("or") => " OR ",
            _ => return Err(fault("Invalid filter operator")),
        };
        if conditions.is_empty() {
            return Ok(if operator == " AND " { "1" } else { "0" }.into());
        }
        let expressions = conditions
            .iter()
            .map(|child| filter(schema, entity_name, entity, child, parameters))
            .collect::<schema::Result<Vec<_>>>()?;
        return Ok(format!("({})", expressions.join(operator)));
    }
    let name = condition
        .get("path")
        .and_then(Value::as_str)
        .ok_or_else(|| fault("Filter path must be a string"))?;
    let relation = condition
        .get("relation")
        .and_then(Value::as_str)
        .ok_or_else(|| fault("Filter relation must be a string"))?;
    let values = condition
        .get("values")
        .and_then(Value::as_array)
        .ok_or_else(|| fault("Filter values must be a list"))?;
    if name != "id" && !name.contains('.') && !entity.fields.contains_key(name) {
        return Err(fault(format!(
            "API read() {entity_name}.{name} doesn't exist:\n{}",
            ruby_condition(name, relation, values)
        )));
    }
    if name.contains('.') {
        let first = name
            .split('.')
            .next()
            .ok_or_else(|| fault("Invalid dotted path"))?;
        if matches!(field(entity, first)?.data_type, FieldType::MultiEntity(_)) {
            return multi_dotted_filter(
                schema,
                entity_name,
                first,
                field(entity, first)?,
                name,
                relation,
                values,
                parameters,
            );
        }
        let (target, leaf, column) = dotted_scalar(schema, entity, name, "t")?;
        return scalar_filter(
            entity_name,
            target,
            leaf,
            relation,
            values,
            parameters,
            Some(&column),
        );
    }
    if name == "id"
        || matches!(
            field(entity, name)?.data_type,
            FieldType::Number(_)
                | FieldType::Float(_)
                | FieldType::Currency(_)
                | FieldType::Duration(_)
                | FieldType::Percent(_)
                | FieldType::Timecode(_)
        )
    {
        return number_filter(
            entity_name,
            entity,
            name,
            relation,
            values,
            parameters,
            None,
        );
    }
    if matches!(
        field(entity, name)?.data_type,
        FieldType::Text(_) | FieldType::List(_) | FieldType::StatusList(_)
    ) {
        if matches!(
            field(entity, name)?.data_type,
            FieldType::List(_) | FieldType::StatusList(_)
        ) && !matches!(relation, "is" | "is_not" | "in" | "not_in")
        {
            return Err(unsupported_relation(
                entity_name,
                name,
                field(entity, name)?.data_type.as_str(),
                relation,
                values,
            ));
        }
        if !matches!(
            relation,
            "is" | "is_not"
                | "contains"
                | "not_contains"
                | "starts_with"
                | "ends_with"
                | "in"
                | "not_in"
        ) {
            return Err(unsupported_relation(
                entity_name,
                name,
                field(entity, name)?.data_type.as_str(),
                relation,
                values,
            ));
        }
        return text_filter(
            entity_name,
            entity,
            name,
            relation,
            values,
            parameters,
            None,
        );
    }
    if matches!(field(entity, name)?.data_type, FieldType::Image(_)) {
        if values.as_slice() != [Value::Null] || !matches!(relation, "is" | "is_not") {
            return Err(fault("Only image presence filters are implemented"));
        }
        let column = field(entity, name)?
            .value_column
            .as_ref()
            .ok_or_else(|| fault("Image field has no stored value"))?;
        return Ok(format!(
            "{} IS {}NULL",
            schema::quote(column),
            if relation == "is_not" { "NOT " } else { "" }
        ));
    }
    if matches!(
        field(entity, name)?.data_type,
        FieldType::Date(_) | FieldType::DateTime(_)
    ) {
        return date_filter(entity, name, relation, values, parameters, None);
    }
    if matches!(field(entity, name)?.data_type, FieldType::Entity(_)) {
        return entity_filter(schema, field(entity, name)?, relation, values, parameters);
    }
    if matches!(field(entity, name)?.data_type, FieldType::MultiEntity(_)) {
        return multi_filter(
            schema,
            entity_name,
            name,
            field(entity, name)?,
            relation,
            values,
            parameters,
        );
    }
    if !matches!(relation, "is" | "is_not") {
        return Err(fault(format!("Filter {relation:?} is not implemented")));
    }
    if values.len() != 1 {
        return Err(fault("Filter requires one value"));
    }
    let negate = if relation == "is_not" { "NOT " } else { "" };
    let column = scalar_column(entity, name)?;
    let value = match &values[0] {
        Value::Null => SqlValue::Null,
        Value::Bool(value)
            if name != "id" && matches!(field(entity, name)?.data_type, FieldType::Checkbox(_)) =>
        {
            SqlValue::Integer(i64::from(*value))
        }
        _ => return Err(fault(format!("Unsupported filter value for {name:?}"))),
    };
    parameters.push(value);
    Ok(format!("{negate}({} IS ?)", schema::quote(column)))
}

/// Resolve one or more single-entity hops into a correlated scalar expression.
fn dotted_scalar<'a>(
    schema: &'a Schema,
    entity: &'a Entity,
    path: &'a str,
    alias: &str,
) -> schema::Result<(&'a Entity, &'a str, String)> {
    /// Resolve the remaining hops while using a distinct SQL alias for each target.
    fn resolve<'a>(
        schema: &'a Schema,
        entity: &'a Entity,
        parts: &[&'a str],
        alias: &str,
        depth: usize,
    ) -> schema::Result<(&'a Entity, &'a str, String)> {
        if parts.len() == 1 {
            let column = scalar_column(entity, parts[0])?;
            return Ok((
                entity,
                parts[0],
                format!("{alias}.{}", schema::quote(column)),
            ));
        }
        if parts.len() < 3 || parts.len().is_multiple_of(2) {
            return Err(fault("Invalid dotted field path"));
        }
        let link = field(entity, parts[0])?;
        let FieldType::Entity(metadata) = &link.data_type else {
            return Err(fault(
                "Dotted traversal currently requires single-entity links",
            ));
        };
        let (kind_column, id_column) = entity_columns(link)?;
        let target_name = parts[1];
        if metadata
            .allowed_types()?
            .is_some_and(|types| !types.contains(&target_name))
        {
            return Err(fault(format!(
                "Entity type {target_name:?} is not allowed in dotted path"
            )));
        }
        let target = schema
            .entities
            .get(target_name)
            .ok_or_else(|| fault(format!("Unknown dotted entity type {target_name:?}")))?;
        let child_alias = format!("d{depth}");
        let (leaf_entity, leaf_name, inner) =
            resolve(schema, target, &parts[2..], &child_alias, depth + 1)?;
        let kind_literal = target_name.replace('\'', "''");
        Ok((
            leaf_entity,
            leaf_name,
            format!(
                "(SELECT {inner} FROM {} {child_alias} WHERE {alias}.{} IS '{kind_literal}' AND {child_alias}.id = {alias}.{})",
                schema::quote(target_name),
                schema::quote(kind_column),
                schema::quote(id_column)
            ),
        ))
    }
    let parts: Vec<_> = path.split('.').collect();
    resolve(schema, entity, &parts, alias, 0)
}

/// Match a dotted path through a routed multi-entity field using any-match semantics.
#[allow(
    clippy::too_many_arguments,
    reason = "The filter needs schema, route, path, operation and SQL parameters"
)]
fn multi_dotted_filter(
    schema: &Schema,
    owner: &str,
    field_name: &str,
    link: &Field,
    path: &str,
    relation: &str,
    values: &[Value],
    parameters: &mut Vec<SqlValue>,
) -> schema::Result<String> {
    let parts: Vec<_> = path.split('.').collect();
    if parts.len() < 3 || parts.len().is_multiple_of(2) {
        return Err(fault("Invalid dotted field path"));
    }
    let target_name = parts[1];
    let FieldType::MultiEntity(metadata) = &link.data_type else {
        return Err(fault("Not a multi-entity field"));
    };
    if metadata
        .allowed_types()?
        .is_some_and(|types| !types.contains(&target_name))
    {
        return Err(fault(format!(
            "Entity type {target_name:?} is not allowed in dotted path"
        )));
    }
    let target = schema
        .entities
        .get(target_name)
        .ok_or_else(|| fault(format!("Unknown dotted entity type {target_name:?}")))?;
    let rest = parts[2..].join(".");
    let (leaf_entity, leaf_name, column) = dotted_scalar(schema, target, &rest, "m")?;
    let (join, source_type, source_id, target_type, target_id) =
        multi_route(schema, owner, field_name, link)?;
    let (positive, negate) = match relation {
        "is_not" if values == [Value::Null] => ("is_not", false),
        "is" if values == [Value::Null] => ("is_not", true),
        "is_not" => ("is", true),
        "not_contains" => ("contains", true),
        "not_in" => ("in", true),
        "is" | "contains" | "starts_with" | "ends_with" | "greater_than" | "less_than"
        | "between" | "in" => (relation, false),
        _ => {
            return Err(fault(format!(
                "Dotted multi-entity filter {relation:?} is not implemented"
            )));
        }
    };
    parameters.extend([
        SqlValue::Text(target_name.to_owned()),
        SqlValue::Text(owner.to_owned()),
    ]);
    let predicate = scalar_filter(
        owner,
        leaf_entity,
        leaf_name,
        positive,
        values,
        parameters,
        Some(&column),
    )?;
    Ok(format!(
        "{}EXISTS (SELECT 1 FROM {} c JOIN {} m ON c.{} IS ? AND m.id = c.{} WHERE c.{} IS ? AND c.{} = t.id AND ({predicate}))",
        if negate { "NOT " } else { "" },
        schema::quote(join),
        schema::quote(target_name),
        schema::quote(target_type),
        schema::quote(target_id),
        schema::quote(source_type),
        schema::quote(source_id)
    ))
}

/// Apply supported scalar filters to a resolved dotted field expression.
fn scalar_filter(
    entity_name: &str,
    entity: &Entity,
    name: &str,
    relation: &str,
    values: &[Value],
    parameters: &mut Vec<SqlValue>,
    column: Option<&str>,
) -> schema::Result<String> {
    let data_type = if name == "id" {
        None
    } else {
        Some(&field(entity, name)?.data_type)
    };
    match data_type {
        None
        | Some(
            FieldType::Number(_)
            | FieldType::Float(_)
            | FieldType::Currency(_)
            | FieldType::Duration(_)
            | FieldType::Percent(_),
        ) => number_filter(
            entity_name,
            entity,
            name,
            relation,
            values,
            parameters,
            column,
        ),
        Some(FieldType::List(_) | FieldType::StatusList(_))
            if !matches!(relation, "is" | "is_not" | "in" | "not_in") =>
        {
            Err(fault(format!(
                "List filter {relation:?} is not implemented"
            )))
        }
        Some(FieldType::Text(_) | FieldType::List(_) | FieldType::StatusList(_)) => text_filter(
            entity_name,
            entity,
            name,
            relation,
            values,
            parameters,
            column,
        ),
        Some(FieldType::Date(_) | FieldType::DateTime(_)) => {
            date_filter(entity, name, relation, values, parameters, column)
        }
        Some(FieldType::Checkbox(_))
            if values.len() == 1 && matches!(relation, "is" | "is_not") =>
        {
            let value = match values[0] {
                Value::Null => SqlValue::Null,
                Value::Bool(value) => SqlValue::Integer(i64::from(value)),
                _ => return Err(fault("Checkbox filter requires a boolean")),
            };
            parameters.push(value);
            Ok(format!(
                "{}({} IS ?)",
                if relation == "is_not" { "NOT " } else { "" },
                column.ok_or_else(|| fault("Missing dotted column"))?
            ))
        }
        _ => Err(fault("Dotted field type is not implemented")),
    }
}

/// Resolve the inferred connection and the two physical endpoint pairs.
fn multi_route<'a>(
    schema: &'a Schema,
    owner: &str,
    name: &str,
    link: &'a Field,
) -> schema::Result<(&'a str, &'a str, &'a str, &'a str, &'a str)> {
    let FieldType::MultiEntity(metadata) = &link.data_type else {
        return Err(fault("Not a multi-entity field"));
    };
    if metadata
        .javascript_inverse_associations()?
        .is_some_and(|peers| peers.contains(&format!("{owner}.{name}").as_str()))
    {
        return Err(fault(
            "Symmetric multi-entity relationships are not implemented",
        ));
    }
    let join = metadata
        .inferred_connection()?
        .ok_or_else(|| fault(format!("No connection routing for {owner}.{name}")))?;
    let source = metadata
        .inferred_source_field()?
        .ok_or_else(|| fault("Connection source is missing"))?;
    let target = metadata
        .inferred_target_field()?
        .ok_or_else(|| fault("Connection target is missing"))?;
    let connection = schema
        .entities
        .get(join)
        .ok_or_else(|| fault(format!("Missing connection entity {join:?}")))?;
    let (source_type, source_id) = entity_columns(field(connection, source)?)?;
    let (target_type, target_id) = entity_columns(field(connection, target)?)?;
    Ok((join, source_type, source_id, target_type, target_id))
}

/// Filter a connection-backed multi-entity field with any-match semantics.
fn multi_filter(
    schema: &Schema,
    owner: &str,
    name: &str,
    link: &Field,
    relation: &str,
    values: &[Value],
    parameters: &mut Vec<SqlValue>,
) -> schema::Result<String> {
    let (join, source_type, source_id, target_type, target_id) =
        multi_route(schema, owner, name, link)?;
    let kind = format!("c.{}", schema::quote(target_type));
    let id = format!("c.{}", schema::quote(target_id));
    let base = format!(
        "SELECT 1 FROM {} c WHERE c.{} IS ? AND c.{} = t.id",
        schema::quote(join),
        schema::quote(source_type),
        schema::quote(source_id)
    );
    parameters.push(SqlValue::Text(owner.to_owned()));
    if matches!(relation, "is" | "is_not") && values == [Value::Null] {
        return Ok(format!(
            "{}EXISTS ({base})",
            if relation == "is" { "NOT " } else { "" }
        ));
    }
    let negate = matches!(
        relation,
        "is_not" | "not_in" | "type_is_not" | "name_not_contains"
    );
    let predicate = if matches!(relation, "type_is" | "type_is_not") {
        let [Value::String(value)] = values else {
            return Err(fault("Multi-entity type filter requires one type"));
        };
        parameters.push(SqlValue::Text(value.clone()));
        format!("{kind} IS ?")
    } else if matches!(relation, "name_is" | "name_contains" | "name_not_contains") {
        let [Value::String(value)] = values else {
            return Err(fault("Multi-entity name filter requires one string"));
        };
        let FieldType::MultiEntity(metadata) = &link.data_type else {
            return Err(fault("Not a multi-entity field"));
        };
        let types = metadata
            .allowed_types()?
            .ok_or_else(|| fault("Multi-entity name filter requires allowed target types"))?;
        let mut choices = Vec::new();
        for target in types {
            let display = schema::quote(display_column(schema, target)?);
            let comparison = if relation == "name_is" {
                format!("COALESCE(j.{display}, '') = ? COLLATE NOCASE")
            } else {
                format!("instr(lower(COALESCE(j.{display}, '')), lower(?)) > 0")
            };
            choices.push(format!(
                "({kind} IS ? AND EXISTS (SELECT 1 FROM {} j WHERE j.id = {id} AND {comparison}))",
                schema::quote(target)
            ));
            parameters.extend([
                SqlValue::Text(target.to_owned()),
                SqlValue::Text(value.clone()),
            ]);
        }
        if choices.is_empty() {
            "0".into()
        } else {
            format!("({})", choices.join(" OR "))
        }
    } else if matches!(relation, "is" | "is_not" | "in" | "not_in")
        && (!matches!(relation, "is" | "is_not") || values.len() == 1)
    {
        if values.is_empty() {
            parameters.pop();
            return Ok(if relation == "in" { "0" } else { "1" }.into());
        }
        let mut choices = Vec::new();
        for value in values {
            let target = value
                .get("type")
                .and_then(Value::as_str)
                .ok_or_else(|| fault("Multi-entity filter requires a type"))?;
            let target_id = value
                .get("id")
                .and_then(Value::as_i64)
                .ok_or_else(|| fault("Multi-entity filter requires an ID"))?;
            choices.push(format!("({kind} IS ? AND {id} IS ?)"));
            parameters.extend([
                SqlValue::Text(target.to_owned()),
                SqlValue::Integer(target_id),
            ]);
        }
        format!("({})", choices.join(" OR "))
    } else {
        let values = values.iter().map(ruby_value).collect::<Vec<_>>().join(", ");
        return Err(fault(format!(
            "API read() {owner}.{name}'s 'multi_entity' data type doesn't support '{relation}' 'relation':\n{{\"path\" => {name:?},\n \"relation\" => {relation:?},\n \"values\" => [{values}]}}\nValid relations:\n[\"is\",\n \"is_not\",\n \"name_contains\",\n \"name_not_contains\",\n \"name_is\",\n \"type_is\",\n \"type_is_not\",\n \"in\",\n \"not_in\"]"
        )));
    };
    let matched = format!("EXISTS ({base} AND {predicate})");
    if name == "tags" && join == "Tagging" && matches!(relation, "in" | "not_in") {
        if !schema.entities.contains_key("Tag") {
            return Err(fault("Tag entity is missing"));
        }
        let mut ids = Vec::new();
        for value in values {
            if value.get("type").and_then(Value::as_str) != Some("Tag") {
                return Err(fault("Tag membership requires Tag references"));
            }
            ids.push(
                value
                    .get("id")
                    .and_then(Value::as_i64)
                    .ok_or_else(|| fault("Tag reference requires an ID"))?,
            );
        }
        let placeholders = vec!["?"; ids.len()].join(", ");
        parameters.extend(ids.into_iter().map(SqlValue::Integer));
        parameters.push(SqlValue::Text(owner.to_owned()));
        return Ok(format!(
            "{}({matched} OR (NOT EXISTS (SELECT 1 FROM {} tags WHERE tags.id IN ({placeholders})) AND NOT EXISTS ({base})))",
            if negate { "NOT " } else { "" },
            schema::quote("Tag")
        ));
    }
    Ok(format!("{}({matched})", if negate { "NOT " } else { "" }))
}

/// Format JSON values like the source's Ruby-style relation fault messages.
fn ruby_value(value: &Value) -> String {
    match value {
        Value::Null => "nil".into(),
        Value::Array(values) => format!(
            "[{}]",
            values.iter().map(ruby_value).collect::<Vec<_>>().join(", ")
        ),
        Value::Object(object) => {
            let mut keys = Vec::new();
            for name in ["type", "id"] {
                if object.contains_key(name) {
                    keys.push(name);
                }
            }
            keys.extend(
                object
                    .keys()
                    .map(String::as_str)
                    .filter(|key| !matches!(*key, "type" | "id")),
            );
            format!(
                "{{{}}}",
                keys.into_iter()
                    .map(|key| format!("{key:?} => {}", ruby_value(&object[key])))
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        }
        _ => value.to_string(),
    }
}

/// Render a source filter condition using its compact or multiline Ruby layout.
fn ruby_condition(name: &str, relation: &str, values: &[Value]) -> String {
    let values = format!(
        "[{}]",
        values.iter().map(ruby_value).collect::<Vec<_>>().join(", ")
    );
    let parts = [
        format!("\"path\" => {name:?}"),
        format!("\"relation\" => {relation:?}"),
        format!("\"values\" => {values}"),
    ];
    let compact = format!("{{{}}}", parts.join(", "));
    if compact.chars().count() <= 79 {
        compact
    } else {
        format!("{{{},\n {},\n {}}}", parts[0], parts[1], parts[2])
    }
}

/// Format a source-compatible error for unsupported scalar filter relations.
fn unsupported_relation(
    entity: &str,
    name: &str,
    data_type: &str,
    relation: &str,
    values: &[Value],
) -> Box<dyn std::error::Error + Send + Sync> {
    let valid: &[&str] = match data_type {
        "text" => &[
            "contains",
            "not_contains",
            "is",
            "is_not",
            "starts_with",
            "ends_with",
            "in",
            "not_in",
        ],
        "list" | "status_list" => &["is", "is_not", "in", "not_in"],
        _ => &[
            "is",
            "is_not",
            "greater_than",
            "less_than",
            "between",
            "in",
            "not_in",
        ],
    };
    let rendered = valid
        .iter()
        .map(|value| format!("{value:?}"))
        .collect::<Vec<_>>();
    let compact = format!("[{}]", rendered.join(", "));
    let relations = if compact.chars().count() <= 79 {
        compact
    } else {
        format!("[{}]", rendered.join(",\n "))
    };
    fault(format!(
        "API read() {entity}.{name}'s '{data_type}' data type doesn't support '{relation}' 'relation':\n{}\nValid relations:\n{relations}",
        ruby_condition(name, relation, values)
    ))
}

/// Describe an invalid filter value using the source's Ruby type names.
fn invalid_value(
    entity: &str,
    name: &str,
    expected: &str,
    value: &Value,
) -> Box<dyn std::error::Error + Send + Sync> {
    let kind = match value {
        Value::Null => "NilClass",
        Value::Bool(true) => "TrueClass",
        Value::Bool(false) => "FalseClass",
        Value::Number(number) if number.is_i64() || number.is_u64() => "Integer",
        Value::Number(_) => "Float",
        Value::String(_) => "String",
        Value::Array(_) => "Array",
        Value::Object(_) => "Hash",
    };
    fault(format!(
        "API read() {entity}.{name} expected [{expected}, NilClass] data type(s) but got {kind}:\n{}",
        ruby_value(value)
    ))
}

/// Return the physical type and ID columns of a single-entity reference.
fn entity_columns(field: &Field) -> schema::Result<(&str, &str)> {
    match (&field.entity_type_column, &field.entity_id_column) {
        (Some(kind), Some(id)) => Ok((kind, id)),
        _ => Err(fault("Entity field has incomplete storage columns")),
    }
}

/// Return a target entity's cached display-name column or report missing metadata.
fn display_column<'a>(schema: &'a Schema, kind: &str) -> schema::Result<&'a str> {
    let target = schema
        .entities
        .get(kind)
        .ok_or_else(|| fault(format!("Unknown linked entity type {kind:?}")))?;
    let display = field(target, "cached_display_name")?;
    display
        .value_column
        .as_deref()
        .ok_or_else(|| fault(format!("No cached display-name column for {kind:?}")))
}

/// Match entity IDs, types, and cached display names, including null-aware negatives.
fn entity_filter(
    schema: &Schema,
    link: &Field,
    relation: &str,
    values: &[Value],
    parameters: &mut Vec<SqlValue>,
) -> schema::Result<String> {
    let (kind, id) = entity_columns(link)?;
    let kind = format!("t.{}", schema::quote(kind));
    let id = format!("t.{}", schema::quote(id));
    if matches!(relation, "name_is" | "name_contains" | "name_not_contains") {
        let [Value::String(value)] = values else {
            return Err(fault("Entity name filter requires one string"));
        };
        let FieldType::Entity(metadata) = &link.data_type else {
            return Err(fault("Not an entity field"));
        };
        let types = metadata
            .allowed_types()?
            .ok_or_else(|| fault("Entity name filter requires allowed target types"))?;
        let mut choices = Vec::new();
        for target in types {
            let display = schema::quote(display_column(schema, target)?);
            let comparison = if relation == "name_is" {
                format!("COALESCE(j.{display}, '') = ? COLLATE NOCASE")
            } else {
                format!("instr(lower(COALESCE(j.{display}, '')), lower(?)) > 0")
            };
            choices.push(format!(
                "({kind} IS ? AND EXISTS (SELECT 1 FROM {} j WHERE j.id = {id} AND {comparison}))",
                schema::quote(target)
            ));
            parameters.extend([
                SqlValue::Text(target.to_owned()),
                SqlValue::Text(value.clone()),
            ]);
        }
        let matched = if choices.is_empty() {
            "0".into()
        } else {
            choices.join(" OR ")
        };
        return Ok(format!(
            "{}({matched})",
            if relation == "name_not_contains" {
                "NOT "
            } else {
                ""
            }
        ));
    }
    if matches!(relation, "type_is" | "type_is_not") {
        let [Value::String(value)] = values else {
            return Err(fault("Entity type filter requires one type"));
        };
        parameters.push(SqlValue::Text(value.clone()));
        return Ok(format!(
            "{}({kind} IS ?)",
            if relation == "type_is_not" {
                "NOT "
            } else {
                ""
            }
        ));
    }
    if !matches!(relation, "is" | "is_not" | "in" | "not_in")
        || (matches!(relation, "is" | "is_not") && values.len() != 1)
    {
        return Err(fault(format!(
            "Entity filter {relation:?} is not implemented"
        )));
    }
    if values.is_empty() {
        return Ok(if relation == "in" { "0" } else { "1" }.into());
    }
    let mut choices = Vec::new();
    for value in values {
        let (target, target_id) = if value.is_null() {
            (SqlValue::Null, SqlValue::Null)
        } else {
            (
                SqlValue::Text(
                    value
                        .get("type")
                        .and_then(Value::as_str)
                        .ok_or_else(|| fault("Entity filter requires a type"))?
                        .to_owned(),
                ),
                SqlValue::Integer(
                    value
                        .get("id")
                        .and_then(Value::as_i64)
                        .ok_or_else(|| fault("Entity filter requires an ID"))?,
                ),
            )
        };
        parameters.extend([target, target_id]);
        choices.push(format!("({kind} IS ? AND {id} IS ?)"));
    }
    Ok(format!(
        "{}({})",
        if matches!(relation, "is_not" | "not_in") {
            "NOT "
        } else {
            ""
        },
        choices.join(" OR ")
    ))
}

/// Validate a calendar date before comparing its sortable ISO representation.
fn valid_date(value: &str) -> bool {
    let bytes = value.as_bytes();
    if bytes.len() != 10
        || bytes[4] != b'-'
        || bytes[7] != b'-'
        || !bytes
            .iter()
            .enumerate()
            .all(|(index, byte)| index == 4 || index == 7 || byte.is_ascii_digit())
    {
        return false;
    }
    let Ok(year) = value[..4].parse::<u32>() else {
        return false;
    };
    let Ok(month) = value[5..7].parse::<u32>() else {
        return false;
    };
    let Ok(day) = value[8..].parse::<u32>() else {
        return false;
    };
    let days = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if year % 400 == 0 || (year % 4 == 0 && year % 100 != 0) => 29,
        2 => 28,
        _ => return false,
    };
    year > 0 && (1..=days).contains(&day)
}

/// Validate the UTC second-precision datetime format used by the Python client.
fn valid_datetime(value: &str) -> bool {
    let bytes = value.as_bytes();
    if bytes.len() != 20
        || bytes[10] != b'T'
        || bytes[13] != b':'
        || bytes[16] != b':'
        || bytes[19] != b'Z'
        || !bytes.iter().enumerate().all(|(index, byte)| {
            matches!(index, 4 | 7 | 10 | 13 | 16 | 19) || byte.is_ascii_digit()
        })
    {
        return false;
    }
    valid_date(&value[..10])
        && value[11..13].parse::<u32>().is_ok_and(|hour| hour < 24)
        && value[14..16].parse::<u32>().is_ok_and(|minute| minute < 60)
        && value[17..19].parse::<u32>().is_ok_and(|second| second < 60)
}

/// Match supported date and datetime filters using their sortable ISO representation.
fn date_filter(
    entity: &Entity,
    name: &str,
    relation: &str,
    values: &[Value],
    parameters: &mut Vec<SqlValue>,
    column: Option<&str>,
) -> schema::Result<String> {
    let column = match column {
        Some(column) => column.to_owned(),
        None => schema::quote(scalar_column(entity, name)?),
    };
    let is_datetime = matches!(field(entity, name)?.data_type, FieldType::DateTime(_));
    if relation.starts_with("in_calendar_")
        || matches!(
            relation,
            "in_last" | "not_in_last" | "in_next" | "not_in_next"
        )
    {
        return relative_date_filter(&column, relation, values, parameters, "'now'", is_datetime);
    }
    let expression = match relation {
        "is" | "is_not" if values.len() == 1 => {
            format!(
                "{}({column} IS ?)",
                if relation == "is_not" { "NOT " } else { "" }
            )
        }
        "greater_than" | "less_than" if values.len() == 1 => {
            format!(
                "{column} {} ?",
                if relation == "greater_than" { ">" } else { "<" }
            )
        }
        "between" if values.len() == 2 => format!("{column} BETWEEN ? AND ?"),
        "in" | "not_in" => {
            if values.is_empty() {
                return Ok(if relation == "in" { "0" } else { "1" }.into());
            }
            let parts = vec![format!("{column} IS ?"); values.len()].join(" OR ");
            format!(
                "{}({parts})",
                if relation == "not_in" { "NOT " } else { "" }
            )
        }
        _ => {
            return Err(fault(format!(
                "Date filter {relation:?} is not implemented"
            )));
        }
    };
    for value in values {
        parameters.push(match value {
            Value::Null => SqlValue::Null,
            Value::String(value)
                if (!is_datetime && valid_date(value))
                    || (is_datetime && valid_datetime(value)) =>
            {
                SqlValue::Text(value.clone())
            }
            Value::String(value) if !is_datetime => {
                return Err(fault(format!(
                    "Invalid date format: {value}. Correct format is: 2011-01-21"
                )));
            }
            _ => {
                return Err(fault(if is_datetime {
                    "Datetime filter requires UTC ISO datetimes"
                } else {
                    "Date filter requires ISO calendar dates"
                }));
            }
        });
    }
    Ok(expression)
}

/// Match UTC date or datetime ranges, including nulls in negative filters.
fn relative_date_filter(
    column: &str,
    relation: &str,
    values: &[Value],
    parameters: &mut Vec<SqlValue>,
    clock: &str,
    is_datetime: bool,
) -> schema::Result<String> {
    if matches!(
        relation,
        "in_last" | "not_in_last" | "in_next" | "not_in_next"
    ) {
        let [Value::Number(count), Value::String(unit)] = values else {
            return Err(fault("Relative date filter requires a count and unit"));
        };
        let count = count
            .as_i64()
            .filter(|count| *count >= 0)
            .ok_or_else(|| fault("Relative date count must be a nonnegative integer"))?;
        let (count, unit) = match unit.as_str() {
            "HOUR" => (count, "hours"),
            "DAY" => (count, "days"),
            "WEEK" => (
                count
                    .checked_mul(7)
                    .ok_or_else(|| fault("Relative date count is too large"))?,
                "days",
            ),
            "MONTH" => (count, "months"),
            "YEAR" => (count, "years"),
            _ => return Err(fault("Invalid relative date unit")),
        };
        let maximum = match unit {
            "hours" => 8_760_000,
            "days" => 365_000,
            "months" => 12_000,
            _ => 1_000,
        };
        if count > maximum {
            return Err(fault("Relative date count is too large"));
        }
        let past = matches!(relation, "in_last" | "not_in_last");
        let negative = matches!(relation, "not_in_last" | "not_in_next");
        let modifier = format!("{}{count} {unit}", if past { "-" } else { "+" });
        parameters.push(SqlValue::Text(modifier));
        let function = if is_datetime { "julianday" } else { "date" };
        let column = if is_datetime {
            format!("julianday({column})")
        } else {
            column.to_owned()
        };
        let boundary = format!("{function}({clock}, ?, 'floor')");
        let today = format!("{function}({clock})");
        let range = if past {
            format!("({column} >= {boundary} AND {column} <= {today})")
        } else {
            format!("({column} <= {boundary} AND {column} >= {today})")
        };
        return Ok(if negative {
            format!("NOT COALESCE({range}, 0)")
        } else {
            range
        });
    }
    let [Value::Number(offset)] = values else {
        return Err(fault("Calendar filter requires one offset"));
    };
    let offset = offset
        .as_i64()
        .ok_or_else(|| fault("Calendar offset must be an integer"))?;
    let column = if is_datetime {
        format!("date({column})")
    } else {
        column.to_owned()
    };
    let expression = match relation {
        "in_calendar_day" => {
            parameters.push(SqlValue::Text(format!("{:+} days", offset.signum())));
            format!("{column} = date({clock}, ?)")
        }
        "in_calendar_week" | "in_calendar_month" | "in_calendar_year" => {
            let (start, first, next) = match relation {
                "in_calendar_week" => {
                    if !(-52_000..=52_000).contains(&offset) {
                        return Err(fault("Calendar week offset is too large"));
                    }
                    let (first, next) = match offset {
                        offset if offset < 0 => (offset * 7, 0),
                        0 => (0, 7),
                        offset => (7, (offset + 1) * 7),
                    };
                    (
                        "'-6 days', 'weekday 0'",
                        format!("{first:+} days"),
                        format!("{next:+} days"),
                    )
                }
                "in_calendar_month" => (
                    "'start of month'",
                    format!("{:+} months", offset.signum()),
                    format!("{:+} months", offset.signum() + 1),
                ),
                _ => (
                    "'start of year'",
                    format!("{:+} years", offset.signum()),
                    format!("{:+} years", offset.signum() + 1),
                ),
            };
            parameters.extend([SqlValue::Text(first), SqlValue::Text(next)]);
            format!(
                "({column} >= date({clock}, {start}, ?) AND {column} < date({clock}, {start}, ?))"
            )
        }
        _ => {
            return Err(fault(format!(
                "Calendar date filter {relation:?} is not implemented"
            )));
        }
    };
    Ok(expression)
}

/// Match text case-insensitively while treating null and empty text alike.
fn text_filter(
    entity_name: &str,
    entity: &Entity,
    name: &str,
    relation: &str,
    values: &[Value],
    parameters: &mut Vec<SqlValue>,
    column: Option<&str>,
) -> schema::Result<String> {
    let column = match column {
        Some(column) => column.to_owned(),
        None => schema::quote(scalar_column(entity, name)?),
    };
    let column = format!("COALESCE({}, '')", column);
    let mut operands = Vec::new();
    for value in values {
        operands.push(match value {
            Value::Null => String::new(),
            Value::String(value) => value.clone(),
            _ => return Err(invalid_value(entity_name, name, "String", value)),
        });
    }
    let expression = match relation {
        "is" | "is_not" if values.len() == 1 => {
            parameters.push(SqlValue::Text(operands[0].clone()));
            format!(
                "{}({column} = ? COLLATE NOCASE)",
                if relation == "is_not" { "NOT " } else { "" }
            )
        }
        "in" | "not_in" => {
            if values.is_empty() {
                return Ok(if relation == "in" { "0" } else { "1" }.into());
            }
            parameters.extend(operands.into_iter().map(SqlValue::Text));
            let parts = vec![format!("{column} = ? COLLATE NOCASE"); values.len()].join(" OR ");
            format!(
                "{}({parts})",
                if relation == "not_in" { "NOT " } else { "" }
            )
        }
        "contains" | "not_contains" | "starts_with" if values.len() == 1 => {
            parameters.push(SqlValue::Text(operands[0].clone()));
            let comparison = if relation == "starts_with" {
                "= 1"
            } else {
                "> 0"
            };
            format!(
                "{}(instr(lower({column}), lower(?)) {comparison})",
                if relation == "not_contains" {
                    "NOT "
                } else {
                    ""
                }
            )
        }
        "ends_with" if values.len() == 1 => {
            if operands[0].is_empty() {
                return Ok("1".into());
            }
            parameters.extend([
                SqlValue::Text(operands[0].clone()),
                SqlValue::Text(operands[0].clone()),
            ]);
            format!("substr(lower({column}), -length(?)) = lower(?)")
        }
        _ => {
            return Err(fault(format!(
                "Text filter {relation:?} is not implemented"
            )));
        }
    };
    Ok(expression)
}

/// Match numeric filters with inclusive ranges and null-aware negative membership.
fn number_filter(
    entity_name: &str,
    entity: &Entity,
    name: &str,
    relation: &str,
    values: &[Value],
    parameters: &mut Vec<SqlValue>,
    column: Option<&str>,
) -> schema::Result<String> {
    let data_type = if name == "id" {
        "number"
    } else {
        field(entity, name)?.data_type.as_str()
    };
    if relation == "not_between" {
        let values = values
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join(", ");
        return Err(fault(format!(
            "API read() {entity_name}.{name}'s '{data_type}' data type doesn't support 'not_between' 'relation':\n{{\"path\" => {name:?},\n \"relation\" => \"not_between\",\n \"values\" => [{values}]}}\nValid relations:\n[\"is\", \"is_not\", \"greater_than\", \"less_than\", \"between\", \"in\", \"not_in\"]"
        )));
    }
    let raw_column = match column {
        Some(column) => column.to_owned(),
        None => schema::quote(scalar_column(entity, name)?),
    };
    let column = if data_type == "timecode" {
        format!("CAST({raw_column} AS INTEGER)")
    } else {
        raw_column
    };
    let expression = match relation {
        "is" | "is_not" if values.len() == 1 => {
            format!(
                "{}({column} IS ?)",
                if relation == "is_not" { "NOT " } else { "" }
            )
        }
        "greater_than" | "less_than" if values.len() == 1 => {
            format!(
                "{column} {} ?",
                if relation == "greater_than" { ">" } else { "<" }
            )
        }
        "between" if values.len() == 2 => format!("{column} BETWEEN ? AND ?"),
        "in" | "not_in" => {
            if values.is_empty() {
                return Ok(if relation == "in" { "0" } else { "1" }.into());
            }
            let parts = vec![format!("{column} IS ?"); values.len()].join(" OR ");
            format!(
                "{}({parts})",
                if relation == "not_in" { "NOT " } else { "" }
            )
        }
        _ => {
            return Err(fault(format!(
                "Number filter {relation:?} is not implemented"
            )));
        }
    };
    for value in values {
        parameters.push(match value {
            Value::Null => SqlValue::Null,
            Value::Number(value) if matches!(data_type, "float" | "currency") && value.is_f64() => {
                SqlValue::Real(
                    value
                        .as_f64()
                        .filter(|value| value.is_finite())
                        .ok_or_else(|| fault("Float filter requires finite numbers"))?,
                )
            }
            Value::Number(value)
                if matches!(data_type, "number" | "duration" | "percent" | "timecode") =>
            {
                SqlValue::Integer(value.as_i64().ok_or_else(|| {
                    invalid_value(entity_name, name, "Integer", &Value::Number(value.clone()))
                })?)
            }
            _ => {
                return Err(invalid_value(
                    entity_name,
                    name,
                    if matches!(data_type, "float" | "currency") {
                        "Float"
                    } else {
                        "Integer"
                    },
                    value,
                ));
            }
        });
    }
    Ok(expression)
}

/// Reject non-integer stored timecodes instead of silently casting them to zero.
fn validate_timecodes(
    database: &Connection,
    entity: &Entity,
    table: &str,
    params: &Value,
) -> schema::Result<()> {
    let mut names = BTreeSet::new();
    if let Some(fields) = params.get("return_fields").and_then(Value::as_array) {
        names.extend(fields.iter().filter_map(Value::as_str));
    }
    if let Some(sorts) = params.get("sorts").and_then(Value::as_array) {
        names.extend(
            sorts
                .iter()
                .filter_map(|sort| sort.get("field_name").and_then(Value::as_str)),
        );
    }
    let mut pending = vec![
        params
            .get("filters")
            .ok_or_else(|| fault("Missing filters"))?,
    ];
    while let Some(condition) = pending.pop() {
        if let Some(path) = condition.get("path").and_then(Value::as_str) {
            names.insert(path);
        }
        if let Some(children) = condition.get("conditions").and_then(Value::as_array) {
            pending.extend(children);
        }
    }
    for name in names {
        if name == "id" {
            continue;
        }
        if name.contains('.') {
            continue;
        }
        let field = field(entity, name)?;
        if !matches!(field.data_type, FieldType::Timecode(_)) {
            continue;
        }
        let column = schema::quote(scalar_column(entity, name)?);
        let invalid: bool = database.query_row(
            &format!("SELECT EXISTS(SELECT 1 FROM {table} WHERE {column} IS NOT NULL AND CAST(CAST({column} AS INTEGER) AS TEXT) != {column})"),
            [],
            |row| row.get(0),
        )?;
        if invalid {
            return Err(fault(format!(
                "Non-integer timecode values in {name:?} are not implemented"
            )));
        }
    }
    Ok(())
}

/// A requested scalar column or the two columns of an entity link.
enum Projection<'a> {
    Scalar(&'a str, &'a str),
    Dotted(&'a str, String, &'a Entity, &'a str),
    Entity(&'a str, &'a str, &'a str),
    Multi(&'a str, &'a Field),
}

/// Read connection endpoints and their display names for one multi-entity value.
fn multi_values(
    schema: &Schema,
    database: &Connection,
    owner: &str,
    owner_id: i64,
    name: &str,
    link: &Field,
) -> schema::Result<Value> {
    let (join, source_type, source_id, target_type, target_id) =
        multi_route(schema, owner, name, link)?;
    let mut statement = database.prepare(&format!(
        "SELECT {}, {} FROM {} WHERE {} = ?1 AND {} = ?2 ORDER BY {}, {}",
        schema::quote(target_type),
        schema::quote(target_id),
        schema::quote(join),
        schema::quote(source_type),
        schema::quote(source_id),
        schema::quote(target_type),
        schema::quote(target_id)
    ))?;
    let links = statement
        .query_map((owner, owner_id), |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    let mut values = Vec::new();
    for (kind, id) in links {
        let column = schema::quote(display_column(schema, &kind)?);
        let display: Option<String> = database.query_row(
            &format!(
                "SELECT {column} FROM {} WHERE id = ?1",
                schema::quote(&kind)
            ),
            [id],
            |row| row.get(0),
        )?;
        values.push(json!({"type": kind, "id": id, "name": display}));
    }
    Ok(Value::Array(values))
}

/// Read a page of records, returning paging information expected by shotgun_api3.
pub(super) fn read(schema: &Schema, path: &Path, params: Option<&Value>) -> schema::Result<Value> {
    let params = params.ok_or_else(|| fault("Missing read parameters"))?;
    let name = params
        .get("type")
        .and_then(Value::as_str)
        .ok_or_else(|| fault("Missing entity type"))?;
    let entity = schema
        .entities
        .get(name)
        .filter(|entity| entity.official_schema.is_some())
        .ok_or_else(|| fault(format!("Unknown entity type {name:?}")))?;
    if params.get("additional_filter_presets").is_some() {
        return Err(fault("Requested read options are not implemented"));
    }
    let fields = params
        .get("return_fields")
        .and_then(Value::as_array)
        .ok_or_else(|| fault("return_fields must be a list"))?;
    let fields = fields
        .iter()
        .map(|value| {
            let field_name = value
                .as_str()
                .ok_or_else(|| fault("Invalid return field"))?;
            if field_name.contains('.') {
                let (target, leaf, expression) = dotted_scalar(schema, entity, field_name, "t")?;
                if leaf != "id" && matches!(field(target, leaf)?.data_type, FieldType::Timecode(_))
                {
                    return Err(fault("Dotted timecode values are not implemented"));
                }
                Ok(Projection::Dotted(field_name, expression, target, leaf))
            } else if field_name != "id"
                && matches!(field(entity, field_name)?.data_type, FieldType::Entity(_))
            {
                let (kind, id) = entity_columns(field(entity, field_name)?)?;
                Ok(Projection::Entity(field_name, kind, id))
            } else if field_name != "id"
                && matches!(
                    field(entity, field_name)?.data_type,
                    FieldType::MultiEntity(_)
                )
            {
                multi_route(schema, name, field_name, field(entity, field_name)?)?;
                Ok(Projection::Multi(field_name, field(entity, field_name)?))
            } else {
                Ok(Projection::Scalar(
                    field_name,
                    scalar_column(entity, field_name)?,
                ))
            }
        })
        .collect::<schema::Result<Vec<_>>>()?;
    let mut parameters = Vec::new();
    let expression = filter(
        schema,
        name,
        entity,
        params
            .get("filters")
            .ok_or_else(|| fault("Missing filters"))?,
        &mut parameters,
    )?;
    let database = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let table = schema::quote(name);
    validate_timecodes(&database, entity, &table, params)?;
    let has_retired_table: bool = database.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='_fake_sg_retired_entities')",
        [],
        |row| row.get(0),
    )?;
    let retired = match params.get("return_only").and_then(Value::as_str) {
        Some("active") => false,
        Some("retired") => true,
        _ => return Err(fault("Invalid return_only")),
    };
    let retirement = if has_retired_table {
        parameters.push(SqlValue::Text(name.to_owned()));
        format!(
            "{}EXISTS (SELECT 1 FROM _fake_sg_retired_entities r WHERE r.entity_type = ? AND r.entity_id = t.id)",
            if retired { "" } else { "NOT " }
        )
    } else if retired {
        "0".into()
    } else {
        "1".into()
    };
    let archived = if params.get("include_archived_projects") == Some(&Value::Bool(false)) {
        let project = schema
            .entities
            .get("Project")
            .ok_or_else(|| fault("Project schema is missing"))?;
        let archived_column = schema::quote(scalar_column(project, "archived")?);
        if name == "Project" {
            format!("t.{archived_column} IS NOT 1")
        } else if let Some(link) = entity.fields.get("project") {
            if !matches!(link.data_type, FieldType::Entity(_)) {
                return Err(fault("Project field is not an entity reference"));
            }
            let (kind, id) = entity_columns(link)?;
            format!(
                "(t.{} IS NULL OR (t.{} IS 'Project' AND EXISTS (SELECT 1 FROM {} p WHERE p.id = t.{} AND p.{archived_column} IS NOT 1)))",
                schema::quote(kind),
                schema::quote(kind),
                schema::quote("Project"),
                schema::quote(id)
            )
        } else {
            "1".into()
        }
    } else {
        "1".into()
    };
    let predicate = format!("({expression}) AND ({retirement}) AND ({archived})");
    let count: i64 = database.query_row(
        &format!("SELECT count(*) FROM {table} t WHERE {predicate}"),
        params_from_iter(&parameters),
        |row| row.get(0),
    )?;
    let mut order = Vec::new();
    if let Some(sorts) = params.get("sorts") {
        for sort in sorts.as_array().ok_or_else(|| fault("Invalid sorts"))? {
            let name = sort
                .get("field_name")
                .and_then(Value::as_str)
                .ok_or_else(|| fault("Invalid sort field"))?;
            let direction = match sort.get("direction").and_then(Value::as_str) {
                Some("asc") => "ASC",
                Some("desc") => "DESC",
                _ => return Err(fault("Invalid sort direction")),
            };
            let column = schema::quote(scalar_column(entity, name)?);
            let column = if name != "id"
                && matches!(field(entity, name)?.data_type, FieldType::Timecode(_))
            {
                format!("CAST({column} AS INTEGER)")
            } else {
                column
            };
            order.push(format!("{column} {direction}"));
        }
    }
    if order.is_empty() {
        order.push("id ASC".into());
    }
    let paging = params
        .get("paging")
        .ok_or_else(|| fault("Missing paging"))?;
    let size = paging
        .get("entities_per_page")
        .and_then(Value::as_i64)
        .filter(|value| *value > 0)
        .ok_or_else(|| fault("Invalid page size"))?;
    let page = paging
        .get("current_page")
        .and_then(Value::as_i64)
        .filter(|value| *value > 0)
        .ok_or_else(|| fault("Invalid page"))?;
    let offset = (page - 1)
        .checked_mul(size)
        .ok_or_else(|| fault("Page offset is too large"))?;
    let columns = fields
        .iter()
        .flat_map(|projection| match projection {
            Projection::Scalar(_, column) => vec![format!("t.{}", schema::quote(column))],
            Projection::Dotted(_, expression, _, _) => vec![expression.clone()],
            Projection::Entity(_, kind, id) => vec![
                format!("t.{}", schema::quote(kind)),
                format!("t.{}", schema::quote(id)),
            ],
            Projection::Multi(_, _) => Vec::new(),
        })
        .collect::<Vec<_>>();
    let select = if columns.is_empty() {
        "t.id".into()
    } else {
        format!("t.id, {}", columns.join(", "))
    };
    let sql = format!(
        "SELECT {select} FROM {table} t WHERE {predicate} ORDER BY {} LIMIT ? OFFSET ?",
        order.join(", ")
    );
    parameters.extend([SqlValue::Integer(size), SqlValue::Integer(offset)]);
    let mut statement = database.prepare(&sql)?;
    let mut rows = statement.query(params_from_iter(&parameters))?;
    let mut entities = Vec::new();
    while let Some(row) = rows.next()? {
        let record_id: i64 = row.get(0)?;
        let mut record = Map::from_iter([
            ("type".into(), Value::String(name.to_owned())),
            ("id".into(), json!(record_id)),
        ]);
        let mut index = 1;
        for projection in &fields {
            let (field_name, value_entity, value_name) = match projection {
                Projection::Scalar(name, _) => (*name, entity, *name),
                Projection::Dotted(name, _, target, leaf) => (*name, *target, *leaf),
                Projection::Entity(name, _, _) => {
                    let kind: Option<String> = row.get(index)?;
                    let id: Option<i64> = row.get(index + 1)?;
                    index += 2;
                    let value = match (kind, id) {
                        (None, None) => Value::Null,
                        (Some(kind), Some(id)) => {
                            let column = schema::quote(display_column(schema, &kind)?);
                            let display: Option<String> = database.query_row(
                                &format!(
                                    "SELECT {column} FROM {} WHERE id = ?1",
                                    schema::quote(&kind)
                                ),
                                [id],
                                |row| row.get(0),
                            )?;
                            json!({"type": kind, "id": id, "name": display})
                        }
                        _ => return Err(fault(format!("Invalid stored reference for {name:?}"))),
                    };
                    record.insert((*name).into(), value);
                    continue;
                }
                Projection::Multi(field_name, link) => {
                    record.insert(
                        (*field_name).into(),
                        multi_values(schema, &database, name, record_id, field_name, link)?,
                    );
                    continue;
                }
            };
            let value: SqlValue = row.get(index)?;
            index += 1;
            let value = match value {
                SqlValue::Null => Value::Null,
                SqlValue::Integer(value) if value_name == "id" => json!(value),
                SqlValue::Integer(value)
                    if matches!(
                        field(value_entity, value_name)?.data_type,
                        FieldType::Number(_) | FieldType::Duration(_)
                    ) =>
                {
                    json!(value)
                }
                SqlValue::Real(value)
                    if matches!(
                        field(value_entity, value_name)?.data_type,
                        FieldType::Float(_) | FieldType::Currency(_)
                    ) && value.is_finite() =>
                {
                    json!(value)
                }
                SqlValue::Real(value)
                    if matches!(
                        field(value_entity, value_name)?.data_type,
                        FieldType::Percent(_)
                    ) && value.is_finite() =>
                {
                    if value.fract() == 0.0
                        && value >= i64::MIN as f64
                        && value < -(i64::MIN as f64)
                    {
                        json!(value as i64)
                    } else {
                        json!(value)
                    }
                }
                SqlValue::Integer(0)
                    if matches!(
                        field(value_entity, value_name)?.data_type,
                        FieldType::Checkbox(_)
                    ) =>
                {
                    json!(false)
                }
                SqlValue::Integer(1)
                    if matches!(
                        field(value_entity, value_name)?.data_type,
                        FieldType::Checkbox(_)
                    ) =>
                {
                    json!(true)
                }
                SqlValue::Text(value)
                    if matches!(
                        field(value_entity, value_name)?.data_type,
                        FieldType::Timecode(_)
                    ) =>
                {
                    json!(value.parse::<i64>()?)
                }
                SqlValue::Text(value) => json!(value),
                _ => return Err(fault(format!("Invalid stored value for {field_name:?}"))),
            };
            record.insert(field_name.into(), value);
        }
        entities.push(Value::Object(record));
    }
    Ok(json!({
        "entities": entities,
        "paging_info": {
            "entity_count": count,
            "current_page": page,
            "page_count": (count + size - 1) / size,
            "has_next_page": count > offset + size
        }
    }))
}

#[cfg(test)]
mod tests {
    //! Exercise relative date SQL with a fixed clock and boundary values.

    use super::*;

    /// Run one generated relative-date expression against known nullable dates.
    fn matching_dates(relation: &str, values: &[Value], clock: &str) -> Vec<Option<String>> {
        let database = Connection::open_in_memory().unwrap();
        database
            .execute_batch(
                "CREATE TABLE dates (value TEXT);
                 INSERT INTO dates VALUES
                   ('2024-02-28'), ('2024-02-29'), ('2024-03-30'),
                   ('2024-03-31'), ('2024-04-01'), (NULL);",
            )
            .unwrap();
        let mut parameters = Vec::new();
        let expression =
            relative_date_filter("value", relation, values, &mut parameters, clock, false).unwrap();
        let mut statement = database
            .prepare(&format!(
                "SELECT value FROM dates WHERE {expression} ORDER BY value"
            ))
            .unwrap();
        statement
            .query_map(params_from_iter(&parameters), |row| row.get(0))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap()
    }

    /// Relative windows include their endpoints and negative filters include nulls.
    #[test]
    fn relative_date_windows() {
        let clock = "'2024-03-31 12:00:00'";
        let values = [json!(1), json!("MONTH")];
        assert_eq!(
            matching_dates("in_last", &values, clock),
            vec![
                Some("2024-02-29".into()),
                Some("2024-03-30".into()),
                Some("2024-03-31".into())
            ]
        );
        assert_eq!(
            matching_dates("not_in_last", &values, clock),
            vec![None, Some("2024-02-28".into()), Some("2024-04-01".into())]
        );
        assert_eq!(
            matching_dates("in_next", &[json!(1), json!("DAY")], clock),
            vec![Some("2024-03-31".into()), Some("2024-04-01".into())]
        );
    }

    /// Calendar offsets choose the previous, current, or next period by sign.
    #[test]
    fn calendar_date_offsets() {
        let clock = "'2024-03-31 12:00:00'";
        assert_eq!(
            matching_dates("in_calendar_day", &[json!(-2)], clock),
            vec![Some("2024-03-30".into())]
        );
        assert_eq!(
            matching_dates("in_calendar_month", &[json!(2)], clock),
            vec![Some("2024-04-01".into())]
        );
        assert_eq!(
            matching_dates("in_calendar_year", &[json!(0)], clock).len(),
            5
        );
    }

    /// Calendar weeks start Sunday in UTC and offsets cover consecutive whole weeks.
    #[test]
    fn calendar_week_boundaries() {
        let database = Connection::open_in_memory().unwrap();
        database
            .execute_batch(
                "CREATE TABLE weeks (date_value TEXT, datetime_value TEXT);
                 INSERT INTO weeks VALUES
                   ('2024-12-15', '2024-12-15T00:00:00Z'),
                   ('2024-12-21', '2024-12-21T23:59:59Z'),
                   ('2024-12-22', '2024-12-22T00:00:00Z'),
                   ('2024-12-28', '2024-12-28T23:59:59Z'),
                   ('2024-12-29', '2024-12-29T00:00:00Z'),
                   ('2025-01-04', '2025-01-04T23:59:59Z'),
                   ('2025-01-05', '2025-01-05T00:00:00Z'),
                   ('2025-01-11', '2025-01-11T23:59:59Z'),
                   ('2025-01-12', '2025-01-12T00:00:00Z'),
                   ('2025-01-18', '2025-01-18T23:59:59Z'),
                   (NULL, NULL);",
            )
            .unwrap();
        for clock in ["'2024-12-29 00:00:00'", "'2025-01-04 23:59:59'"] {
            for (offset, expected) in [
                (
                    -2,
                    vec!["2024-12-15", "2024-12-21", "2024-12-22", "2024-12-28"],
                ),
                (-1, vec!["2024-12-22", "2024-12-28"]),
                (0, vec!["2024-12-29", "2025-01-04"]),
                (1, vec!["2025-01-05", "2025-01-11"]),
                (
                    2,
                    vec!["2025-01-05", "2025-01-11", "2025-01-12", "2025-01-18"],
                ),
            ] {
                for (column, is_datetime) in [("date_value", false), ("datetime_value", true)] {
                    let mut parameters = Vec::new();
                    let expression = relative_date_filter(
                        column,
                        "in_calendar_week",
                        &[json!(offset)],
                        &mut parameters,
                        clock,
                        is_datetime,
                    )
                    .unwrap();
                    let mut statement = database
                        .prepare(&format!(
                            "SELECT date_value FROM weeks WHERE {expression} ORDER BY date_value"
                        ))
                        .unwrap();
                    let actual = statement
                        .query_map(params_from_iter(&parameters), |row| row.get::<_, String>(0))
                        .unwrap()
                        .collect::<Result<Vec<_>, _>>()
                        .unwrap();
                    assert_eq!(actual, expected, "{clock} {column} offset {offset}");
                }
            }
        }
    }

    /// Datetime windows use the time of day; calendar periods span entire UTC days.
    #[test]
    fn relative_datetime_windows_and_calendar_days() {
        let database = Connection::open_in_memory().unwrap();
        database
            .execute_batch(
                "CREATE TABLE moments (value TEXT);
             INSERT INTO moments VALUES
               ('2024-03-30T12:00:00Z'), ('2024-03-31T11:59:59Z'),
               ('2024-03-31T12:00:01Z'), ('2024-04-01T00:00:00Z'), (NULL);",
            )
            .unwrap();
        let mut parameters = Vec::new();
        let expression = relative_date_filter(
            "value",
            "in_last",
            &[json!(1), json!("DAY")],
            &mut parameters,
            "'2024-03-31 12:00:00'",
            true,
        )
        .unwrap();
        let mut statement = database
            .prepare(&format!(
                "SELECT value FROM moments WHERE {expression} ORDER BY value"
            ))
            .unwrap();
        let results = statement
            .query_map(params_from_iter(&parameters), |row| row.get::<_, String>(0))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(results, ["2024-03-30T12:00:00Z", "2024-03-31T11:59:59Z"]);

        let mut parameters = Vec::new();
        let expression = relative_date_filter(
            "value",
            "in_calendar_day",
            &[json!(0)],
            &mut parameters,
            "'2024-03-31 12:00:00'",
            true,
        )
        .unwrap();
        let count: i64 = database
            .query_row(
                &format!("SELECT count(*) FROM moments WHERE {expression}"),
                params_from_iter(&parameters),
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(count, 2);
    }
}
