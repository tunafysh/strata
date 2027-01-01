use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::{self, Display},
    ops::{Deref, DerefMut},
};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use thiserror::Error;

/// JSON attributes belonging to an object definition or state.
pub type ResourceAttributes = Map<String, Value>;

/// Stable object identifier.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ResourceId(pub String);

impl Display for ResourceId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// Provider-declared object type.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ResourceType(pub String);

/// Shared configuration for resources and data sources.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct Definition {
    pub address: ResourceId,
    pub resource_type: ResourceType,
    pub attributes: ResourceAttributes,

    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attribute_references: Vec<AttributeReference>,

    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub depends_on: Vec<ResourceId>,

    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub sensitive_attributes: BTreeSet<String>,
}

/// Desired configuration of a managed resource.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct ResourceDefinition {
    #[serde(flatten)]
    pub definition: Definition,

    /// Create a replacement before deleting the existing resource.
    #[serde(default, skip_serializing_if = "is_false")]
    pub create_before_destroy: bool,

    /// Force replacement regardless of detected changes.
    #[serde(default, skip_serializing_if = "is_false")]
    pub recreate: bool,
}

/// Configuration of a read-only data source.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct DataSourceDefinition {
    #[serde(flatten)]
    pub definition: Definition,
}

impl Deref for ResourceDefinition {
    type Target = Definition;

    fn deref(&self) -> &Self::Target {
        &self.definition
    }
}

impl DerefMut for ResourceDefinition {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.definition
    }
}

impl Deref for DataSourceDefinition {
    type Target = Definition;

    fn deref(&self) -> &Self::Target {
        &self.definition
    }
}

impl DerefMut for DataSourceDefinition {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.definition
    }
}

/// Persisted or provider-returned state of a managed resource.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct ResourceState {
    pub address: ResourceId,
    pub resource_type: ResourceType,
    pub attributes: ResourceAttributes,

    #[serde(default, skip_serializing_if = "is_false")]
    pub create_before_destroy: bool,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,

    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub depends_on: Vec<ResourceId>,

    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub sensitive_attributes: BTreeSet<String>,

    /// Opaque provider-owned state.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub provider_metadata: BTreeMap<String, Value>,
}

fn is_false(value: &bool) -> bool {
    !*value
}

// -----------------------------------------------------------------------------
// Debug formatting and sensitive attribute handling
// -----------------------------------------------------------------------------

pub const SENSITIVE_VALUE_MARKER: &str = "(sensitive value)";

/// Returns attributes with sensitive values redacted.
pub fn redacted_attributes(
    attributes: &ResourceAttributes,
    sensitive_attributes: &BTreeSet<String>,
) -> ResourceAttributes {
    let mut redacted = ResourceAttributes::new();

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

impl Definition {
    pub fn redacted_attributes(&self) -> ResourceAttributes {
        redacted_attributes(&self.attributes, &self.sensitive_attributes)
    }
}

impl ResourceState {
    pub fn redacted_attributes(&self) -> ResourceAttributes {
        redacted_attributes(&self.attributes, &self.sensitive_attributes)
    }
}

// --------------------------
// Debug implementations
// --------------------------

impl fmt::Debug for Definition {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Definition")
            .field("address", &self.address)
            .field("resource_type", &self.resource_type)
            .field("attributes", &self.redacted_attributes())
            .field("attribute_references", &self.attribute_references)
            .field("depends_on", &self.depends_on)
            .field("sensitive_attributes", &self.sensitive_attributes)
            .finish()
    }
}

impl fmt::Debug for ResourceDefinition {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ResourceDefinition")
            .field("definition", &self.definition)
            .field("create_before_destroy", &self.create_before_destroy)
            .field("recreate", &self.recreate)
            .finish()
    }
}

impl fmt::Debug for DataSourceDefinition {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DataSourceDefinition")
            .field("definition", &self.definition)
            .finish()
    }
}

impl fmt::Debug for ResourceState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ResourceState")
            .field("address", &self.address)
            .field("resource_type", &self.resource_type)
            .field("attributes", &self.redacted_attributes())
            .field("create_before_destroy", &self.create_before_destroy)
            .field("provider", &self.provider)
            .field("depends_on", &self.depends_on)
            .field("sensitive_attributes", &self.sensitive_attributes)
            .field(
                "provider_metadata_keys",
                &self.provider_metadata.keys().collect::<Vec<_>>(),
            )
            .finish()
    }
}

// -----------------------------------------------------------------------------
// Provider operations
// -----------------------------------------------------------------------------

/// Lifecycle operation executed against a resource provider.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResourceOperation {
    Read,
    Create,
    ReCreate,
    Update,
    Delete,
}

/// Input passed to a resource provider.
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

/// Output returned by a resource provider.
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

pub type OperationResult = Result<OperationOutput, OperationError>;

// -----------------------------------------------------------------------------
// Attribute references
// -----------------------------------------------------------------------------

/// Reference to an attribute belonging to another object.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttributeReference {
    pub attribute: String,
    pub object: ResourceId,
    pub attribute_path: Vec<String>,
}
