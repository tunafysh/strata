use std::collections::BTreeMap;

use serde::{
    Deserialize, Serialize,
    ser::{SerializeMap, Serializer},
};
use serde_json::{Map, Value};

/// Arbitrary provider-specific JSON fields preserved alongside standardized schema properties.
pub type SchemaMetadata = Map<String, Value>;

/// Top-level schema exposed by a provider, keyed by resource type name.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProviderSchema {
    #[serde(default)]
    pub resource_schemas: BTreeMap<String, ResourceSchema>,
    #[serde(default)]
    pub data_source_schemas: BTreeMap<String, ResourceSchema>,
    #[serde(flatten)]
    pub metadata: SchemaMetadata,
}

/// Schema for a single resource type, describing its attributes and provider metadata.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ResourceSchema {
    #[serde(default)]
    pub attributes: BTreeMap<String, AttributeSchema>,
    #[serde(flatten)]
    pub metadata: SchemaMetadata,
}

/// Type constraint for a resource attribute.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttributeType {
    String,
    Number,
    Boolean,
    List(Box<AttributeType>),
    Map(Box<AttributeType>),
    Object(BTreeMap<String, AttributeType>),
    Dynamic,
}

/// Schema definition for a single resource attribute.
///
/// Unknown fields deserialize into `metadata` and are re-emitted during serialization
/// unless they collide with the standardized attribute keys.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct AttributeSchema {
    #[serde(rename = "type", default = "default_attribute_type")]
    pub attribute_type: AttributeType,
    #[serde(default)]
    pub required: bool,
    #[serde(default)]
    pub computed: bool,
    #[serde(default)]
    pub sensitive: bool,
    #[serde(default)]
    pub requires_replace: bool,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(flatten)]
    pub metadata: SchemaMetadata,
}

impl Serialize for AttributeSchema {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let metadata_count = self
            .metadata
            .iter()
            .filter(|(key, _)| !is_standardized_attribute_key(key))
            .count();
        let field_count = usize::from(!is_dynamic(&self.attribute_type))
            + usize::from(self.required)
            + usize::from(self.computed)
            + usize::from(self.sensitive)
            + usize::from(self.requires_replace)
            + usize::from(self.description.is_some())
            + metadata_count;
        let mut map = serializer.serialize_map(Some(field_count))?;

        if !is_dynamic(&self.attribute_type) {
            map.serialize_entry("type", &self.attribute_type)?;
        }
        if self.required {
            map.serialize_entry("required", &self.required)?;
        }
        if self.computed {
            map.serialize_entry("computed", &self.computed)?;
        }
        if self.sensitive {
            map.serialize_entry("sensitive", &self.sensitive)?;
        }
        if self.requires_replace {
            map.serialize_entry("requires_replace", &self.requires_replace)?;
        }
        if let Some(description) = &self.description {
            map.serialize_entry("description", description)?;
        }
        // Standardized struct fields take precedence so stale values in `metadata`
        // cannot emit duplicate JSON object keys.
        for (key, value) in self
            .metadata
            .iter()
            .filter(|(key, _)| !is_standardized_attribute_key(key))
        {
            map.serialize_entry(key, value)?;
        }

        map.end()
    }
}

fn default_attribute_type() -> AttributeType {
    AttributeType::Dynamic
}

fn is_dynamic(attribute_type: &AttributeType) -> bool {
    matches!(attribute_type, AttributeType::Dynamic)
}

fn is_standardized_attribute_key(key: &str) -> bool {
    matches!(
        key,
        "type" | "required" | "computed" | "sensitive" | "requires_replace" | "description"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn every_attribute_type_round_trips() {
        let object_fields = BTreeMap::from([
            ("enabled".to_owned(), AttributeType::Boolean),
            (
                "labels".to_owned(),
                AttributeType::List(Box::new(AttributeType::String)),
            ),
        ]);
        let cases = [
            (AttributeType::String, json!("string")),
            (AttributeType::Number, json!("number")),
            (AttributeType::Boolean, json!("boolean")),
            (
                AttributeType::List(Box::new(AttributeType::String)),
                json!({"list": "string"}),
            ),
            (
                AttributeType::Map(Box::new(AttributeType::Number)),
                json!({"map": "number"}),
            ),
            (
                AttributeType::Object(object_fields),
                json!({
                    "object": {
                        "enabled": "boolean",
                        "labels": { "list": "string" }
                    }
                }),
            ),
            (AttributeType::Dynamic, json!("dynamic")),
        ];

        for (attribute_type, expected_json) in cases {
            let json = serde_json::to_value(&attribute_type).unwrap();
            assert_eq!(json, expected_json);
            assert_eq!(
                serde_json::from_value::<AttributeType>(json).unwrap(),
                attribute_type
            );
        }
    }

    #[test]
    fn omitted_attribute_fields_use_compatible_defaults() {
        let attribute: AttributeSchema = serde_json::from_value(json!({
            "provider_extension": { "mode": "legacy" }
        }))
        .unwrap();

        assert_eq!(attribute.attribute_type, AttributeType::Dynamic);
        assert!(!attribute.required);
        assert!(!attribute.computed);
        assert!(!attribute.sensitive);
        assert!(!attribute.requires_replace);
        assert_eq!(attribute.description, None);
        assert_eq!(attribute.metadata["provider_extension"]["mode"], "legacy");
        assert_eq!(
            serde_json::to_value(attribute).unwrap(),
            json!({ "provider_extension": { "mode": "legacy" } })
        );
    }

    #[test]
    fn schema_round_trips_standard_fields_and_arbitrary_metadata() {
        let value = json!({
            "resource_schemas": {
                "local_file": {
                    "attributes": {
                        "filename": {
                            "type": "string",
                            "required": true,
                            "description": "Path of the file",
                            "provider_extension": { "mode": "strict" }
                        },
                        "file_permission": {
                            "type": "string",
                            "optional": true
                        }
                    },
                    "provider_extension": { "enabled": true }
                }
            },
            "provider_extension": "preserved",
            "data_source_schemas": {}
        });

        let schema: ProviderSchema = serde_json::from_value(value.clone()).unwrap();
        let filename_schema = &schema.resource_schemas["local_file"].attributes["filename"];
        assert_eq!(filename_schema.attribute_type, AttributeType::String);
        assert!(filename_schema.required);
        assert!(!filename_schema.computed);
        assert!(!filename_schema.sensitive);
        assert_eq!(
            filename_schema.metadata["provider_extension"]["mode"],
            "strict"
        );
        assert_eq!(
            schema.resource_schemas["local_file"].attributes["file_permission"].metadata["optional"],
            true
        );
        assert_eq!(
            schema.resource_schemas["local_file"].attributes["filename"]
                .description
                .as_deref(),
            Some("Path of the file")
        );
        assert_eq!(
            schema.resource_schemas["local_file"].metadata["provider_extension"]["enabled"],
            true
        );
        assert_eq!(serde_json::to_value(schema).unwrap(), value);
    }

    #[test]
    fn standardized_fields_take_precedence_over_metadata() {
        let mut metadata = SchemaMetadata::new();
        metadata.insert("type".to_owned(), json!("dynamic"));
        metadata.insert("required".to_owned(), json!(false));
        metadata.insert("computed".to_owned(), json!(false));
        metadata.insert("sensitive".to_owned(), json!(false));
        metadata.insert("requires_replace".to_owned(), json!(false));
        metadata.insert("description".to_owned(), json!("metadata description"));
        metadata.insert("provider_extension".to_owned(), json!("preserved"));

        let attribute = AttributeSchema {
            attribute_type: AttributeType::String,
            required: true,
            computed: true,
            sensitive: true,
            requires_replace: true,
            description: Some("standard description".to_owned()),
            metadata,
        };
        let value = serde_json::to_value(&attribute).unwrap();

        assert_eq!(value["type"], "string");
        assert_eq!(value["required"], true);
        assert_eq!(value["computed"], true);
        assert_eq!(value["sensitive"], true);
        assert_eq!(value["description"], "standard description");
        assert_eq!(value["provider_extension"], "preserved");
        let decoded = serde_json::from_value::<AttributeSchema>(value).unwrap();
        assert_eq!(decoded.attribute_type, AttributeType::String);
        assert!(decoded.required);
        assert!(decoded.computed);
        assert!(decoded.sensitive);
        assert!(decoded.requires_replace);
        assert_eq!(decoded.description.as_deref(), Some("standard description"));
        assert_eq!(
            decoded.metadata,
            serde_json::from_value(json!({"provider_extension": "preserved"})).unwrap()
        );
    }
}
