use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::{self, Display},
};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use thiserror::Error;

/// Map of JSON attribute names to values for a resource definition or state.
pub type ResourceAttributes = Map<String, Value>;

/// Stable resource identifier formatted as `<resource_type>.<name>`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ResourceId(pub String);

impl Display for ResourceId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// Provider-declared resource type name (for example `local_file`).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ResourceType(pub String);

/// Desired resource configuration produced by Starlark evaluation.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct ResourceDefinition {
    pub address: ResourceId,
    pub resource_type: ResourceType,
    pub attributes: ResourceAttributes,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attribute_references: Vec<AttributeReference>,
    /// Requests creation of a replacement before deletion of the current resource.
    #[serde(default, skip_serializing_if = "is_false")]
    pub create_before_destroy: bool,
    /// Requests deletion and recreation of a resource no matter if any changes were made.
    #[serde(default, skip_serializing_if = "is_false")]
    pub recreate: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub depends_on: Vec<ResourceId>,
    /// Marks attributes for redaction in logs; values are still passed to providers.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub sensitive_attributes: BTreeSet<String>,
}

/// Persisted or provider-returned state of a managed resource.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct ResourceState {
    pub address: ResourceId,
    pub resource_type: ResourceType,
    pub attributes: ResourceAttributes,
    /// Requests creation of a replacement before deletion of the current resource.
    #[serde(default, skip_serializing_if = "is_false")]
    pub create_before_destroy: bool,
    /// Provider identifier that manages this resource, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub depends_on: Vec<ResourceId>,
    /// Marks attributes for redaction; state-file persistence omits their values.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub sensitive_attributes: BTreeSet<String>,
    /// Opaque provider-owned state, kept outside user-visible resource attributes.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub provider_metadata: BTreeMap<String, Value>,
}

fn is_false(value: &bool) -> bool {
    !*value
}

impl fmt::Debug for ResourceDefinition {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ResourceDefinition")
            .field("address", &self.address)
            .field("resource_type", &self.resource_type)
            .field("create_before_destroy", &self.create_before_destroy)
            .field(
                "attributes",
                &redacted_attributes(&self.attributes, &self.sensitive_attributes),
            )
            .field("sensitive_attributes", &self.sensitive_attributes)
            .finish()
    }
}

impl fmt::Debug for ResourceState {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ResourceState")
            .field("address", &self.address)
            .field("resource_type", &self.resource_type)
            .field("create_before_destroy", &self.create_before_destroy)
            .field("provider", &self.provider)
            .field(
                "attributes",
                &redacted_attributes(&self.attributes, &self.sensitive_attributes),
            )
            .field("sensitive_attributes", &self.sensitive_attributes)
            .field(
                "provider_metadata_keys",
                &self.provider_metadata.keys().collect::<Vec<_>>(),
            )
            .finish()
    }
}

/// Placeholder string displayed in place of sensitive attribute values.
pub const SENSITIVE_VALUE_MARKER: &str = "(sensitive value)";

impl ResourceState {
    /// Returns a copy of `attributes` with sensitive entries replaced by `(sensitive value)`.
    ///
    /// Sensitive keys omitted from persisted state are included with the redaction marker.
    pub fn redacted_attributes(&self) -> ResourceAttributes {
        redacted_attributes(&self.attributes, &self.sensitive_attributes)
    }
}

/// Returns a copy of `attributes` with any key in `sensitive_attributes` redacted.
///
/// Keys present in `sensitive_attributes` whose values were stripped during state persistence
/// are also populated with `(sensitive value)`.
pub fn redacted_attributes(
    attributes: &ResourceAttributes,
    sensitive_attributes: &BTreeSet<String>,
) -> ResourceAttributes {
    let mut redacted = ResourceAttributes::with_capacity(
        attributes.len().saturating_add(sensitive_attributes.len()),
    );
    for (name, value) in attributes {
        let value = if sensitive_attributes.contains(name) {
            Value::String(SENSITIVE_VALUE_MARKER.to_owned())
        } else {
            value.clone()
        };
        redacted.insert(name.clone(), value);
    }
    for name in sensitive_attributes {
        redacted
            .entry(name.clone())
            .or_insert_with(|| Value::String(SENSITIVE_VALUE_MARKER.to_owned()));
    }
    redacted
}

/// Lifecycle operation executed against a provider.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResourceOperation {
    Read,
    Create,
    ReCreate,
    Update,
    Delete,
}

/// Input payload passed to a provider for a [`ResourceOperation`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OperationInput {
    Read {
        address: ResourceId,
    },
    Create {
        definition: ResourceDefinition,
    },
    Update {
        current: ResourceState,
        desired: ResourceDefinition,
    },
    Delete {
        state: ResourceState,
    },
}

/// Output payload returned by a provider after executing a [`ResourceOperation`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OperationOutput {
    Read(Option<ResourceState>),
    Create(ResourceState),
    Update(ResourceState),
    Delete,
}

/// Structured error returned across the provider boundary.
#[derive(Debug, Clone, PartialEq, Eq, Error, Serialize, Deserialize)]
#[error("{code}: {message}")]
pub struct OperationError {
    pub code: String,
    pub message: String,
    pub retryable: bool,
}

/// Convenience result alias for provider resource operations.
pub type OperationResult = Result<OperationOutput, OperationError>;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttributeReference {
    pub attribute: String,
    pub resource: ResourceId,
    pub attribute_path: Vec<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn definition() -> ResourceDefinition {
        ResourceDefinition {
            address: ResourceId("file.example".to_owned()),
            resource_type: ResourceType("local_file".to_owned()),
            create_before_destroy: false,
            recreate: false,
            attributes: serde_json::from_value(json!({
                "filename": "hello.txt",
                "metadata": { "owner": "test" }
            }))
            .unwrap(),
            attribute_references: Vec::new(),
            depends_on: Vec::new(),
            sensitive_attributes: BTreeSet::new(),
        }
    }

    #[test]
    fn resource_definition_round_trips_as_json_object() {
        let definition = definition();

        let value = serde_json::to_value(&definition).unwrap();
        assert_eq!(value["address"], "file.example");
        assert_eq!(value["resource_type"], "local_file");
        assert_eq!(value["attributes"]["metadata"]["owner"], "test");
        assert_eq!(
            serde_json::from_value::<ResourceDefinition>(value).unwrap(),
            definition
        );
    }

    #[test]
    fn operation_types_and_errors_round_trip() {
        let input = OperationInput::Update {
            current: ResourceState {
                address: ResourceId("file.example".to_owned()),
                resource_type: ResourceType("local_file".to_owned()),
                attributes: definition().attributes.clone(),
                create_before_destroy: false,
                provider: None,
                depends_on: Vec::new(),
                sensitive_attributes: BTreeSet::new(),
                provider_metadata: BTreeMap::new(),
            },
            desired: definition(),
        };
        let input_json = serde_json::to_value(&input).unwrap();
        assert_eq!(
            serde_json::from_value::<OperationInput>(input_json).unwrap(),
            input
        );

        let output = OperationOutput::Read(None);
        let output_json = serde_json::to_value(&output).unwrap();
        assert_eq!(
            serde_json::from_value::<OperationOutput>(output_json).unwrap(),
            output
        );

        let error = OperationError {
            code: "provider_failure".to_owned(),
            message: "operation failed".to_owned(),
            retryable: true,
        };
        let error_json = serde_json::to_value(&error).unwrap();
        assert_eq!(error_json["retryable"], true);
        assert_eq!(
            serde_json::from_value::<OperationError>(error_json).unwrap(),
            error
        );
    }

    #[test]
    fn sensitive_attributes_round_trip_and_debug_redacts_values() {
        let definition = ResourceDefinition {
            sensitive_attributes: BTreeSet::from(["password".to_owned()]),
            attributes: serde_json::from_value(json!({
                "username": "alice",
                "password": "do-not-print"
            }))
            .unwrap(),
            depends_on: Vec::new(),
            ..definition()
        };
        let serialized = serde_json::to_value(&definition).unwrap();
        assert!(serialized["attributes"]["password"] == "do-not-print");
        assert_eq!(
            serde_json::from_value::<ResourceDefinition>(serialized).unwrap(),
            definition
        );

        let debug = format!("{definition:?}");
        assert!(debug.contains("username"));
        assert!(debug.contains("(sensitive value)"));
        assert!(!debug.contains("do-not-print"));
    }

    #[test]
    fn provider_metadata_round_trips_without_appearing_in_debug_output() {
        let secret = "provider-private-test-value";
        let state = ResourceState {
            provider_metadata: BTreeMap::from([(
                "terraform".to_owned(),
                serde_json::json!({"private": secret, "schema_version": 2}),
            )]),
            ..ResourceState {
                address: ResourceId("file.example".to_owned()),
                resource_type: ResourceType("local_file".to_owned()),
                attributes: definition().attributes,
                create_before_destroy: false,
                provider: None,
                depends_on: Vec::new(),
                sensitive_attributes: BTreeSet::new(),
                provider_metadata: BTreeMap::new(),
            }
        };
        let serialized = serde_json::to_value(&state).unwrap();
        let restored: ResourceState = serde_json::from_value(serialized).unwrap();

        assert_eq!(restored, state);
        assert!(!format!("{state:?}").contains(secret));
    }

    #[test]
    fn definitions_without_sensitivity_metadata_remain_compatible() {
        let value = json!({
            "address": "file.example",
            "resource_type": "local_file",
            "attributes": {"filename": "hello.txt"}
        });
        let definition: ResourceDefinition = serde_json::from_value(value).unwrap();
        assert!(definition.sensitive_attributes.is_empty());
        assert!(
            serde_json::to_value(definition)
                .unwrap()
                .get("sensitive_attributes")
                .is_none()
        );
    }

    #[test]
    fn resource_lifecycle_setting_round_trips_and_defaults_for_legacy_json() {
        let definition = ResourceDefinition {
            create_before_destroy: true,
            ..definition()
        };
        let serialized = serde_json::to_value(&definition).unwrap();
        assert_eq!(serialized["create_before_destroy"], true);
        assert!(
            serde_json::from_value::<ResourceDefinition>(serialized)
                .unwrap()
                .create_before_destroy
        );

        let legacy = serde_json::json!({
            "address": "local_file.example",
            "resource_type": "local_file",
            "attributes": {}
        });
        assert!(
            !serde_json::from_value::<ResourceDefinition>(legacy)
                .unwrap()
                .create_before_destroy
        );
    }

    #[test]
    fn resource_state_lifecycle_and_provider_round_trip_with_legacy_defaults() {
        let state = ResourceState {
            address: ResourceId("local_file.example".to_owned()),
            resource_type: ResourceType("local_file".to_owned()),
            attributes: definition().attributes,
            create_before_destroy: true,
            provider: Some("registry.terraform.io/hashicorp/local".to_owned()),
            depends_on: Vec::new(),
            sensitive_attributes: BTreeSet::new(),
            provider_metadata: BTreeMap::new(),
        };
        let serialized = serde_json::to_value(&state).unwrap();
        assert_eq!(serialized["create_before_destroy"], true);
        assert_eq!(
            serialized["provider"],
            "registry.terraform.io/hashicorp/local"
        );
        assert_eq!(
            serde_json::from_value::<ResourceState>(serialized).unwrap(),
            state
        );

        let legacy = serde_json::json!({
            "address": "local_file.example",
            "resource_type": "local_file",
            "attributes": {}
        });
        let parsed: ResourceState = serde_json::from_value(legacy).unwrap();
        assert!(!parsed.create_before_destroy);
        assert!(parsed.provider.is_none());
    }

    #[test]
    fn redacted_attributes_includes_sensitive_keys_omitted_from_persisted_state() {
        let mut attributes = ResourceAttributes::new();
        attributes.insert("filename".to_owned(), json!("keep.txt"));

        let state = ResourceState {
            address: ResourceId("local_file.keep".to_owned()),
            resource_type: ResourceType("local_file".to_owned()),
            attributes,
            create_before_destroy: false,
            provider: None,
            depends_on: Vec::new(),
            sensitive_attributes: BTreeSet::from(["content".to_owned()]),
            provider_metadata: BTreeMap::new(),
        };

        let serialized = serde_json::to_value(&state).unwrap();
        let deserialized: ResourceState = serde_json::from_value(serialized).unwrap();
        assert_eq!(
            deserialized.sensitive_attributes,
            BTreeSet::from(["content".to_owned()])
        );

        let redacted = deserialized.redacted_attributes();
        assert_eq!(redacted["filename"], json!("keep.txt"));
        assert_eq!(redacted["content"], json!("(sensitive value)"));
        assert!(format!("{deserialized:?}").contains("(sensitive value)"));
    }
}
