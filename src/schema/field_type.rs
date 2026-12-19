//! Typed field metadata backed by the unchanged source JSON.

use std::{collections::BTreeMap, io};

use serde_json::{Map, Value};

use super::Result;

/// Original metadata sources, kept separate and unchanged for lossless persistence.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Metadata {
    pub official: Option<Value>,
    pub javascript: Option<Value>,
    pub inferred: Option<Value>,
}

impl Metadata {
    /// Create a metadata bundle without merging or normalizing its sources.
    pub fn new(
        official: Option<Value>,
        javascript: Option<Value>,
        inferred: Option<Value>,
    ) -> Self {
        Self {
            official,
            javascript,
            inferred,
        }
    }

    /// Read an official wrapped property, preserving the original JSON in this bundle.
    pub fn official_property(&self, name: &str) -> Result<Option<&Value>> {
        let Some(official) = self.official.as_ref() else {
            return Ok(None);
        };
        let official = official
            .as_object()
            .ok_or_else(|| io::Error::other("official field metadata must be an object"))?;
        let Some(properties) = official.get("properties") else {
            return Ok(None);
        };
        let properties = properties
            .as_object()
            .ok_or_else(|| io::Error::other("official field properties must be an object"))?;
        let Some(property) = properties.get(name) else {
            return Ok(None);
        };
        let value = property
            .as_object()
            .and_then(|property| property.get("value"))
            .ok_or_else(|| io::Error::other(format!("official property {name} has no value")))?;
        Ok(Some(value))
    }

    /// Read a JavaScript metadata property without conflating absence with JSON null.
    pub fn javascript_property(&self, name: &str) -> Result<Option<&Value>> {
        property(self.javascript.as_ref(), "JavaScript", name)
    }

    /// Read an inferred metadata property without changing the source metadata.
    pub fn inferred_property(&self, name: &str) -> Result<Option<&Value>> {
        property(self.inferred.as_ref(), "inferred", name)
    }
}

/// Read a property from a metadata object, rejecting an invalid object shape.
fn property<'a>(
    metadata: Option<&'a Value>,
    source: &str,
    name: &str,
) -> Result<Option<&'a Value>> {
    let Some(metadata) = metadata else {
        return Ok(None);
    };
    Ok(metadata
        .as_object()
        .ok_or_else(|| io::Error::other(format!("{source} field metadata must be an object")))?
        .get(name))
}

/// Interpret an optional JSON string without accepting an incorrect value type.
fn string<'a>(value: Option<&'a Value>, name: &str) -> Result<Option<&'a str>> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => Ok(Some(value)),
        Some(_) => Err(io::Error::other(format!("{name} must be a string or null")).into()),
    }
}

/// Interpret an optional JSON array of strings and reject malformed members.
fn strings<'a>(value: Option<&'a Value>, name: &str) -> Result<Option<Vec<&'a str>>> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Array(values)) => values
            .iter()
            .map(|value| {
                value
                    .as_str()
                    .ok_or_else(|| io::Error::other(format!("{name} must contain only strings")))
            })
            .collect::<std::result::Result<Vec<_>, _>>()
            .map(Some)
            .map_err(Into::into),
        Some(_) => Err(io::Error::other(format!("{name} must be an array or null")).into()),
    }
}

/// Read a relationship reference reported as either one string or a list of strings.
fn association<'a>(value: Option<&'a Value>, name: &str) -> Result<Option<Vec<&'a str>>> {
    match value {
        Some(Value::String(value)) => Ok(Some(vec![value.as_str()])),
        _ => strings(value, name),
    }
}

/// Interpret an optional JSON object without silently accepting other shapes.
fn object<'a>(value: Option<&'a Value>, name: &str) -> Result<Option<&'a Map<String, Value>>> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Object(value)) => Ok(Some(value)),
        Some(_) => Err(io::Error::other(format!("{name} must be an object or null")).into()),
    }
}

/// Interpret an optional boolean property and report incompatible source values.
fn boolean(value: Option<&Value>, name: &str) -> Result<Option<bool>> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(value)) => Ok(Some(*value)),
        Some(_) => Err(io::Error::other(format!("{name} must be a boolean or null")).into()),
    }
}

/// Declare one variant and one distinct metadata type for each known field type.
macro_rules! field_types {
    ($( $variant:ident($metadata:ident) => $name:literal ),+ $(,)?) => {
        /// A Shotgun field type and the metadata belonging to that particular type.
        #[derive(Clone, Debug, PartialEq)]
        pub enum FieldType {
            $(
                #[doc = concat!("Metadata for a `", $name, "` field.")]
                $variant($metadata),
            )+
            /// An unrecognized future type, preserved without guessing its meaning.
            Unknown(UnknownMetadata),
        }

        /// A future field type whose name and metadata are retained without interpretation.
        #[derive(Clone, Debug, PartialEq)]
        pub struct UnknownMetadata {
            name: String,
            metadata: Metadata,
        }

        $(
            #[doc = concat!("Source metadata for a `", $name, "` field.")]
            #[derive(Clone, Debug, PartialEq)]
            pub struct $metadata {
                metadata: Metadata,
            }

            impl $metadata {
                /// Return the original metadata sources for this field.
                pub fn metadata(&self) -> &Metadata {
                    &self.metadata
                }
            }
        )+

        impl FieldType {
            /// Parse the type name while retaining all metadata, including unknown properties.
            pub fn new(name: &str, metadata: Metadata) -> Result<Self> {
                if name.is_empty() {
                    return Err(io::Error::other("field has no data type").into());
                }
                Ok(match name {
                    $( $name => Self::$variant($metadata { metadata }), )+
                    _ => Self::Unknown(UnknownMetadata { name: name.to_owned(), metadata }),
                })
            }

            /// Return the exact type name used in SQLite and the server metadata.
            pub fn as_str(&self) -> &str {
                match self {
                    $( Self::$variant(_) => $name, )+
                    Self::Unknown(value) => &value.name,
                }
            }

            /// Access the original official, JavaScript, and inferred JSON.
            pub fn metadata(&self) -> &Metadata {
                match self {
                    $( Self::$variant(value) => &value.metadata, )+
                    Self::Unknown(value) => &value.metadata,
                }
            }

            /// Update inference in place without touching either source's JSON.
            pub(crate) fn metadata_mut(&mut self) -> &mut Metadata {
                match self {
                    $( Self::$variant(value) => &mut value.metadata, )+
                    Self::Unknown(value) => &mut value.metadata,
                }
            }
        }
    };
}

field_types! {
    Number(NumberMetadata) => "number",
    Checkbox(CheckboxMetadata) => "checkbox",
    Duration(DurationMetadata) => "duration",
    Float(FloatMetadata) => "float",
    Percent(PercentMetadata) => "percent",
    Currency(CurrencyMetadata) => "currency",
    Text(TextMetadata) => "text",
    Date(DateMetadata) => "date",
    DateTime(DateTimeMetadata) => "date_time",
    Image(ImageMetadata) => "image",
    List(ListMetadata) => "list",
    StatusList(StatusListMetadata) => "status_list",
    Url(UrlMetadata) => "url",
    Serializable(SerializableMetadata) => "serializable",
    EntityType(EntityTypeMetadata) => "entity_type",
    Color(ColorMetadata) => "color",
    Uuid(UuidMetadata) => "uuid",
    Password(PasswordMetadata) => "password",
    Jsonb(JsonbMetadata) => "jsonb",
    Timecode(TimecodeMetadata) => "timecode",
    Entity(EntityMetadata) => "entity",
    MultiEntity(MultiEntityMetadata) => "multi_entity",
    Addressing(AddressingMetadata) => "addressing",
    TagList(TagListMetadata) => "tag_list",
    Footage(FootageMetadata) => "footage",
    SystemTaskType(SystemTaskTypeMetadata) => "system_task_type",
    Calculated(CalculatedMetadata) => "calculated",
    Summary(SummaryMetadata) => "summary",
    PivotColumn(PivotColumnMetadata) => "pivot_column",
    UrlTemplate(UrlTemplateMetadata) => "url_template",
}

impl UnknownMetadata {
    /// Return the unrecognized type name without normalizing it.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Return the unknown type's unmodified metadata sources.
    pub fn metadata(&self) -> &Metadata {
        &self.metadata
    }
}

/// Supply string default-value accessors only to field types that support them.
macro_rules! string_defaults {
    ($($metadata:ident),+ $(,)?) => {
        $(
            impl $metadata {
                /// Read the official default value, rejecting a non-string value.
                pub fn default_value(&self) -> Result<Option<&str>> {
                    string(self.metadata.official_property("default_value")?, "default_value")
                }
            }
        )+
    };
}

string_defaults!(
    TextMetadata,
    DateMetadata,
    DateTimeMetadata,
    ListMetadata,
    StatusListMetadata,
    EntityTypeMetadata,
    ColorMetadata,
    UuidMetadata,
    PasswordMetadata,
    TimecodeMetadata,
);

/// Supply numeric default-value accessors to integer and real-valued fields.
macro_rules! numeric_defaults {
    ($ty:ty, $parse:ident, $($metadata:ident),+ $(,)?) => {
        $(
            impl $metadata {
                /// Read the official numeric default, rejecting a non-numeric value.
                pub fn default_value(&self) -> Result<Option<$ty>> {
                    match self.metadata.official_property("default_value")? {
                        None | Some(Value::Null) => Ok(None),
                        Some(value) => value.$parse().map(Some).ok_or_else(|| {
                            io::Error::other("default_value has an invalid numeric type").into()
                        }),
                    }
                }
            }
        )+
    };
}

numeric_defaults!(i64, as_i64, NumberMetadata, DurationMetadata);
numeric_defaults!(
    f64,
    as_f64,
    FloatMetadata,
    PercentMetadata,
    CurrencyMetadata
);

impl CheckboxMetadata {
    /// Read the official boolean default value.
    pub fn default_value(&self) -> Result<Option<bool>> {
        boolean(
            self.metadata.official_property("default_value")?,
            "default_value",
        )
    }
}

impl ListMetadata {
    /// Read list choices, preferring the official source over JavaScript.
    pub fn valid_values(&self) -> Result<Option<Vec<&str>>> {
        match self.official_valid_values()? {
            Some(values) => Ok(Some(values)),
            None => self.javascript_values(),
        }
    }

    /// Read official choices, keeping absence distinct from an empty list.
    pub fn official_valid_values(&self) -> Result<Option<Vec<&str>>> {
        strings(
            self.metadata.official_property("valid_values")?,
            "valid_values",
        )
    }

    /// Read JavaScript list choices without overwriting the official choices.
    pub fn javascript_values(&self) -> Result<Option<Vec<&str>>> {
        strings(self.metadata.javascript_property("values")?, "values")
    }
}

impl StatusListMetadata {
    /// Read status codes from the official schema or the JavaScript subset.
    pub fn valid_values(&self) -> Result<Option<Vec<&str>>> {
        match strings(
            self.metadata.official_property("valid_values")?,
            "valid_values",
        )? {
            Some(values) => Ok(Some(values)),
            None => strings(
                self.metadata.javascript_property("status_list_subset")?,
                "status_list_subset",
            ),
        }
    }

    /// Read status codes hidden from the official field's selection list.
    pub fn hidden_values(&self) -> Result<Option<Vec<&str>>> {
        strings(
            self.metadata.official_property("hidden_values")?,
            "hidden_values",
        )
    }

    /// Read the official status-code display-name mapping.
    pub fn display_values(&self) -> Result<Option<BTreeMap<&str, &str>>> {
        let Some(values) = object(
            self.metadata.official_property("display_values")?,
            "display_values",
        )?
        else {
            return Ok(None);
        };
        values
            .iter()
            .map(|(key, value)| {
                value
                    .as_str()
                    .map(|value| (key.as_str(), value))
                    .ok_or_else(|| io::Error::other("display_values must map strings to strings"))
            })
            .collect::<std::result::Result<BTreeMap<_, _>, _>>()
            .map(Some)
            .map_err(Into::into)
    }
}

/// Supply relationship accessors to both single and multi-entity field types.
macro_rules! entity_metadata {
    ($($metadata:ident),+ $(,)?) => {
        $(
            impl $metadata {
                /// Read the preferred allowed types, falling back through the available sources.
                pub fn allowed_types(&self) -> Result<Option<Vec<&str>>> {
                    if let Some(types) = self.javascript_allowed_types()? {
                        return Ok(Some(types));
                    }
                    if let Some(types) = self.valid_types()? {
                        return Ok(Some(types));
                    }
                    self.inferred_allowed_types()
                }

                /// Read the official allowed target entity types.
                pub fn valid_types(&self) -> Result<Option<Vec<&str>>> {
                    strings(self.metadata.official_property("valid_types")?, "valid_types")
                }

                /// Read target types reported by the JavaScript schema separately.
                pub fn javascript_allowed_types(&self) -> Result<Option<Vec<&str>>> {
                    strings(
                        self.metadata.javascript_property("allowed_entity_types")?,
                        "allowed_entity_types",
                    )
                }

                /// Read target types inferred for synthetic fields separately.
                pub fn inferred_allowed_types(&self) -> Result<Option<Vec<&str>>> {
                    strings(
                        self.metadata.inferred_property("allowed_entity_types")?,
                        "allowed_entity_types",
                    )
                }

                /// Read inverse associations reported by the JavaScript schema.
                pub fn javascript_inverse_associations(&self) -> Result<Option<Vec<&str>>> {
                    association(
                        self.metadata.javascript_property("inverse_association")?,
                        "inverse_association",
                    )
                }

                /// Read inverse associations generated by schema inference.
                pub fn inferred_inverse_associations(&self) -> Result<Option<Vec<&str>>> {
                    association(
                        self.metadata.inferred_property("inverse_association")?,
                        "inverse_association",
                    )
                }
            }
        )+
    };
}

entity_metadata!(
    EntityMetadata,
    MultiEntityMetadata,
    AddressingMetadata,
    TagListMetadata
);

impl EntityMetadata {
    /// Read polymorphic reverse-field mappings from the JavaScript schema.
    pub fn javascript_reverse_fields(&self) -> Result<Option<&Map<String, Value>>> {
        object(
            self.metadata.javascript_property("reverse_fields")?,
            "reverse_fields",
        )
    }
}

impl MultiEntityMetadata {
    /// Read the connection entity reported by the JavaScript schema, if any.
    pub fn javascript_connection(&self) -> Result<Option<&str>> {
        string(
            self.metadata
                .javascript_property("through_join_entity_type")?,
            "through_join_entity_type",
        )
    }

    /// Read the inferred connection entity independently of the server metadata.
    pub fn inferred_connection(&self) -> Result<Option<&str>> {
        string(
            self.metadata
                .inferred_property("through_join_entity_type")?,
            "through_join_entity_type",
        )
    }

    /// Read the inferred source endpoint field on the connection entity.
    pub fn inferred_source_field(&self) -> Result<Option<&str>> {
        string(
            self.metadata.inferred_property("fake_sg_source_field")?,
            "fake_sg_source_field",
        )
    }

    /// Read the inferred target endpoint field on the connection entity.
    pub fn inferred_target_field(&self) -> Result<Option<&str>> {
        string(
            self.metadata.inferred_property("fake_sg_target_field")?,
            "fake_sg_target_field",
        )
    }
}

impl UrlTemplateMetadata {
    /// Read the URL template whose `{field}` tokens are filled from each record.
    ///
    /// Only the JavaScript schema carries the template; the official schema
    /// has no property for it.
    pub fn template(&self) -> Result<Option<&str>> {
        string(
            self.metadata.javascript_property("url_template_template")?,
            "url_template_template",
        )
    }

    /// Read the link label the web app shows for the generated URL.
    pub fn link_name(&self) -> Result<Option<&str>> {
        string(
            self.metadata
                .javascript_property("url_template_link_name")?,
            "url_template_link_name",
        )
    }
}

impl CalculatedMetadata {
    /// Read the official calculated function, falling back to JavaScript metadata.
    pub fn function(&self) -> Result<Option<&str>> {
        let official = string(
            self.metadata.official_property("calculated_function")?,
            "calculated_function",
        )?;
        match official {
            Some(value) => Ok(Some(value)),
            None => string(
                self.metadata.javascript_property("calculated_function")?,
                "calculated_function",
            ),
        }
    }

    /// Read the calculated field's official or JavaScript renderer.
    pub fn renderer(&self) -> Result<Option<&str>> {
        match string(self.metadata.official_property("renderer")?, "renderer")? {
            Some(renderer) => Ok(Some(renderer)),
            None => string(self.metadata.javascript_property("renderer")?, "renderer"),
        }
    }
}

impl SummaryMetadata {
    /// Read the official or JavaScript field whose values are summarized.
    pub fn summary_field(&self) -> Result<Option<&str>> {
        match string(
            self.metadata.official_property("summary_field")?,
            "summary_field",
        )? {
            Some(field) => Ok(Some(field)),
            None => string(
                self.metadata.javascript_property("summary_field")?,
                "summary_field",
            ),
        }
    }

    /// Read the official or JavaScript summary aggregation mode (for example, `record_count` or `sum`).
    pub fn summary_default(&self) -> Result<Option<&str>> {
        match string(
            self.metadata.official_property("summary_default")?,
            "summary_default",
        )? {
            Some(mode) => Ok(Some(mode)),
            None => string(
                self.metadata.javascript_property("summary_default")?,
                "summary_default",
            ),
        }
    }

    /// Read the official or JavaScript summary query without modifying its contents.
    pub fn query(&self) -> Result<Option<&Map<String, Value>>> {
        match object(self.metadata.official_property("query")?, "query")? {
            Some(query) => Ok(Some(query)),
            None => object(self.metadata.javascript_property("query")?, "query"),
        }
    }
}

impl PivotColumnMetadata {
    /// Read the JavaScript query that defines this pivot column.
    pub fn query(&self) -> Result<Option<&Map<String, Value>>> {
        object(self.metadata.javascript_property("query")?, "query")
    }
}

impl ImageMetadata {
    /// Read whether the image field uses a query to select its image.
    pub fn use_query(&self) -> Result<Option<bool>> {
        boolean(
            self.metadata.official_property("image_use_query")?,
            "image_use_query",
        )
    }

    /// Read the image renderer from the official schema, or else the JavaScript schema.
    ///
    /// `use_uploaded_image` shows the record's own upload, `use_image_query`
    /// shows the first record its query finds, and `use_latest_version_or_note`
    /// (Tasks) shows the newest linked Version or Note with an image.
    pub fn render_method(&self) -> Result<Option<&str>> {
        match string(
            self.metadata.official_property("render_method")?,
            "render_method",
        )? {
            Some(method) => Ok(Some(method)),
            None => string(
                self.metadata.javascript_property("render_method")?,
                "render_method",
            ),
        }
    }

    /// Read the JavaScript query that picks the shown image, when one is saved.
    ///
    /// Only the JavaScript schema carries it. A field in query mode without a
    /// saved query uses the default one (the newest Version linked through
    /// `entity`).
    pub fn query(&self) -> Result<Option<&Map<String, Value>>> {
        object(self.metadata.javascript_property("query")?, "query")
    }

    /// Read the renderer choices reported by the official schema.
    pub fn allowed_render_methods(&self) -> Result<Option<Vec<&str>>> {
        strings(
            self.metadata.official_property("allowed_render_methods")?,
            "allowed_render_methods",
        )
    }

    /// Read image sort definitions without assuming their nested structure.
    ///
    /// The official schema holds a list; the JavaScript schema holds the same
    /// list as JSON text, which is parsed when the official value is missing.
    pub fn image_sorts(&self) -> Result<Option<Vec<Value>>> {
        match self.metadata.official_property("image_sorts")? {
            None | Some(Value::Null) => {}
            Some(Value::Array(values)) => return Ok(Some(values.clone())),
            Some(_) => return Err(io::Error::other("image_sorts must be an array or null").into()),
        }
        match self.metadata.javascript_property("image_sorts")? {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(text)) => match serde_json::from_str(text) {
                Ok(Value::Array(values)) => Ok(Some(values)),
                _ => Err(io::Error::other("image_sorts must be a JSON list").into()),
            },
            Some(Value::Array(values)) => Ok(Some(values.clone())),
            Some(_) => Err(io::Error::other("image_sorts must be an array or null").into()),
        }
    }
}

impl UrlMetadata {
    /// Read whether links should open in a new window.
    pub fn open_in_new_window(&self) -> Result<Option<bool>> {
        boolean(
            self.metadata.official_property("open_in_new_window")?,
            "open_in_new_window",
        )
    }
}
