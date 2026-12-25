//! Check `read` requests in the same order, and with the same fault text, as Shotgun.
//!
//! Shotgun validates request parameters one by one, then walks the filter tree
//! condition by condition: its shape, its path, whether the field type can be
//! filtered, the relation, the number of values, and each value's type. Problems
//! the source only finds while running SQL, such as a null inside an `in` list or
//! a malformed UUID, are reported after every condition passes, as its generic
//! `CRUD ERROR #10` faults. The SQL builders in the parent module assume requests
//! that passed these checks.

use serde_json::{Map, Value};

use super::filter::{ruby_condition, ruby_value};
use super::{ReadResult, fault};
use crate::preferences::SitePreferences;
use crate::schema::{Entity, Field, FieldType, Schema};
use crate::shotgun_api::{
    derived,
    fault::{Fault, FaultKind},
    ruby, write,
};

/// Units accepted by relative date relations, in the order Shotgun lists them.
const TIME_UNITS: [&str; 5] = ["HOUR", "DAY", "WEEK", "MONTH", "YEAR"];

/// Relations Shotgun accepts on fields compared with only `is` and `is_not`.
const EQUALITY: &[&str] = &["is", "is_not"];
/// Relations Shotgun accepts on numeric fields.
const NUMERIC: &[&str] = &[
    "is",
    "is_not",
    "greater_than",
    "less_than",
    "between",
    "in",
    "not_in",
];
/// Relations Shotgun accepts on text fields.
const TEXT: &[&str] = &[
    "contains",
    "not_contains",
    "is",
    "is_not",
    "starts_with",
    "ends_with",
    "in",
    "not_in",
];
/// Relations Shotgun accepts on list-like fields such as status lists and colors.
const MEMBERSHIP: &[&str] = &["is", "is_not", "in", "not_in"];
/// Relations Shotgun accepts on date and datetime fields.
const DATE: &[&str] = &[
    "is",
    "is_not",
    "greater_than",
    "less_than",
    "in_last",
    "not_in_last",
    "in_next",
    "not_in_next",
    "in_calendar_week",
    "in_calendar_month",
    "in_calendar_day",
    "in_calendar_year",
    "between",
    "in",
    "not_in",
];
/// Relations Shotgun accepts on single-entity and multi-entity fields.
const LINK: &[&str] = &[
    "is",
    "is_not",
    "name_contains",
    "name_not_contains",
    "name_is",
    "type_is",
    "type_is_not",
    "in",
    "not_in",
];
/// Relations Shotgun accepts on JSONB fields.
const JSONB: &[&str] = &["is", "is_not", "contains", "not_contains"];

/// Ruby classes Shotgun accepts for JSONB filter values.
const JSONB_CLASSES: [&str; 7] = [
    "Hash",
    "ActiveSupport::HashWithIndifferentAccess",
    "ActionDispatch::Http::Parameters",
    "ActionDispatch::Http::ParamsHashWithIndifferentAccess",
    "Array",
    "String",
    "NilClass",
];

/// How Shotgun validates filters on one field type.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Checkbox,
    Integer,
    Decimal,
    Duration,
    Text,
    Membership,
    Color,
    Uuid,
    Date,
    DateTime,
    Entity,
    Multi,
    Image,
    Pivot,
    Jsonb,
    /// Types Shotgun refuses to filter at all.
    Unfilterable,
    /// Types not seen on the reference site; their builders report their own faults.
    Unchecked,
}

impl Kind {
    /// Classify a schema field type, or `id` when no field type is given.
    fn of(data_type: Option<&FieldType>) -> Self {
        let Some(data_type) = data_type else {
            return Self::Integer;
        };
        match data_type {
            FieldType::Checkbox(_) => Self::Checkbox,
            FieldType::Number(_) | FieldType::Percent(_) | FieldType::Timecode(_) => Self::Integer,
            FieldType::Float(_) | FieldType::Currency(_) => Self::Decimal,
            FieldType::Duration(_) => Self::Duration,
            FieldType::Text(_) => Self::Text,
            FieldType::List(_) | FieldType::StatusList(_) | FieldType::EntityType(_) => {
                Self::Membership
            }
            FieldType::Color(_) => Self::Color,
            FieldType::Uuid(_) => Self::Uuid,
            FieldType::Date(_) => Self::Date,
            FieldType::DateTime(_) => Self::DateTime,
            FieldType::Entity(_) => Self::Entity,
            FieldType::MultiEntity(_) => Self::Multi,
            FieldType::Image(_) => Self::Image,
            FieldType::PivotColumn(_) => Self::Pivot,
            FieldType::Jsonb(_) => Self::Jsonb,
            FieldType::Url(_)
            | FieldType::Serializable(_)
            | FieldType::Summary(_)
            | FieldType::Calculated(_)
            | FieldType::Password(_)
            | FieldType::UrlTemplate(_) => Self::Unfilterable,
            FieldType::Addressing(_)
            | FieldType::TagList(_)
            | FieldType::Footage(_)
            | FieldType::SystemTaskType(_)
            | FieldType::Unknown(_) => Self::Unchecked,
        }
    }

    /// Return the relations Shotgun lists as valid for this kind.
    fn relations(self) -> &'static [&'static str] {
        match self {
            Self::Checkbox | Self::Image | Self::Pivot => EQUALITY,
            Self::Integer | Self::Decimal | Self::Duration => NUMERIC,
            Self::Text => TEXT,
            Self::Membership | Self::Color | Self::Uuid => MEMBERSHIP,
            Self::Date | Self::DateTime => DATE,
            Self::Entity | Self::Multi => LINK,
            Self::Jsonb => JSONB,
            Self::Unfilterable | Self::Unchecked => &[],
        }
    }
}

/// The field a filter path finally compares, and the entity type that owns it.
struct Leaf<'a> {
    entity: &'a str,
    name: &'a str,
    data_type: Option<&'a FieldType>,
}

impl Leaf<'_> {
    /// Return the source's name for the leaf's data type; `id` is a number.
    fn data_type(&self) -> &str {
        self.data_type.map_or("number", FieldType::as_str)
    }
}

/// Result of resolving a filter path against the schema.
enum Path<'a> {
    /// The path names a field; `disallowed_hop` marks a hop to a type its link can't hold.
    Leaf {
        leaf: Leaf<'a>,
        disallowed_hop: bool,
    },
    /// Shotgun reports that the path doesn't exist.
    Missing,
}

/// Resolve a filter path through entity and multi-entity links to its final field.
///
/// A trailing entity type after a link (such as `project.Project`) names the link
/// itself, like the source does. Unknown fields, hops through non-link fields, and
/// unknown entity types are missing paths. Shotgun only rejects a hop to an entity
/// type the link can't hold when it runs SQL, so that is reported separately, and
/// only for multi-entity and strict single-entity links; through polymorphic and
/// custom `sg_*` links such a hop simply never matches.
fn resolve<'a>(
    schema: &'a Schema,
    entity_name: &'a str,
    entity: &'a Entity,
    path: &'a str,
) -> Path<'a> {
    let parts: Vec<&str> = path.split('.').collect();
    let (mut owner_name, mut owner) = (entity_name, entity);
    let mut disallowed_hop = false;
    let mut index = 0;
    loop {
        let name = parts[index];
        let remaining = parts.len() - index - 1;
        if name == "id" && remaining == 0 {
            return Path::Leaf {
                leaf: Leaf {
                    entity: owner_name,
                    name,
                    data_type: None,
                },
                disallowed_hop,
            };
        }
        // The source has no `tag_list` field; JSON-RPC requests that name it
        // were already rewritten to use `tags` (see `tag_names`).
        let Some(field) = owner.fields.get(name).filter(|_| name != "tag_list") else {
            return Path::Missing;
        };
        let leaf = Leaf {
            entity: owner_name,
            name,
            data_type: Some(&field.data_type),
        };
        if remaining == 0 {
            return Path::Leaf {
                leaf,
                disallowed_hop,
            };
        }
        let allowed = match &field.data_type {
            FieldType::Entity(metadata) => metadata.allowed_types(),
            FieldType::MultiEntity(metadata) => metadata.allowed_types(),
            FieldType::PivotColumn(_) => Ok(Some(vec!["Task"])),
            _ => return Path::Missing,
        };
        let target_name = parts[index + 1];
        if remaining == 1 {
            return Path::Leaf {
                leaf,
                disallowed_hop,
            };
        }
        let Some((target_name, target)) = schema
            .entities
            .get_key_value(target_name)
            .filter(|(_, target)| target.official_schema.is_some())
        else {
            return Path::Missing;
        };
        let rejects = matches!(
            field.data_type,
            FieldType::MultiEntity(_) | FieldType::PivotColumn(_)
        ) || strict_link_type(owner_name, name, field)
            .ok()
            .flatten()
            .is_some();
        if rejects
            && allowed
                .ok()
                .flatten()
                .is_some_and(|types| !types.contains(&target_name.as_str()))
        {
            disallowed_hop = true;
        }
        disallowed_hop |= derived::unfollowable(owner_name, name);
        owner_name = target_name;
        owner = target;
        index += 2;
    }
}

/// Tell whether a filter path names a field, as opposed to one Shotgun says doesn't exist.
pub(in crate::shotgun_api) fn path_exists(
    schema: &Schema,
    entity_name: &str,
    entity: &Entity,
    path: &str,
) -> bool {
    matches!(
        resolve(schema, entity_name, entity, path),
        Path::Leaf { .. }
    )
}

/// Single-type entity fields Shotgun filters without checking reference types,
/// found by probing a real site; fields named `sg_*` are never checked either.
const UNCHECKED_ENTITY_FIELDS: [(&str, &str); 3] = [
    ("Composition", "content"),
    ("HumanUser", "custom_home_page"),
    ("Step", "department"),
];

/// Return the one entity type a link field accepts when Shotgun's `in` and
/// `not_in` filters treat it strictly: they fail on a referenced existing entity
/// of another type, and multi-entity fields fall back to link presence when no
/// referenced entity exists.
///
/// Strict fields are single-type entity fields, except custom `sg_*` fields and
/// a few built-in ones, and single-type multi-entity fields stored through
/// Connection entities. Reverse multi-entity fields and polymorphic links are not.
pub(super) fn strict_link_type<'a>(
    owner: &str,
    name: &str,
    field: &'a Field,
) -> ReadResult<Option<&'a str>> {
    let (allowed, strict) = match &field.data_type {
        FieldType::Entity(metadata) => (
            metadata.allowed_types()?,
            !name.starts_with("sg_") && !UNCHECKED_ENTITY_FIELDS.contains(&(owner, name)),
        ),
        FieldType::MultiEntity(metadata) => (
            metadata.allowed_types()?,
            metadata.inferred_connection()?.is_some(),
        ),
        _ => return Ok(None),
    };
    Ok(match allowed.as_deref() {
        Some([only]) if strict => Some(only),
        _ => None,
    })
}

/// Faults Shotgun raises only while running a valid query, in the order found.
#[derive(Default)]
pub(super) struct Deferred {
    /// `CRUD ERROR #10` messages and the filter paths that caused them, if any.
    pub(super) messages: Vec<(Option<String>, super::ReadError)>,
    /// References of a disallowed type in strict `in` and `not_in` filters;
    /// the read fails if any visible filter references an existing, active entity.
    pub(super) references: Vec<(Option<String>, String, i64)>,
}

/// Validates one `read` request and remembers the first fault Shotgun would raise from SQL.
pub(super) struct Validator<'a> {
    schema: &'a Schema,
    entity_name: &'a str,
    entity: &'a Entity,
    deferred: Deferred,
    /// The current filter path, used to discard deferred errors for hidden fields.
    current_path: Option<String>,
    /// How string values for numeric and checkbox fields are treated.
    style: ReadStyle,
}

impl<'a> Validator<'a> {
    /// Start checking filters on one entity type.
    fn new(schema: &'a Schema, entity_name: &'a str, entity: &'a Entity, style: ReadStyle) -> Self {
        Self {
            schema,
            entity_name,
            entity,
            deferred: Deferred::default(),
            current_path: None,
            style,
        }
    }

    /// Validate a request's filters, returning false when they aren't a group or a list.
    fn filters(&mut self, filters: &'a Value) -> ReadResult<bool> {
        match filters {
            Value::Object(object) => self.group(object, filters)?,
            Value::Array(conditions) => {
                for condition in conditions {
                    self.node(condition)?;
                }
            }
            _ => return Ok(false),
        }
        Ok(true)
    }

    /// Defer a fault Shotgun only raises while running the query.
    fn defer(&mut self, detail: Option<String>) {
        self.deferred.messages.push((
            self.current_path.clone(),
            match detail {
                Some(detail) => super::super::fault::crud_failure(
                    "read",
                    10,
                    format!(
                        "Please check your filters for possible invalid value, {detail}. -- Read failed for entity type [{}]",
                        self.entity_name
                    ),
                ),
                None => crud_error(self.entity_name),
            },
        ));
    }

    /// Validate a filter node: either a general condition group or a simple condition.
    fn node(&mut self, node: &'a Value) -> ReadResult<()> {
        let Value::Object(object) = node else {
            return Err(fault(format!(
                "API read() invalid/missing filters hash condition (general or simple condition):\n{}",
                ruby_value(node)
            )));
        };
        if object.contains_key("path") {
            self.condition(object, node)
        } else {
            self.group(object, node)
        }
    }

    /// Validate a general condition's operator, children, and keys.
    fn group(&mut self, object: &'a Map<String, Value>, node: &'a Value) -> ReadResult<()> {
        if !matches!(
            object.get("logical_operator").and_then(Value::as_str),
            Some("and" | "or")
        ) {
            return Err(fault(format!(
                "API read() invalid/missing filters string 'logical_operator' (general condition):\n{}",
                ruby_value(node)
            )));
        }
        let conditions = match object.get("conditions") {
            None | Some(Value::Null | Value::Bool(false)) => {
                return Err(fault(format!(
                    "API read() invalid/missing filters array 'conditions' (general condition):\n{}",
                    ruby_value(node)
                )));
            }
            Some(Value::Array(conditions)) => conditions,
            Some(Value::Object(_)) => {
                return Err(fault(
                    "Uncaught exception! undefined method 'collect!' for an instance of Hash",
                ));
            }
            Some(other) => {
                return Err(fault(format!(
                    "Uncaught exception! undefined method 'to_a' for {}",
                    ruby::receiver(other)
                )));
            }
        };
        unrecognized_key(object, node, &["logical_operator", "conditions"])?;
        for condition in conditions {
            self.node(condition)?;
        }
        Ok(())
    }

    /// Validate a simple condition's shape, path, relation, and values.
    fn condition(&mut self, object: &'a Map<String, Value>, node: &'a Value) -> ReadResult<()> {
        let Some(relation) = object.get("relation").and_then(Value::as_str) else {
            return Err(fault(format!(
                "API read() invalid/missing filters string 'relation' (simple condition):\n{}",
                ruby_value(node)
            )));
        };
        let values = match object.get("values") {
            Some(Value::Array(values)) => values.as_slice(),
            None | Some(Value::Null | Value::Bool(false) | Value::Object(_)) => {
                return Err(fault(format!(
                    "API read() invalid/missing filters array 'values' (simple condition):\n{}",
                    ruby_value(node)
                )));
            }
            Some(other) => {
                return Err(fault(format!(
                    "Uncaught exception! undefined method 'each' for {}",
                    ruby::receiver(other)
                )));
            }
        };
        unrecognized_key(object, node, &["path", "relation", "values"])?;
        let path = match &object["path"] {
            Value::Null => {
                return Err(fault(
                    "Uncaught exception! undefined method 'split' for nil",
                ));
            }
            path => ruby::to_s(path),
        };
        self.current_path = Some(path.clone());
        let (schema, entity_name, entity) = (self.schema, self.entity_name, self.entity);
        let condition = Condition {
            path: &path,
            relation,
            values,
        };
        match resolve(schema, entity_name, entity, &path) {
            Path::Missing => Err(missing_field_fault(entity_name, &condition)),
            Path::Leaf {
                leaf,
                disallowed_hop,
            } => {
                self.leaf(&leaf, &condition)?;
                if disallowed_hop {
                    self.defer(None);
                }
                Ok(())
            }
        }
    }

    /// Validate a condition against its resolved field.
    fn leaf(&mut self, leaf: &Leaf<'_>, condition: &Condition<'_>) -> ReadResult<()> {
        let kind = Kind::of(leaf.data_type);
        let (relation, values) = (condition.relation, condition.values);
        match kind {
            // Footage values are checked while compiling the filter. A single
            // string always passes those relation and class checks, so the
            // REST comparison check can run here without changing fault order.
            Kind::Unchecked => {
                if leaf.data_type() == "footage"
                    && let [value] = values
                {
                    self.rest_comparison(leaf, relation, value)?;
                }
                return Ok(());
            }
            Kind::Unfilterable => {
                return Err(unfilterable_fault(
                    leaf.entity,
                    leaf.name,
                    leaf.data_type(),
                    condition,
                ));
            }
            _ => {}
        }
        let valid = kind.relations();
        if !valid.contains(&relation) {
            return Err(invalid_relation_fault(
                (leaf.entity, leaf.name, leaf.data_type()),
                condition,
                valid,
            ));
        }
        match relation {
            "between" | "in_last" | "not_in_last" | "in_next" | "not_in_next"
                if values.len() != 2 =>
            {
                return Err(arity(relation, "a 2-element", values));
            }
            "in" | "not_in" if values.is_empty() => {
                return Err(arity(relation, "at least a 1-element", values));
            }
            "between" | "in_last" | "not_in_last" | "in_next" | "not_in_next" | "in" | "not_in" => {
            }
            _ if values.len() != 1 => return Err(arity(relation, "a 1-element", values)),
            _ => {}
        }
        if kind == Kind::Pivot {
            return Err(fault(
                "API read() of data type 'pivot_column' not supported in API",
            ));
        }
        if matches!(
            relation,
            "in_last" | "not_in_last" | "in_next" | "not_in_next"
        ) {
            return relative(leaf, relation, values);
        }
        if relation.starts_with("in_calendar_") {
            return match &values[0] {
                value if write::json_integer(value) => Ok(()),
                value => Err(expected_scalar(leaf, "Integer", value, values)),
            };
        }
        if kind == Kind::Image {
            if values[0].is_null() {
                return Ok(());
            }
            return Err(image_value_fault(relation, values));
        }
        for value in values {
            self.value(kind, leaf, relation, value)?;
        }
        if matches!(kind, Kind::Entity | Kind::Multi) {
            self.references(leaf, relation, values)?;
        }
        if matches!(relation, "contains" | "not_contains") && values[0].is_null() {
            return Err(filter_values_fault(
                &format!("API read() '{relation}' 'relation' expects a non-null value:"),
                values,
            ));
        }
        let null =
            |value: &Value| value.is_null() || (kind == Kind::Date && value.as_str() == Some(""));
        if (matches!(relation, "in" | "not_in") && values.iter().any(null))
            || (matches!(relation, "starts_with" | "ends_with") && values[0].is_null())
        {
            self.defer(None);
        }
        Ok(())
    }

    /// Reject a REST `greater_than` or `less_than` string that isn't a plain decimal.
    ///
    /// REST runs this check on numeric fields (including `id`, footage, and
    /// timecode) before converting strings; JSON-RPC has no such check.
    fn rest_comparison(&self, leaf: &Leaf<'_>, relation: &str, value: &Value) -> ReadResult<()> {
        if self.style == ReadStyle::Rest
            && matches!(relation, "greater_than" | "less_than")
            && let Some(text) = value.as_str()
            && matches!(
                leaf.data_type(),
                "number" | "float" | "currency" | "duration" | "percent" | "timecode" | "footage"
            )
            && rest_decimal(text).is_none()
        {
            return Err(rest_not_numeric(relation, leaf, text));
        }
        Ok(())
    }

    /// Validate one filter value's Ruby class and format for its field kind.
    fn value(
        &mut self,
        kind: Kind,
        leaf: &Leaf<'_>,
        relation: &str,
        value: &Value,
    ) -> ReadResult<()> {
        let expected = |classes: &[&str]| Err(expected_classes(leaf, classes, value));
        self.rest_comparison(leaf, relation, value)?;
        if value.as_str().is_some_and(|text| text.contains('\0')) {
            // PostgreSQL refuses NUL bytes, so the source's query fails.
            self.defer(None);
        }
        if self.style == ReadStyle::Rest
            && let Some(text) = value.as_str()
            && coerce_string(leaf.data_type(), text).is_some_and(|coerced| coerced.is_none())
        {
            return Err(invalid_rest_data(leaf, text));
        }
        match kind {
            Kind::Checkbox if !value.is_boolean() => expected(&["FalseClass", "TrueClass"]),
            Kind::Integer if !value.is_null() && !write::json_integer(value) => {
                expected(&["Integer", "NilClass"])
            }
            Kind::Decimal
                if !value.is_null() && (!value.is_number() || write::json_integer(value)) =>
            {
                expected(&["BigDecimal", "Float", "NilClass"])
            }
            Kind::Duration if !value.is_null() && !value.is_number() => {
                expected(&["Integer", "NilClass", "Float"])
            }
            Kind::Text | Kind::Membership | Kind::Color
                if !value.is_null() && !value.is_string() =>
            {
                expected(&["String", "NilClass"])
            }
            // Task colors may also be `pipeline_step`; every other color must be `r,g,b`.
            Kind::Color if leaf.entity != "Task" => match value.as_str() {
                Some(text) => color(text, value),
                None => Ok(()),
            },
            Kind::Uuid => {
                let Some(text) = value.as_str() else {
                    return expected(&["String"]);
                };
                let empty_equality = text.is_empty() && matches!(relation, "is" | "is_not");
                if !empty_equality && normalized_uuid(text).is_none() {
                    self.defer(Some(format!(
                        "invalid input syntax for type uuid: \"{text}\""
                    )));
                }
                Ok(())
            }
            Kind::Date => match value {
                Value::Null => Ok(()),
                Value::String(text) if text.is_empty() => Ok(()),
                Value::String(text) => match date_year(text) {
                    Some(0) => {
                        self.defer(None);
                        Ok(())
                    }
                    Some(_) => Ok(()),
                    None => Err(super::super::fault::invalid_date(text)),
                },
                _ => expected(&["String", "NilClass"]),
            },
            Kind::DateTime => match value {
                Value::Null => Ok(()),
                Value::String(text) if utc_datetime(text).is_some() => Ok(()),
                Value::String(text) => Err(super::super::fault::invalid_datetime(text)),
                _ => expected(&["XMLRPC::DateTime", "String", "NilClass"]),
            },
            Kind::Jsonb => match value {
                Value::Null | Value::Object(_) | Value::Array(_) => Ok(()),
                Value::String(text) => {
                    if !text.is_empty() && serde_json::from_str::<Value>(text).is_err() {
                        self.defer(Some("invalid input syntax for type json".to_owned()));
                    }
                    Ok(())
                }
                _ => expected(&JSONB_CLASSES),
            },
            Kind::Entity | Kind::Multi => match relation {
                "type_is" | "type_is_not" if !value.is_null() && !value.is_string() => {
                    expected(&["String", "NilClass"])
                }
                "name_is" | "name_contains" | "name_not_contains" if !value.is_string() => {
                    expected(&["String"])
                }
                "is" | "is_not" | "in" | "not_in" => match value {
                    Value::Null => Ok(()),
                    Value::Object(object) => self.entity_hash(object, value),
                    _ if kind == Kind::Entity => expected(&write::ENTITY_VALUE_CLASSES),
                    _ => Err(crate::shotgun_api::fault::invalid_entity_hash(
                        "read", "", value,
                    )),
                },
                _ => Ok(()),
            },
            _ => Ok(()),
        }
    }

    /// Record what Shotgun checks about the entities a link filter references.
    ///
    /// Strict `in` and `not_in` filters remember references of other types, and
    /// Task `sibling_tasks` fails for list and null filters, which Shotgun can't run.
    fn references(&mut self, leaf: &Leaf<'_>, relation: &str, values: &[Value]) -> ReadResult<()> {
        if (leaf.entity, leaf.name) == ("Task", "sibling_tasks")
            && (matches!(relation, "in" | "not_in")
                || (matches!(relation, "is" | "is_not") && values[0].is_null()))
        {
            self.defer(None);
            return Ok(());
        }
        if !matches!(relation, "in" | "not_in") {
            return Ok(());
        }
        let Some(field) = self
            .schema
            .entities
            .get(leaf.entity)
            .and_then(|entity| entity.fields.get(leaf.name))
        else {
            return Ok(());
        };
        let Some(allowed) = strict_link_type(leaf.entity, leaf.name, field)? else {
            return Ok(());
        };
        for value in values {
            if let (Some(kind), Some(id)) = (
                value.get("type").and_then(Value::as_str),
                value.get("id").and_then(Value::as_i64),
            ) && kind != allowed
            {
                self.deferred
                    .references
                    .push((self.current_path.clone(), kind.to_owned(), id));
            }
        }
        Ok(())
    }

    /// Validate an entity hash's `type` and integer `id`.
    fn entity_hash(&self, object: &Map<String, Value>, value: &Value) -> ReadResult<()> {
        if !object
            .get("type")
            .and_then(Value::as_str)
            .is_some_and(|kind| write::is_api_entity(self.schema, kind))
        {
            return Err(crate::shotgun_api::fault::invalid_entity_hash_type(
                "read",
                value,
                &write::valid_entity_types(self.schema),
            ));
        }
        if !object.get("id").is_some_and(write::json_integer) {
            return Err(crate::shotgun_api::fault::invalid_entity_hash(
                "read",
                " integer 'id'",
                value,
            ));
        }
        Ok(())
    }
}

/// A simple condition with its path rendered as the string Shotgun compares.
pub(super) struct Condition<'a> {
    pub(super) path: &'a str,
    pub(super) relation: &'a str,
    pub(super) values: &'a [Value],
}

impl Condition<'_> {
    /// Render the condition as Shotgun echoes it in faults.
    fn ruby(&self) -> String {
        ruby_condition(self.path, self.relation, self.values)
    }

    /// Render the compact condition used in REST fault source values.
    fn inspect(&self) -> String {
        ruby::inspect(&serde_json::json!({
            "path": self.path,
            "relation": self.relation,
            "values": self.values,
        }))
    }
}

/// Preserve the RPC text and REST source details for an unknown filter field.
pub(super) fn missing_field_fault(
    entity_name: &str,
    condition: &Condition<'_>,
) -> super::ReadError {
    let field = format!("{entity_name}.{}", condition.path);
    let summary = format!("API read() {field} doesn't exist.");
    super::ReadError::Structured(Box::new(Fault {
        code: 104,
        omit_rpc_code: false,
        message: format!("API read() {field} doesn't exist:\n{}", condition.ruby()),
        summary: Some(summary),
        field: Some(field),
        detail: Some(format!(" does not exist. Value: {}", condition.inspect())),
        kind: FaultKind::Validation,
    }))
}

/// Preserve the source's relation fault in both RPC and REST formats.
pub(super) fn invalid_relation_fault(
    (entity, name, data_type): (&str, &str, &str),
    condition: &Condition<'_>,
    valid: &[&str],
) -> super::ReadError {
    let field = format!("{entity}.{name}");
    let title = format!(
        "API read() {field}'s '{}' data type doesn't support '{}' 'relation'",
        data_type, condition.relation
    );
    let valid_values = Value::Array(valid.iter().map(|value| Value::from(*value)).collect());
    super::ReadError::Structured(Box::new(Fault {
        code: 104,
        omit_rpc_code: false,
        message: format!(
            "{title}:\n{}\nValid relations:\n{}",
            condition.ruby(),
            ruby::pretty_strings(valid.iter().copied())
        ),
        summary: Some(title),
        field: Some(field),
        detail: Some(format!(
            " data type doesn't support '{}' 'relation'. Value: {} Valid relations: {}",
            condition.relation,
            condition.inspect(),
            ruby::inspect(&valid_values)
        )),
        kind: FaultKind::Validation,
    }))
}

/// Preserve the source and title for a field type that cannot be filtered.
pub(super) fn unfilterable_fault(
    entity: &str,
    name: &str,
    data_type: &str,
    condition: &Condition<'_>,
) -> super::ReadError {
    let field = format!("{entity}.{name}");
    let prefix = format!("API read() {field}'s '{data_type}' data type cannot be used in a filter");
    super::ReadError::Structured(Box::new(Fault {
        code: 104,
        omit_rpc_code: false,
        message: format!("{prefix}:\n{}", condition.ruby()),
        summary: Some(format!("{prefix}.")),
        field: Some(field),
        detail: Some(format!(
            " data type cannot be used in a filter. Value: {}",
            condition.inspect()
        )),
        kind: FaultKind::Validation,
    }))
}

/// Keep image filter value faults in each transport's Ruby rendering.
pub(super) fn image_value_fault(relation: &str, values: &[Value]) -> super::ReadError {
    let prefix =
        format!("API read() '{relation}' 'relation' expects a nil value for 'image' data type:");
    filter_values_fault(&prefix, values)
}

/// Render filter value arrays with the transports' respective Ruby formatting.
fn filter_values_fault(prefix: &str, values: &[Value]) -> super::ReadError {
    let values = Value::Array(values.to_vec());
    super::ReadError::Structured(Box::new(Fault {
        code: 104,
        omit_rpc_code: false,
        message: format!("{prefix}\n{}", ruby_value(&values)),
        summary: Some(format!("{prefix} {}", ruby::inspect(&values))),
        field: None,
        detail: None,
        kind: FaultKind::Validation,
    }))
}

/// Preserve both transport messages for a query that failed while running SQL.
pub(super) fn crud_error(entity_name: &str) -> super::ReadError {
    let summary = format!("Read failed for entity type [{entity_name}]");
    super::ReadError::Structured(Box::new(Fault {
        code: 104,
        omit_rpc_code: false,
        message: format!("API read() CRUD ERROR #10: {summary}"),
        summary: Some(summary),
        field: None,
        detail: None,
        kind: FaultKind::Crud,
    }))
}

/// Reject keys that do not belong to a filter node.
fn unrecognized_key(object: &Map<String, Value>, node: &Value, allowed: &[&str]) -> ReadResult<()> {
    match object.keys().find(|key| !allowed.contains(&key.as_str())) {
        Some(key) => Err(fault(format!(
            "API read() unrecognized '{key}' key:\n{}",
            ruby_value(node)
        ))),
        None => Ok(()),
    }
}

/// Describe a relation given the wrong number of values.
pub(super) fn arity(relation: &str, size: &str, values: &[Value]) -> super::ReadError {
    let prefix = format!("API read() '{relation}' 'relation' expects {size} array:");
    filter_values_fault(&prefix, values)
}

/// Which API a read answers, where the JSON-RPC and REST reads differ.
///
/// They differ in how string filter values for number, float, currency,
/// duration, and checkbox fields are treated, and in whether the result
/// reports dotted fields that could not follow their links (`statuses`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::shotgun_api) enum ReadStyle {
    /// Reject strings with the JSON-RPC class fault, like `read()`, and report no statuses.
    JsonRpc,
    /// Convert strings as REST reads do, reporting unconvertible ones with
    /// `Invalid data for '<type>' data type` where the class fault would be,
    /// and add the REST `statuses` of dotted fields to the result.
    Rest,
}

/// Convert a REST filter string for a field of `data_type`.
///
/// Returns `None` when the type keeps strings as they are, `Some(None)` when
/// the string cannot be converted, and `Some(Some(value))` otherwise. These
/// rules were observed on the reference REST API:
/// - `number` (and `id`) and `duration` take an optional `-`, digits with an
///   optional decimal point, and surrounding whitespace, truncating any
///   fraction toward zero (`5.9` matches 5); `+`, exponents, and underscores
///   are rejected.
/// - `float` takes the same forms as a decimal, and `currency` also rounds
///   to cents (`5.251` matches 5.25).
/// - `checkbox` takes `true`, `t`, `false`, or `f` in any letter case, with
///   no surrounding whitespace.
///
/// Percent and timecode fields are not converted, so strings still get the
/// engine's class fault, as on the reference.
pub(in crate::shotgun_api) fn coerce_string(data_type: &str, text: &str) -> Option<Option<Value>> {
    let decimal = || rest_decimal(text);
    Some(match data_type {
        "number" | "duration" => decimal().map(|value| {
            let truncated = value.trunc();
            if truncated.abs() < 9.0e18 {
                Value::from(truncated as i64)
            } else {
                Value::from(truncated)
            }
        }),
        "float" => decimal().map(Value::from),
        "currency" => decimal().map(|value| Value::from((value * 100.0).round() / 100.0)),
        "checkbox" => match text.to_ascii_lowercase().as_str() {
            "true" | "t" => Some(Value::Bool(true)),
            "false" | "f" => Some(Value::Bool(false)),
            _ => None,
        },
        _ => return None,
    })
}

/// Parse a REST filter string written as a plain decimal number.
///
/// The reference accepts optional surrounding whitespace, an optional leading
/// `-`, and digits with at most one `.` (`.5` and `5.` count); `+` signs,
/// exponents, and hex do not.
fn rest_decimal(text: &str) -> Option<f64> {
    let trimmed = text.trim_matches(|c: char| " \t\r\n\x0b\x0c".contains(c));
    let digits = trimmed.strip_prefix('-').unwrap_or(trimmed);
    let (whole, fraction) = digits.split_once('.').unwrap_or((digits, ""));
    let valid = !(whole.is_empty() && fraction.is_empty())
        && whole
            .bytes()
            .chain(fraction.bytes())
            .all(|b| b.is_ascii_digit());
    valid.then(|| trimmed.parse::<f64>().ok()).flatten()
}

/// Describe a REST comparison filter string that isn't a plain decimal number.
fn rest_not_numeric(relation: &str, leaf: &Leaf<'_>, text: &str) -> super::ReadError {
    let message = format!(
        "API read() '{relation}' 'relation' expects a numeric value for '{}' data type: {}",
        leaf.data_type(),
        super::super::ruby::inspect(&Value::from(text))
    );
    super::ReadError::Structured(Box::new(Fault {
        code: 104,
        omit_rpc_code: false,
        message: message.clone(),
        summary: Some(message),
        field: None,
        detail: None,
        kind: FaultKind::Validation,
    }))
}

/// Describe a REST filter string that cannot be converted to its field's type.
fn invalid_rest_data(leaf: &Leaf<'_>, text: &str) -> super::ReadError {
    let title = format!("Invalid data for '{}' data type", leaf.data_type());
    super::ReadError::Structured(Box::new(Fault {
        code: 104,
        omit_rpc_code: false,
        message: title.clone(),
        summary: Some(title.clone()),
        field: Some(leaf.name.to_owned()),
        detail: Some(format!("{title}. Value: {text}")),
        kind: FaultKind::Validation,
    }))
}

/// Convert REST filter strings in `params["filters"]` to their fields' types.
///
/// Every simple condition whose path resolves to a number, float, currency,
/// duration, or checkbox field has its convertible string values replaced;
/// strings that cannot be converted are left for the validator, which
/// reports them in Shotgun's usual order of checks. Conditions whose path or
/// entity type is unknown are left alone for the same reason.
pub(in crate::shotgun_api) fn coerce_filter_strings(schema: &Schema, params: &mut Value) {
    let Some((entity_name, entity)) = params
        .get("type")
        .and_then(Value::as_str)
        .and_then(|name| schema.entities.get_key_value(name))
        .map(|(name, entity)| (name.clone(), entity))
    else {
        return;
    };
    /// Walk a filter node, converting the values of each simple condition.
    fn walk(schema: &Schema, entity_name: &str, entity: &Entity, node: &mut Value) {
        match node {
            Value::Array(nodes) => {
                for node in nodes {
                    walk(schema, entity_name, entity, node);
                }
            }
            Value::Object(object) => {
                if let Some(conditions) = object.get_mut("conditions") {
                    walk(schema, entity_name, entity, conditions);
                    return;
                }
                let Some(path) = object.get("path").and_then(Value::as_str) else {
                    return;
                };
                let Path::Leaf { leaf, .. } = resolve(schema, entity_name, entity, path) else {
                    return;
                };
                let data_type = leaf.data_type().to_owned();
                if let Some(Value::Array(values)) = object.get_mut("values") {
                    for value in values {
                        if let Some(Some(Some(coerced))) =
                            value.as_str().map(|text| coerce_string(&data_type, text))
                        {
                            *value = coerced;
                        }
                    }
                }
            }
            _ => {}
        }
    }
    if let Some(filters) = params.get_mut("filters") {
        walk(schema, &entity_name, entity, filters);
    }
}

/// Describe a value whose Ruby class is not among those a field accepts.
fn expected_classes(leaf: &Leaf<'_>, classes: &[&str], value: &Value) -> super::ReadError {
    let classes = ruby::pretty_names(classes);
    crate::shotgun_api::fault::invalid_field_type(
        "read",
        leaf.entity,
        leaf.name,
        &classes,
        &classes,
        value,
    )
}

/// Describe a relative or calendar date operand that is not the expected class.
fn expected_scalar(
    leaf: &Leaf<'_>,
    class: &str,
    value: &Value,
    values: &[Value],
) -> super::ReadError {
    let prefix = format!(
        "API read() {}.{} expected {class} data type(s) but got {} ({}):",
        leaf.entity,
        leaf.name,
        write::ruby_class(value),
        ruby::to_s(value)
    );
    let gap = if values.len() == 2 { "  " } else { " " };
    let values = Value::Array(values.to_vec());
    super::ReadError::Structured(Box::new(Fault {
        code: 104,
        omit_rpc_code: false,
        message: format!("{prefix}\n{}", ruby_value(&values)),
        summary: Some(format!("{prefix}{gap}{}", ruby::inspect(&values))),
        field: None,
        detail: None,
        kind: FaultKind::Validation,
    }))
}

/// Validate an `r,g,b` color filter value outside Tasks.
fn color(text: &str, value: &Value) -> ReadResult<()> {
    let parts: Vec<_> = text.split(',').collect();
    let digits = parts.len() == 3
        && parts
            .iter()
            .all(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()));
    if digits && parts.iter().all(|part| part.parse::<u8>().is_ok()) {
        return Ok(());
    }
    Err(crate::shotgun_api::fault::invalid_color(
        "read", value, digits,
    ))
}

/// Validate the count and unit of an `in_last` / `in_next` style relation.
fn relative(leaf: &Leaf<'_>, relation: &str, values: &[Value]) -> ReadResult<()> {
    let [count, unit] = values else {
        unreachable!("arity is checked first");
    };
    if !write::json_integer(count) {
        return Err(expected_scalar(leaf, "Integer", count, values));
    }
    let Some(unit) = unit.as_str() else {
        return Err(expected_scalar(leaf, "String", unit, values));
    };
    if count.as_i64().is_none_or(|count| count < 0) {
        let prefix =
            format!("API read() '{relation}' 'relation' expects at a positive Integer time unit:");
        return Err(filter_values_fault(&prefix, values));
    }
    if !TIME_UNITS.contains(&unit) {
        let values = Value::Array(values.to_vec());
        let prefix =
            format!("API read() '{relation}' 'relation' doesn't support the '{unit}' time unit:");
        let valid = ruby::inspect(&Value::Array(
            TIME_UNITS.iter().map(|unit| Value::from(*unit)).collect(),
        ));
        return Err(super::ReadError::Structured(Box::new(Fault {
            code: 104,
            omit_rpc_code: false,
            message: format!(
                "{prefix}\n{}\nValid time units: {valid}",
                ruby_value(&values)
            ),
            summary: Some(format!(
                "{prefix} {} Valid time units: {valid}",
                ruby::inspect(&values)
            )),
            field: None,
            detail: None,
            kind: FaultKind::Validation,
        })));
    }
    Ok(())
}

/// Return the year of a `YYYY-MM-DD` calendar date, accepting year zero like Shotgun's parser.
fn date_year(text: &str) -> Option<u32> {
    if text.get(..4) == Some("0000") {
        return super::valid_date(&format!("2000{}", &text[4..])).then_some(0);
    }
    super::valid_date(text)
        .then(|| text[..4].parse().ok())
        .flatten()
}

/// Convert a filter datetime with `Z` or a `±HH:MM` offset to UTC, as Shotgun's parser does.
///
/// Out-of-range days, hour 24, and leap seconds roll forward instead of failing,
/// matching the source's lenient conversion.
pub(super) fn utc_datetime(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let utc = bytes.len() == 20 && matches!(bytes[19], b'Z' | b'z');
    let offset = bytes.len() == 25 && matches!(bytes[19], b'+' | b'-') && bytes[22] == b':';
    if !(utc || offset)
        || bytes[4] != b'-'
        || bytes[7] != b'-'
        || bytes[10] != b'T'
        || bytes[13] != b':'
        || bytes[16] != b':'
        || !bytes.iter().enumerate().all(|(index, byte)| {
            matches!(index, 4 | 7 | 10 | 13 | 16 | 19 | 22) || byte.is_ascii_digit()
        })
    {
        return None;
    }
    let number = |start: usize, end: usize| text[start..end].parse::<i64>().ok();
    let (year, month, day) = (number(0, 4)?, number(5, 7)?, number(8, 10)?);
    let (hour, minute, second) = (number(11, 13)?, number(14, 16)?, number(17, 19)?);
    let offset_minutes = if offset {
        let minutes = number(20, 22)? * 60 + number(23, 25)?;
        if minutes >= 24 * 60 {
            return None;
        }
        if bytes[19] == b'+' { minutes } else { -minutes }
    } else {
        0
    };
    if !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || hour > 24
        || minute > 59
        || second > 60
        || (hour == 24 && (minute != 0 || second != 0))
    {
        return None;
    }
    let seconds =
        (days_from_civil(year, month, 1) + day - 1) * 86_400 + hour * 3600 + minute * 60 + second
            - offset_minutes * 60;
    let (days, time) = (seconds.div_euclid(86_400), seconds.rem_euclid(86_400));
    let (year, month, day) = civil_from_days(days);
    Some(format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        time / 3600,
        time % 3600 / 60,
        time % 60
    ))
}

/// Count days from 1970-01-01 to a proleptic Gregorian date.
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let year_of_era = year - era * 400;
    let day_of_year = (153 * ((month + 9) % 12) + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

/// Convert days since 1970-01-01 back to a proleptic Gregorian date.
fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let days = days + 719_468;
    let era = days.div_euclid(146_097);
    let day_of_era = days - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_index = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_index + 2) / 5 + 1;
    let month = if month_index < 10 {
        month_index + 3
    } else {
        month_index - 9
    };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    (year, month, day)
}

/// Parse a UUID the way PostgreSQL accepts it and return its canonical lowercase form.
///
/// PostgreSQL allows uppercase digits, surrounding braces, and a hyphen after
/// any group of four digits.
pub(super) fn normalized_uuid(text: &str) -> Option<String> {
    let inner = text
        .strip_prefix('{')
        .and_then(|rest| rest.strip_suffix('}'))
        .unwrap_or(text);
    let mut digits = String::with_capacity(32);
    let mut chars = inner.chars().peekable();
    while let Some(character) = chars.next() {
        if !character.is_ascii_hexdigit() {
            return None;
        }
        digits.push(character.to_ascii_lowercase());
        if digits.len().is_multiple_of(4) && digits.len() < 32 && chars.peek() == Some(&'-') {
            chars.next();
        }
    }
    if digits.len() != 32 {
        return None;
    }
    Some(format!(
        "{}-{}-{}-{}-{}",
        &digits[..8],
        &digits[8..12],
        &digits[12..16],
        &digits[16..20],
        &digits[20..]
    ))
}

/// Validate the filters of another API method, whose faults name that method.
///
/// Faults that depend on stored records, and filters that aren't a group or a
/// list, are left to the caller.
pub(in crate::shotgun_api) fn filters(
    schema: &Schema,
    entity_name: &str,
    entity: &Entity,
    filters: &Value,
    style: ReadStyle,
    method: &str,
) -> ReadResult<()> {
    Validator::new(schema, entity_name, entity, style)
        .filters(filters)
        .map(|_| ())
        .map_err(|error| for_method(error, method))
}

/// Make a `read` fault name the API method that ran the shared filter code.
pub(in crate::shotgun_api) fn for_method(
    error: super::ReadError,
    method: &str,
) -> super::ReadError {
    let rename = |message: &str| message.replacen("API read()", &format!("API {method}()"), 1);
    match error {
        super::ReadError::Fault(message) => super::ReadError::Fault(rename(&message)),
        super::ReadError::Structured(mut fault) => {
            fault.message = rename(&fault.message);
            fault.summary = fault.summary.as_deref().map(rename);
            super::ReadError::Structured(fault)
        }
        other => other,
    }
}

/// Validate a read request's parameters in Shotgun's order.
///
/// Returns the entity type name and the faults the source would still raise
/// while running SQL, which depend on stored records or come after validation.
///
/// Site preferences hide disabled entity types and can change the page-size maximum.
pub(super) fn request<'a>(
    schema: &'a Schema,
    prefs: &SitePreferences,
    params: Option<&'a Value>,
    style: ReadStyle,
) -> ReadResult<(&'a str, &'a Entity, Deferred)> {
    let empty = Value::Object(Map::new());
    let params_value = params.unwrap_or(&empty);
    let (entity_name, entity) = params_value
        .get("type")
        .and_then(Value::as_str)
        .and_then(|name| schema.entities.get_key_value(name))
        .filter(|(name, entity)| entity.official_schema.is_some() && prefs.is_entity_enabled(name))
        .map(|(name, entity)| (name.as_str(), entity))
        .ok_or_else(|| {
            fault(format!(
                "API read() invalid/missing string entity 'type':\n{}\nValid entity types:\n{}",
                ruby_value(params_value),
                ruby_value(&Value::Array(super::valid_entity_types(schema, prefs)))
            ))
        })?;
    let Some(params) = params else {
        unreachable!("a request without parameters has no entity type");
    };
    let echo = || ruby_value(params);
    if let Some(presets) = params
        .get("additional_filter_presets")
        .filter(|v| !v.is_null())
    {
        let Some(presets) = presets.as_array() else {
            return Err(fault(format!(
                "API read() invalid 'additional_filter_presets' format. It must be an array:\n{}",
                echo()
            )));
        };
        let cut_presets = presets
            .iter()
            .filter(|preset| {
                preset.get("preset_name").and_then(Value::as_str) == Some("CUT_SHOT_VERSIONS")
            })
            .count();
        if cut_presets > 1
            || !presets
                .iter()
                .all(|preset| valid_preset(entity_name, preset))
        {
            return Err(fault(format!(
                "API read() Invalid additional filter preset provided: \n{}",
                echo()
            )));
        }
    }
    match params.get("return_fields") {
        None => {}
        Some(Value::Array(fields)) => {
            if let Some(field) = fields.iter().find(|field| !field.is_string()) {
                return Err(fault(format!(
                    "API read() invalid/missing string in 'return_fields': '{}'",
                    ruby::to_s(field)
                )));
            }
        }
        Some(_) => {
            return Err(fault(format!(
                "API read() invalid/missing array 'return_fields':\n{}",
                echo()
            )));
        }
    }
    match params.get("sorts") {
        None | Some(Value::Null) => {}
        Some(Value::Array(sorts)) => {
            for sort in sorts {
                validate_sort(sort)?;
            }
        }
        Some(_) => {
            return Err(fault(format!(
                "API read() invalid/missing array 'sorts':\n{}",
                echo()
            )));
        }
    }
    let Some(paging) = params.get("paging").filter(|paging| paging.is_object()) else {
        return Err(fault(format!(
            "API read() invalid/missing hash 'paging':\n{}",
            echo()
        )));
    };
    let mut page_values = Vec::with_capacity(2);
    for key in ["entities_per_page", "current_page"] {
        let Some(value) = paging
            .get(key)
            .filter(|value| write::json_integer(value))
            .and_then(Value::as_i64)
        else {
            return Err(fault(format!(
                "API read() invalid/missing integer 'paging' '{key}':\n{}",
                ruby_value(paging)
            )));
        };
        page_values.push(value);
    }
    let max_per_page = prefs.api_max_entities_per_page();
    if max_per_page > 0 && page_values[0] > max_per_page {
        return Err(fault(format!(
            "API read() 'paging' 'entities_per_page' > {max_per_page} (maximum):\n{}",
            ruby_value(paging)
        )));
    }
    if let Some(return_only) = params.get("return_only")
        && !matches!(return_only.as_str(), Some("active" | "retired"))
    {
        return Err(fault(format!(
            "API read() invalid string 'return_only':\n{}",
            ruby_value(return_only)
        )));
    }
    let Some(filters) = params.get("filters") else {
        return Err(fault(format!(
            "API read() invalid/missing hash 'filters' (general condition):\n{}",
            echo()
        )));
    };
    let mut validator = Validator::new(schema, entity_name, entity, style);
    if !validator.filters(filters)? {
        return Err(fault(format!(
            "API read() invalid/missing hash 'filters' (general condition):\n{}",
            echo()
        )));
    }
    if page_values.iter().any(|value| *value <= 0) {
        validator.current_path = None;
        validator.defer(None);
    }
    Ok((entity_name, entity, validator.deferred))
}

/// Validate one sort entry's field name and direction.
fn validate_sort(sort: &Value) -> ReadResult<()> {
    let object = match sort {
        Value::Object(object) => object,
        Value::String(_) => {
            return Err(fault(format!(
                "API read() invalid/missing string 'field_name':\n{}",
                ruby_value(sort)
            )));
        }
        Value::Null | Value::Bool(_) => {
            return Err(fault(format!(
                "Uncaught exception! undefined method '[]' for {}",
                ruby::receiver(sort)
            )));
        }
        Value::Number(_) | Value::Array(_) => {
            return Err(fault(
                "Uncaught exception! no implicit conversion of String into Integer",
            ));
        }
    };
    if !object.get("field_name").is_some_and(Value::is_string) {
        return Err(fault(format!(
            "API read() invalid/missing string 'field_name':\n{}",
            ruby_value(sort)
        )));
    }
    if !matches!(
        object.get("direction").and_then(Value::as_str),
        Some("asc" | "desc")
    ) {
        return Err(fault(format!(
            "API read() invalid/missing string 'direction':\n{}",
            ruby_value(sort)
        )));
    }
    Ok(())
}

/// Check whether an additional filter preset is one Shotgun supports for this entity type.
fn valid_preset(entity_name: &str, preset: &Value) -> bool {
    matches!(
        (
            entity_name,
            preset.get("preset_name").and_then(Value::as_str),
            preset.get("latest_by").and_then(Value::as_str),
        ),
        ("Version", Some("CUT_SHOT_VERSIONS"), _)
            | (
                "Version",
                Some("LATEST"),
                Some("ENTITIES_CREATED_AT" | "BY_PIPELINE_STEP_NUMBER_AND_ENTITIES_CREATED_AT"),
            )
            | (
                "PublishedFile",
                Some("LATEST"),
                Some("ENTITIES_CREATED_AT" | "VERSION_NUMBER")
            )
            | ("Cut", Some("LATEST"), Some("REVISION_NUMBER"))
    )
}

#[cfg(test)]
mod tests {
    //! Check value parsers against behavior observed on a real Shotgun site.

    use super::*;

    /// Render wrong filter arities without embedding RPC's newline in REST.
    #[test]
    fn arity_fault_retains_transport_messages() {
        let super::super::ReadError::Structured(fault) = arity("is", "a 1-element", &[]) else {
            panic!("expected a structured fault");
        };
        assert_eq!(
            fault.message,
            "API read() 'is' 'relation' expects a 1-element array:\n[]"
        );
        assert_eq!(
            fault.summary.as_deref(),
            Some("API read() 'is' 'relation' expects a 1-element array: []")
        );
        assert!(matches!(fault.kind, FaultKind::Validation));
    }

    /// Render a null text operand using the reference's REST value layout.
    #[test]
    fn null_text_operand_fault_retains_transport_messages() {
        let prefix = "API read() 'contains' 'relation' expects a non-null value:";
        let super::super::ReadError::Structured(fault) =
            filter_values_fault(prefix, &[Value::Null])
        else {
            panic!("expected a structured fault");
        };
        assert_eq!(fault.message, format!("{prefix}\n[nil]"));
        assert_eq!(
            fault.summary.as_deref(),
            Some(format!("{prefix} [nil]").as_str())
        );
        assert!(matches!(fault.kind, FaultKind::Validation));
    }

    /// Distinguish the relative and calendar operand layouts observed in REST.
    #[test]
    fn date_operand_fault_retains_transport_messages() {
        let leaf = Leaf {
            entity: "Asset",
            name: "created_at",
            data_type: None,
        };
        for (values, rpc_values, rest_values) in [
            (vec![serde_json::json!("x")], "[\"x\"]", " [\"x\"]"),
            (
                vec![serde_json::json!("x"), serde_json::json!("DAY")],
                "[\"x\", \"DAY\"]",
                "  [\"x\", \"DAY\"]",
            ),
        ] {
            let super::super::ReadError::Structured(fault) =
                expected_scalar(&leaf, "Integer", &values[0], &values)
            else {
                panic!("expected a structured fault");
            };
            let prefix =
                "API read() Asset.created_at expected Integer data type(s) but got String (x):";
            assert_eq!(fault.message, format!("{prefix}\n{rpc_values}"));
            assert_eq!(
                fault.summary.as_deref(),
                Some(format!("{prefix}{rest_values}").as_str())
            );
            assert!(matches!(fault.kind, FaultKind::Validation));
        }
    }

    /// Keep relative time-unit errors in the reference REST envelope.
    #[test]
    fn relative_unit_fault_retains_transport_messages() {
        let leaf = Leaf {
            entity: "Asset",
            name: "created_at",
            data_type: None,
        };
        for (values, title) in [
            (
                vec![serde_json::json!(-1), serde_json::json!("DAY")],
                "API read() 'in_last' 'relation' expects at a positive Integer time unit: [-1, \"DAY\"]",
            ),
            (
                vec![serde_json::json!(1), serde_json::json!("WURPLE")],
                "API read() 'in_last' 'relation' doesn't support the 'WURPLE' time unit: [1, \"WURPLE\"] Valid time units: [\"HOUR\", \"DAY\", \"WEEK\", \"MONTH\", \"YEAR\"]",
            ),
        ] {
            let Err(super::super::ReadError::Structured(fault)) =
                relative(&leaf, "in_last", &values)
            else {
                panic!("expected a structured fault");
            };
            assert_eq!(fault.summary.as_deref(), Some(title));
            assert!(matches!(fault.kind, FaultKind::Validation));
        }
    }

    /// Keep the generic SQL failure's RPC prefix out of its REST title.
    #[test]
    fn crud_fault_retains_transport_messages() {
        let super::super::ReadError::Structured(fault) = crud_error("Task") else {
            panic!("expected a structured fault");
        };
        assert_eq!(
            fault.message,
            "API read() CRUD ERROR #10: Read failed for entity type [Task]"
        );
        assert_eq!(
            fault.summary.as_deref(),
            Some("Read failed for entity type [Task]")
        );
        assert!(matches!(fault.kind, FaultKind::Crud));
    }

    /// Convert REST filter strings with the reference's acceptance rules.
    #[test]
    fn rest_filter_strings_follow_reference_coercion() {
        use serde_json::json;
        for (text, expected) in [
            ("5", json!(5)),
            (
                " 5.9
",
                json!(5),
            ),
            ("-5.5", json!(-5)),
            (".5", json!(0)),
            ("5.", json!(5)),
            ("0005", json!(5)),
        ] {
            assert_eq!(
                coerce_string("number", text),
                Some(Some(expected)),
                "{text:?}"
            );
        }
        for text in [
            "+5", "1e3", "5abc", "5.5.5", ".", "-", "1_0", "0x10", "Infinity",
        ] {
            assert_eq!(coerce_string("number", text), Some(None), "{text:?}");
        }
        assert_eq!(coerce_string("float", "-0.5"), Some(Some(json!(-0.5))));
        assert_eq!(coerce_string("float", "1.5e2"), Some(None));
        assert_eq!(coerce_string("currency", "5.251"), Some(Some(json!(5.25))));
        assert_eq!(coerce_string("duration", "5.9"), Some(Some(json!(5))));
        assert_eq!(coerce_string("checkbox", "tRuE"), Some(Some(json!(true))));
        assert_eq!(coerce_string("checkbox", "F"), Some(Some(json!(false))));
        for text in ["yes", "1", " true", "on"] {
            assert_eq!(coerce_string("checkbox", text), Some(None), "{text:?}");
        }
        assert_eq!(coerce_string("percent", "5"), None);
        assert_eq!(coerce_string("timecode", "5"), None);
        assert_eq!(coerce_string("text", "5"), None);
    }

    /// Keep database value diagnostics in the CRUD envelope for both transports.
    #[test]
    fn deferred_value_fault_retains_transport_messages() {
        let schema = Schema::default();
        let entity = Entity::default();
        let mut validator = Validator {
            schema: &schema,
            entity_name: "EventLogEntry",
            entity: &entity,
            deferred: Deferred::default(),
            current_path: Some("session_uuid".into()),
            style: ReadStyle::JsonRpc,
        };
        validator.defer(Some(
            "invalid input syntax for type uuid: \"not-a-uuid\"".into(),
        ));
        let (_, super::super::ReadError::Structured(fault)) =
            validator.deferred.messages.pop().unwrap()
        else {
            panic!("expected a structured fault");
        };
        let title = "Please check your filters for possible invalid value, invalid input syntax for type uuid: \"not-a-uuid\". -- Read failed for entity type [EventLogEntry]";
        assert_eq!(fault.summary.as_deref(), Some(title));
        assert_eq!(fault.message, format!("API read() CRUD ERROR #10: {title}"));
        assert!(matches!(fault.kind, FaultKind::Crud));
    }

    /// Keep a dotted filter path in the source while naming its leaf field.
    #[test]
    fn unfilterable_fault_retains_rest_source() {
        let values = [Value::Null];
        let condition = Condition {
            path: "user.HumanUser.password_proxy",
            relation: "is",
            values: &values,
        };
        let super::super::ReadError::Structured(error) =
            unfilterable_fault("HumanUser", "password_proxy", "password", &condition)
        else {
            panic!("expected a structured fault");
        };
        assert_eq!(
            error.summary.as_deref(),
            Some(
                "API read() HumanUser.password_proxy's 'password' data type cannot be used in a filter."
            )
        );
        assert_eq!(error.field.as_deref(), Some("HumanUser.password_proxy"));
        assert_eq!(
            error.detail.as_deref(),
            Some(
                " data type cannot be used in a filter. Value: {\"path\" => \"user.HumanUser.password_proxy\", \"relation\" => \"is\", \"values\" => [nil]}"
            )
        );
    }

    /// Keep a non-null image value in both reference fault titles.
    #[test]
    fn image_filter_value_fault_has_transport_renderings() {
        let super::super::ReadError::Structured(fault) =
            image_value_fault("is", &[Value::String("x".into())])
        else {
            panic!("expected a structured fault");
        };
        assert_eq!(
            fault.message,
            "API read() 'is' 'relation' expects a nil value for 'image' data type:\n[\"x\"]"
        );
        assert_eq!(
            fault.summary.as_deref(),
            Some("API read() 'is' 'relation' expects a nil value for 'image' data type: [\"x\"]")
        );
    }

    /// Keep the RPC message and REST source for an unknown filter path distinct.
    #[test]
    fn unknown_field_fault_retains_both_transport_details() {
        let values = [serde_json::json!("x")];
        let condition = Condition {
            path: "sg_fake_sg_no_such_field",
            relation: "is",
            values: &values,
        };
        let super::super::ReadError::Structured(fault) = missing_field_fault("Asset", &condition)
        else {
            panic!("expected a structured fault");
        };
        assert_eq!(
            fault.message,
            "API read() Asset.sg_fake_sg_no_such_field doesn't exist:\n{\"path\" => \"sg_fake_sg_no_such_field\", \"relation\" => \"is\", \"values\" => [\"x\"]}"
        );
        assert_eq!(
            fault.summary.as_deref(),
            Some("API read() Asset.sg_fake_sg_no_such_field doesn't exist.")
        );
        assert_eq!(
            fault.field.as_deref(),
            Some("Asset.sg_fake_sg_no_such_field")
        );
        assert_eq!(
            fault.detail.as_deref(),
            Some(
                " does not exist. Value: {\"path\" => \"sg_fake_sg_no_such_field\", \"relation\" => \"is\", \"values\" => [\"x\"]}"
            )
        );
    }

    /// Keep reference REST source details without changing the RPC relation fault.
    #[test]
    fn invalid_relation_fault_retains_both_transport_details() {
        let values = [serde_json::json!(-10), serde_json::json!(10)];
        let leaf = Leaf {
            entity: "Asset",
            name: "sg_fake_sg_number",
            data_type: None,
        };
        let condition = Condition {
            path: "sg_fake_sg_number",
            relation: "not_between",
            values: &values,
        };
        let super::super::ReadError::Structured(fault) = invalid_relation_fault(
            (leaf.entity, leaf.name, leaf.data_type()),
            &condition,
            NUMERIC,
        ) else {
            panic!("expected a structured fault");
        };
        assert_eq!(
            fault.summary.as_deref(),
            Some(
                "API read() Asset.sg_fake_sg_number's 'number' data type doesn't support 'not_between' 'relation'"
            )
        );
        assert_eq!(fault.field.as_deref(), Some("Asset.sg_fake_sg_number"));
        assert_eq!(
            fault.detail.as_deref(),
            Some(
                " data type doesn't support 'not_between' 'relation'. Value: {\"path\" => \"sg_fake_sg_number\", \"relation\" => \"not_between\", \"values\" => [-10, 10]} Valid relations: [\"is\", \"is_not\", \"greater_than\", \"less_than\", \"between\", \"in\", \"not_in\"]"
            )
        );
        assert_eq!(
            fault.message,
            format!(
                "{}:\n{}\nValid relations:\n{}",
                fault.summary.as_deref().unwrap(),
                condition.ruby(),
                ruby::pretty_strings(NUMERIC.iter().copied())
            )
        );
    }

    /// Preserve the reference's compact REST title and original RPC value fault.
    #[test]
    fn invalid_value_type_fault_retains_both_transport_details() {
        let leaf = Leaf {
            entity: "Asset",
            name: "sg_fake_sg_list",
            data_type: None,
        };
        let super::super::ReadError::Structured(fault) =
            expected_classes(&leaf, &["String", "NilClass"], &serde_json::json!(123))
        else {
            panic!("expected a structured fault");
        };
        assert_eq!(
            fault.message,
            "API read() Asset.sg_fake_sg_list expected [String, NilClass] data type(s) but got Integer:\n123"
        );
        assert_eq!(
            fault.summary.as_deref(),
            Some(
                "API read() Asset.sg_fake_sg_list expected [String, NilClass] data type(s) but got Integer: 123"
            )
        );
        assert!(fault.field.is_none());
        assert!(fault.detail.is_none());
    }

    /// Keep Ruby's multiline class layout in REST link-value faults.
    #[test]
    fn link_value_type_rest_title_keeps_class_layout() {
        let leaf = Leaf {
            entity: "Task",
            name: "entity",
            data_type: None,
        };
        let super::super::ReadError::Structured(fault) =
            expected_classes(&leaf, &write::ENTITY_VALUE_CLASSES, &serde_json::json!("x"))
        else {
            panic!("expected a structured fault");
        };
        assert_eq!(
            fault.summary.as_deref(),
            Some(
                "API read() Task.entity expected [Hash,\n ActiveSupport::HashWithIndifferentAccess,\n ActionDispatch::Http::Parameters,\n ActionDispatch::Http::ParamsHashWithIndifferentAccess,\n NilClass] data type(s) but got String: \"x\""
            )
        );
    }

    /// Convert offsets to UTC and roll hour 24 into the next day, rejecting bad fields.
    #[test]
    fn utc_datetime_normalizes_offsets() {
        let utc = utc_datetime("2026-01-01T00:00:00Z").unwrap();
        assert_eq!(utc_datetime("2026-01-01T05:30:00+05:30").unwrap(), utc);
        assert_eq!(utc_datetime("2025-12-31T19:00:00-05:00").unwrap(), utc);
        assert_eq!(utc_datetime("2025-12-31T24:00:00z").unwrap(), utc);
        assert!(utc_datetime("2026-01-01T00:00:00+24:00").is_none());
        assert!(utc_datetime("2026-13-01T00:00:00Z").is_none());
        assert!(utc_datetime("2026-01-01 00:00:00").is_none());
    }

    /// Accept PostgreSQL's UUID spellings and return the canonical lowercase form.
    #[test]
    fn normalized_uuid_accepts_postgres_forms() {
        let canonical = "567b687c-def7-11df-9e1e-00304898dbee";
        for text in [
            canonical,
            "567B687C-DEF7-11DF-9E1E-00304898DBEE",
            "{567b687c-def7-11df-9e1e-00304898dbee}",
            "567b687cdef711df9e1e00304898dbee",
        ] {
            assert_eq!(normalized_uuid(text).as_deref(), Some(canonical), "{text}");
        }
        assert!(normalized_uuid("not-a-uuid").is_none());
        assert!(normalized_uuid("").is_none());
    }
}
