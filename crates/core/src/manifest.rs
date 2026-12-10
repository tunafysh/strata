use std::{fs, path::Path, str::FromStr};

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

#[derive(Debug, Default, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ProviderAddress {
    pub name: String,
    pub author: String,
    pub registry: String,
}

impl FromStr for ProviderAddress {
    type Err = anyhow::Error;

    fn from_str(value: &str) -> Result<Self> {
        let parts: Vec<&str> = value.split('/').collect();

        if parts.len() != 3 {
            bail!("Invalid provider address: {value}");
        }

        Ok(Self {
            registry: parts[0].to_owned(),
            author: parts[1].to_owned(),
            name: parts[2].to_owned(),
        })
    }
}

impl std::fmt::Display for ProviderAddress {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}/{}/{}", self.registry, self.author, self.name)
    }
}

// Sana alkış yok, anca finger snap
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    #[serde(flatten)]
    pub address: ProviderAddress,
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
        if self.address.name.trim().is_empty() {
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
            address: self.address.clone(),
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
            address: ProviderAddress {
                name: "test".to_owned(),
                author: "example".to_owned(),
                registry: "registry.example.com".to_owned(),
            },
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
                address: ProviderAddress {
                    name: "test".to_owned(),
                    author: "example".to_owned(),
                    registry: "registry.example.com".to_owned()
                },
                version: "1.2.3".to_owned(),
            }
        );
    }
}
