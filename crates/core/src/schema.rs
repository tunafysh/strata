use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// Normalized attribute types used internally by Strata.
///
/// Provider adapters convert their native type representations into
/// this shared type system before schemas reach the engine.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttributeType {
    /// A UTF-8 string value.
    String,

    /// A numeric value.
    Number,

    /// A boolean value.
    Boolean,

    /// A list containing values of a single type.
    List(Box<AttributeType>),

    /// A map whose values share a single type.
    Map(Box<AttributeType>),

    /// An object with individually defined attribute types.
    Object(BTreeMap<String, AttributeType>),

    /// A value whose type is not constrained by the schema.
    ///
    /// Used when a provider exposes a type Strata cannot normalize.
    #[default]
    Dynamic,
}

/// Schema describing a single attribute of a resource or data source.
///
/// Common properties used by Strata are represented as typed fields.
/// Provider-specific properties are preserved in metadata.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct AttributeSchema {
    /// Normalized type of the attribute.
    ///
    /// Provider adapters convert their native type representations
    /// into Strata's shared `AttributeType`.
    #[serde(
        rename = "type",
        default,
        skip_serializing_if = "AttributeType::is_dynamic"
    )]
    pub attribute_type: AttributeType,

    /// Whether the attribute must be supplied by the configuration.
    #[serde(default, skip_serializing_if = "is_false")]
    pub required: bool,

    /// Whether the provider computes the attribute's value.
    ///
    /// Computed attributes generally cannot be configured by the user.
    #[serde(default, skip_serializing_if = "is_false")]
    pub computed: bool,

    /// Whether the attribute contains sensitive information.
    ///
    /// Sensitive values should be protected from unintended exposure.
    #[serde(default, skip_serializing_if = "is_false")]
    pub sensitive: bool,

    /// Whether changing the attribute requires replacing the object.
    #[serde(default, skip_serializing_if = "is_false")]
    pub requires_replace: bool,

    /// Human-readable explanation of the attribute.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,

    /// Additional provider-specific properties.
    ///
    /// Strata preserves these fields without interpreting them.
    /// Essentially an escape hatch :P
    #[serde(flatten)]
    pub metadata: SchemaMetadata,
}

/// Additional JSON properties supplied by a provider.
///
/// Strata preserves these fields even when it does not interpret them.
/// This allows providers to expose backend-specific schema information
/// without requiring changes to Strata's internal schema model.
///
/// Essentially an escape hatch :P
pub type SchemaMetadata = Map<String, Value>;

impl AttributeType {
    fn is_dynamic(&self) -> bool {
        matches!(self, Self::Dynamic)
    }
}

/// Complete schema exposed by a provider.
///
/// Resources and data sources use the same object schema because both
/// describe named objects with attributes. Their behavior is handled
/// separately by the provider interface.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ProviderSchema {
    /// Schemas for resource types supported by this provider.
    #[serde(default)]
    pub resource_schemas: BTreeMap<String, ObjectSchema>,

    /// Schemas for data source types supported by this provider.
    #[serde(default)]
    pub data_source_schemas: BTreeMap<String, ObjectSchema>,

    /// Provider-specific properties not defined by Strata.
    #[serde(flatten)]
    pub metadata: SchemaMetadata,
}

/// Shared schema describing the attributes of a resource or data source.
///
/// Keeping this structure independent of the provider backend allows
/// Terraform and WASM providers to expose schemas through the same
/// internal representation.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ObjectSchema {
    /// Attributes accepted or exposed by this object.
    #[serde(default)]
    pub attributes: BTreeMap<String, AttributeSchema>,

    /// Additional object-level properties supplied by the provider.
    #[serde(flatten)]
    pub metadata: SchemaMetadata,
}

/// Returns whether a boolean field has its default value.
///
/// Used to omit false properties when serializing schemas.
/// Dw we're not braindead
fn is_false(value: &bool) -> bool {
    !value
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// Ensures resource schemas, data source schemas, and provider
    /// metadata survive serialization without losing information.
    #[test]
    fn schema_round_trips() {
        let value = json!({
            "resource_schemas": {
                "local_file": {
                    "attributes": {
                        "filename": {
                            "type": "string",
                            "required": true,
                            "description": "Path of the file",
                            "provider_extension": {
                                "mode": "strict"
                            }
                        }
                    },
                    "provider_extension": {
                        "enabled": true
                    }
                }
            },
            "data_source_schemas": {
                "local_file": {
                    "attributes": {
                        "content": {
                            "type": "string",
                            "computed": true
                        }
                    }
                }
            },
            "provider_extension": "preserved"
        });

        let schema: ProviderSchema = serde_json::from_value(value.clone()).unwrap();

        assert!(schema.resource_schemas.contains_key("local_file"));
        assert!(schema.data_source_schemas.contains_key("local_file"));

        assert_eq!(
            schema.resource_schemas["local_file"].attributes["filename"].attribute_type,
            AttributeType::String
        );

        assert_eq!(
            schema.resource_schemas["local_file"].attributes["filename"].metadata["provider_extension"]
                ["mode"],
            "strict"
        );

        assert_eq!(serde_json::to_value(schema).unwrap(), value);
    }

    /// Ensures an empty attribute schema serializes without
    /// unnecessary default-valued properties.
    #[test]
    fn attribute_defaults_are_omitted() {
        let attribute = AttributeSchema::default();

        assert_eq!(serde_json::to_value(attribute).unwrap(), json!({}));
    }

    /// Ensures structured provider-defined types and common
    /// attribute properties can coexist.
    #[test]
    fn attribute_properties_are_preserved() {
        let attribute: AttributeSchema = serde_json::from_value(json!({
            "type": {
                "object": {
                    "enabled": "boolean"
                }
            },
            "required": true,
            "sensitive": true,
            "provider_extension": {
                "custom": true
            }
        }))
        .unwrap();

        assert_eq!(
            attribute.attribute_type,
            AttributeType::Object(BTreeMap::from([(
                "enabled".to_owned(),
                AttributeType::Boolean
            ),]))
        );

        assert!(attribute.required);
        assert!(attribute.sensitive);

        assert_eq!(attribute.metadata["provider_extension"]["custom"], true);
    }

    /// Ensures unknown attribute properties are not discarded
    /// when a schema is deserialized and serialized again.
    #[test]
    fn unknown_attribute_properties_survive_round_trip() {
        let value = json!({
            "optional": true,
            "provider_specific": {
                "mode": "custom"
            }
        });

        let attribute: AttributeSchema = serde_json::from_value(value.clone()).unwrap();

        assert_eq!(serde_json::to_value(attribute).unwrap(), value);
    }
}
