use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use thiserror::Error;

pub type ResourceAttributes = Map<String, Value>;

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ResourceId(pub String);

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ResourceType(pub String);

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ResourceDefinition {
    pub address: ResourceId,
    pub resource_type: ResourceType,
    pub attributes: ResourceAttributes,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ResourceState {
    pub address: ResourceId,
    pub resource_type: ResourceType,
    pub attributes: ResourceAttributes,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResourceOperation {
    Read,
    Create,
    Update,
    Delete,
}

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

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OperationOutput {
    Read(Option<ResourceState>),
    Create(ResourceState),
    Update(ResourceState),
    Delete,
}

#[derive(Debug, Clone, PartialEq, Eq, Error, Serialize, Deserialize)]
#[error("{code}: {message}")]
pub struct OperationError {
    pub code: String,
    pub message: String,
    pub retryable: bool,
}

pub type OperationResult = Result<OperationOutput, OperationError>;

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn definition() -> ResourceDefinition {
        ResourceDefinition {
            address: ResourceId("file.example".to_owned()),
            resource_type: ResourceType("local_file".to_owned()),
            attributes: serde_json::from_value(json!({
                "filename": "hello.txt",
                "metadata": { "owner": "test" }
            }))
            .unwrap(),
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
}
