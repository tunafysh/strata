use std::{fs, path::Path};

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use toml::from_str;

use crate::provider::ProviderReference;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Capabilities {
    pub filesystem: bool,
    pub network: bool,
    pub environment: bool,
    pub process: bool,
}

// Sana alkış yok, anca finger snap
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    pub name: String,
    pub version: String,
    pub api_version: String,
    pub description: Option<String>,
    pub capabilities: Capabilities,
}

impl Manifest {
    pub fn from_file(path: &Path) -> Result<Manifest> {
        let file = fs::read_to_string(path)?;

        let manifest: Manifest = from_str(&file)?;
        Ok(manifest)
    }

    pub fn validate(&self) -> Result<()> {
        if self.name.trim().is_empty() {
            bail!("provider name cannot be empty");
        }

        if self.version.trim().is_empty() {
            bail!("provider version cannot be empty");
        }

        if self.api_version.trim().is_empty() {
            bail!("provider API version cannot be empty");
        }

        Ok(())
    }

    pub fn reference(&self) -> ProviderReference {
        ProviderReference {
            name: self.name.clone(),
            version: self.version.clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provider_reference_uses_manifest_name_and_version() {
        let manifest = Manifest {
            name: "example".to_owned(),
            version: "1.2.3".to_owned(),
            api_version: "0.1.0".to_owned(),
            description: None,
            capabilities: Capabilities {
                filesystem: false,
                network: false,
                environment: false,
                process: false,
            },
        };

        assert_eq!(
            manifest.reference(),
            ProviderReference {
                name: "example".to_owned(),
                version: "1.2.3".to_owned(),
            }
        );
    }
}
