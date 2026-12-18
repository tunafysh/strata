use std::collections::BTreeMap;

use anyhow::{Context, Result};
use serde_json::{Map, Value, json};
use strata_core::schema::{
    AttributeSchema, AttributeType, ProviderSchema, ResourceSchema, SchemaMetadata,
};

use crate::protocol::generated::{
    Schema, get_provider_schema::Response as GetProviderSchemaResponse, schema,
};

/// Translates a Terraform `GetProviderSchema` response into Strata's [`ProviderSchema`],
/// preserving Terraform-only metadata (data sources, capabilities, schema version) in `metadata`.
pub fn translate_provider_schema(response: &GetProviderSchemaResponse) -> Result<ProviderSchema> {
    let mut resource_schemas = BTreeMap::new();
    for (name, resource) in &response.resource_schemas {
        resource_schemas.insert(name.clone(), translate_schema(resource)?);
    }

    let mut metadata = SchemaMetadata::new();
    let mut data_sources = Map::new();
    for (name, data_source) in &response.data_source_schemas {
        data_sources.insert(
            name.clone(),
            serde_json::to_value(translate_schema(data_source)?)
                .context("failed to serialize translated Terraform data-source schema")?,
        );
    }
    metadata.insert(
        "data_source_schemas".to_owned(),
        Value::Object(data_sources),
    );
    if let Some(provider) = &response.provider {
        metadata.insert(
            "provider_schema".to_owned(),
            serde_json::to_value(translate_schema(provider)?)
                .context("failed to serialize translated Terraform provider schema")?,
        );
    }
    if let Some(provider_meta) = &response.provider_meta {
        metadata.insert(
            "provider_meta_schema".to_owned(),
            serde_json::to_value(translate_schema(provider_meta)?)
                .context("failed to serialize translated Terraform provider-meta schema")?,
        );
    }
    metadata.insert(
        "terraform_server_capabilities".to_owned(),
        json!({
            "plan_destroy": response.server_capabilities.as_ref().is_some_and(|caps| caps.plan_destroy),
            "move_resource_state": response.server_capabilities.as_ref().is_some_and(|caps| caps.move_resource_state),
            "generate_resource_config": response.server_capabilities.as_ref().is_some_and(|caps| caps.generate_resource_config),
        }),
    );

    Ok(ProviderSchema {
        resource_schemas,
        metadata,
    })
}

/// Translates a single Terraform block [`Schema`] into a Strata [`ResourceSchema`].
pub fn translate_schema(schema: &Schema) -> Result<ResourceSchema> {
    let block = schema
        .block
        .as_ref()
        .context("Terraform schema is missing its block")?;
    let mut attributes = BTreeMap::new();
    for attribute in &block.attributes {
        attributes.insert(attribute.name.clone(), translate_attribute(attribute)?);
    }

    for nested_block in &block.block_types {
        let block = nested_block.block.as_ref().with_context(|| {
            format!(
                "Terraform nested block `{}` is missing its schema",
                nested_block.type_name
            )
        })?;
        let nested_attributes = block
            .attributes
            .iter()
            .map(|attribute| Ok((attribute.name.clone(), translate_attribute(attribute)?)))
            .collect::<Result<BTreeMap<_, _>>>()?;
        let nested_sensitive = nested_attributes
            .values()
            .any(|attribute| attribute.sensitive);
        let fields = nested_attributes
            .iter()
            .map(|(name, attribute)| (name.clone(), attribute.attribute_type.clone()))
            .collect();
        let nesting = schema::nested_block::NestingMode::try_from(nested_block.nesting)
            .unwrap_or(schema::nested_block::NestingMode::Invalid);
        let attribute_type = match nesting {
            schema::nested_block::NestingMode::List | schema::nested_block::NestingMode::Set => {
                AttributeType::List(Box::new(AttributeType::Object(fields)))
            }
            schema::nested_block::NestingMode::Map => {
                AttributeType::Map(Box::new(AttributeType::Object(fields)))
            }
            _ => AttributeType::Object(fields),
        };
        let mut metadata = SchemaMetadata::new();
        metadata.insert("terraform_optional".to_owned(), Value::Bool(true));
        metadata.insert(
            "terraform_nested_block".to_owned(),
            json!({
                "nesting": format!("{nesting:?}").to_lowercase(),
                "min_items": nested_block.min_items,
                "max_items": nested_block.max_items,
                "attributes": nested_attributes,
                "description": block.description,
                "deprecated": block.deprecated,
                "deprecation_message": block.deprecation_message,
            }),
        );
        attributes.insert(
            nested_block.type_name.clone(),
            AttributeSchema {
                attribute_type,
                required: false,
                computed: block.computed,
                sensitive: nested_sensitive,
                requires_replace: false,
                description: (!block.description.is_empty()).then(|| block.description.clone()),
                metadata,
            },
        );
    }

    let mut metadata = SchemaMetadata::new();
    metadata.insert(
        "terraform_schema_version".to_owned(),
        Value::from(schema.version),
    );
    metadata.insert(
        "description".to_owned(),
        Value::from(block.description.clone()),
    );
    metadata.insert(
        "description_kind".to_owned(),
        Value::from(block.description_kind),
    );
    metadata.insert("deprecated".to_owned(), Value::Bool(block.deprecated));
    metadata.insert(
        "deprecation_message".to_owned(),
        Value::from(block.deprecation_message.clone()),
    );
    metadata.insert("computed".to_owned(), Value::Bool(block.computed));

    Ok(ResourceSchema {
        attributes,
        metadata,
    })
}

fn translate_attribute(attribute: &schema::Attribute) -> Result<AttributeSchema> {
    let mut metadata = SchemaMetadata::new();
    metadata.insert(
        "terraform_optional".to_owned(),
        Value::Bool(attribute.optional),
    );
    metadata.insert(
        "terraform_deprecated".to_owned(),
        Value::Bool(attribute.deprecated),
    );
    metadata.insert(
        "terraform_deprecation_message".to_owned(),
        Value::from(attribute.deprecation_message.clone()),
    );
    metadata.insert(
        "terraform_write_only".to_owned(),
        Value::Bool(attribute.write_only),
    );
    metadata.insert(
        "description_kind".to_owned(),
        Value::from(attribute.description_kind),
    );

    let mut nested_sensitive = false;
    let attribute_type = if let Some(nested_type) = &attribute.nested_type {
        let nested = nested_type
            .attributes
            .iter()
            .map(|attribute| Ok((attribute.name.clone(), translate_attribute(attribute)?)))
            .collect::<Result<BTreeMap<_, _>>>()?;
        nested_sensitive = nested.values().any(|attribute| attribute.sensitive);
        let fields = nested
            .iter()
            .map(|(name, attribute)| (name.clone(), attribute.attribute_type.clone()))
            .collect();
        let nesting = schema::object::NestingMode::try_from(nested_type.nesting)
            .unwrap_or(schema::object::NestingMode::Invalid);
        metadata.insert(
            "terraform_nested_attributes".to_owned(),
            serde_json::to_value(nested)
                .context("failed to preserve nested Terraform attributes")?,
        );
        metadata.insert(
            "terraform_nesting_mode".to_owned(),
            Value::from(format!("{nesting:?}").to_lowercase()),
        );
        match nesting {
            schema::object::NestingMode::List | schema::object::NestingMode::Set => {
                AttributeType::List(Box::new(AttributeType::Object(fields)))
            }
            schema::object::NestingMode::Map => {
                AttributeType::Map(Box::new(AttributeType::Object(fields)))
            }
            _ => AttributeType::Object(fields),
        }
    } else {
        let type_value: Value = serde_json::from_slice(&attribute.r#type).with_context(|| {
            format!(
                "invalid Terraform type encoding for attribute `{}`",
                attribute.name
            )
        })?;
        metadata.insert("terraform_type".to_owned(), type_value.clone());
        translate_type(&type_value)
    };

    Ok(AttributeSchema {
        attribute_type,
        required: attribute.required,
        computed: attribute.computed,
        sensitive: attribute.sensitive || nested_sensitive,
        requires_replace: false,
        description: (!attribute.description.is_empty()).then(|| attribute.description.clone()),
        metadata,
    })
}

fn translate_type(value: &Value) -> AttributeType {
    match value {
        Value::String(name) => match name.as_str() {
            "string" => AttributeType::String,
            "number" => AttributeType::Number,
            "bool" | "boolean" => AttributeType::Boolean,
            _ => AttributeType::Dynamic,
        },
        Value::Array(tuple) if tuple.len() == 2 => {
            let Some(name) = tuple[0].as_str() else {
                return AttributeType::Dynamic;
            };
            match name {
                "list" | "set" => AttributeType::List(Box::new(translate_type(&tuple[1]))),
                "map" => AttributeType::Map(Box::new(translate_type(&tuple[1]))),
                "object" => tuple[1]
                    .as_object()
                    .map(|fields| {
                        AttributeType::Object(
                            fields
                                .iter()
                                .map(|(name, ty)| (name.clone(), translate_type(ty)))
                                .collect(),
                        )
                    })
                    .unwrap_or(AttributeType::Dynamic),
                _ => AttributeType::Dynamic,
            }
        }
        _ => AttributeType::Dynamic,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;

    #[test]
    fn translates_nested_attribute_flags_and_deprecation() {
        let schema = Schema {
            version: 3,
            block: Some(schema::Block {
                attributes: vec![schema::Attribute {
                    name: "settings".to_owned(),
                    r#type: br#"["object",{"count":"number","enabled":"bool"}]"#.to_vec(),
                    optional: true,
                    deprecated: true,
                    description: "Nested settings".to_owned(),
                    ..Default::default()
                }],
                ..Default::default()
            }),
        };

        let translated = translate_schema(&schema).unwrap();
        let attribute = &translated.attributes["settings"];
        assert_eq!(
            attribute.attribute_type,
            AttributeType::Object(BTreeMap::from([
                ("count".to_owned(), AttributeType::Number),
                ("enabled".to_owned(), AttributeType::Boolean),
            ]))
        );
        assert_eq!(attribute.metadata["terraform_optional"], true);
        assert_eq!(attribute.metadata["terraform_deprecated"], true);
        assert_eq!(attribute.description.as_deref(), Some("Nested settings"));
        assert_eq!(translated.metadata["terraform_schema_version"], 3);
    }

    #[test]
    fn nested_sensitive_attributes_mark_the_parent_for_redaction() {
        let schema = Schema {
            block: Some(schema::Block {
                attributes: vec![schema::Attribute {
                    name: "credentials".to_owned(),
                    nested_type: Some(schema::Object {
                        attributes: vec![schema::Attribute {
                            name: "token".to_owned(),
                            r#type: br#""string""#.to_vec(),
                            sensitive: true,
                            ..Default::default()
                        }],
                        nesting: schema::object::NestingMode::Single as i32,
                        ..Default::default()
                    }),
                    ..Default::default()
                }],
                ..Default::default()
            }),
            ..Default::default()
        };

        assert!(translate_schema(&schema).unwrap().attributes["credentials"].sensitive);
    }

    #[test]
    fn preserves_terraform_only_set_type_and_provider_schema_metadata() {
        let response = GetProviderSchemaResponse {
            resource_schemas: HashMap::from([(
                "example_item".to_owned(),
                Schema {
                    block: Some(schema::Block {
                        attributes: vec![schema::Attribute {
                            name: "items".to_owned(),
                            r#type: br#"["set","string"]"#.to_vec(),
                            optional: true,
                            ..Default::default()
                        }],
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            )]),
            data_source_schemas: HashMap::from([(
                "example_lookup".to_owned(),
                Schema {
                    block: Some(schema::Block::default()),
                    ..Default::default()
                },
            )]),
            ..Default::default()
        };

        let translated = translate_provider_schema(&response).unwrap();
        assert_eq!(
            translated.resource_schemas["example_item"].attributes["items"].attribute_type,
            AttributeType::List(Box::new(AttributeType::String))
        );
        assert_eq!(
            translated.resource_schemas["example_item"].attributes["items"].metadata["terraform_type"],
            json!(["set", "string"])
        );
        assert!(translated.metadata["data_source_schemas"]["example_lookup"].is_object());
    }
}
