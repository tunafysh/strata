
use std::{
    fs,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};
use strata_provider_sdk::{
    Guest, ProviderError, ResourceDefinition, ResourceState,
};

#[derive(Default)]
pub struct FileProvider {
    root: PathBuf,
}

#[derive(Deserialize)]
struct FileConfig {
    root: PathBuf,
}

#[derive(Deserialize, Serialize)]
struct LocalFileAttributes {
    filename: PathBuf,
    content: String,
    #[serde(default = "default_file_permission")]
    file_permission: String,
}

fn default_file_permission() -> String {
    "0644".into()
}

fn provider_error(code: &str, error: impl std::fmt::Display) -> ProviderError {
    ProviderError {
        code: code.into(),
        message: error.to_string(),
        retryable: false,
    }
}

impl FileProvider {
    fn resolve(&self, filename: &Path) -> Result<PathBuf, ProviderError> {
        if filename.is_absolute() {
            return Err(provider_error("invalid_path", "Absolute paths are not allowed"));
        }

        if filename.components().any(|c| {
            matches!(c, std::path::Component::ParentDir)
        }) {
            return Err(provider_error("invalid_path", "Parent directory traversal is not allowed"));
        }

        Ok(self.root.join(filename))
    }
}

impl Guest for FileProvider {
    fn configure(config: String) -> Result<(), ProviderError> {
        let _config: FileConfig = serde_json::from_str(&config)
            .map_err(|e| provider_error("invalid_config", e))?;

        Ok(())
    }

    fn get_schema() -> Result<String, ProviderError> {
        Ok(serde_json::json!({
            "resource_schemas": {
                "local_file": {
                    "attributes": {
                        "filename": { "type": "string", "required": true },
                        "content": { "type": "string", "required": true },
                        "file_permission": { "type": "string", "optional": true }
                    }
                }
            }
        }).to_string())
    }

    fn read(address: String) -> Result<Option<ResourceState>, ProviderError> {
        let _ = address;
        Ok(None)
    }

    fn create(definition: ResourceDefinition) -> Result<ResourceState, ProviderError> {
        let _ = definition;
        todo!()
    }

    fn update(
        current: ResourceState,
        desired: ResourceDefinition,
    ) -> Result<ResourceState, ProviderError> {
        let _ = (current, desired);
        todo!()
    }

    fn delete(state: ResourceState) -> Result<(), ProviderError> {
        let _ = state;
        todo!()
    }
}
