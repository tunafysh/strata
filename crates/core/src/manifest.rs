use std::{fs, path::Path, str::FromStr};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use toml::from_str;

use crate::provider::ProviderReference;

/// Host capabilities requested by a WebAssembly provider in `manifest.toml`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Capabilities {
    /// Grants read/write WASI access to `/data` (provider data) and `/project` (project root).
    pub filesystem: bool,
    /// Grants TCP, UDP, and DNS access through WASI.
    pub network: bool,
    /// Inherits the host process's environment variables into the provider WASI context.
    pub environment: bool,
    /// Allows invoking host executables through the `strata:process/process` WIT interface.
    pub process: bool,
}

impl Default for Capabilities {
    fn default() -> Self {
        Self {
            filesystem: true,
            network: true,
            environment: true,
            process: false,
        }
    }
}

/// Three-part provider identity formatted as `registry/author/name`.
#[derive(Debug, Default, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ProviderAddress {
    pub name: String,
    pub author: String,
    pub registry: String,
}

impl FromStr for ProviderAddress {
    type Err = anyhow::Error;

    /// Could i use a Vector here? yes. did i? no.
    fn from_str(value: &str) -> Result<Self> {
        let mut parts = value.split('/');

        let (Some(registry), Some(author), Some(name)) = (parts.next(), parts.next(), parts.next())
        else {
            bail!("Invalid provider address: {value}");
        };

        if parts.next().is_some() {
            bail!("Invalid provider address: {value}. You added too many slashes.");
        }

        Ok(Self {
            registry: registry.to_owned(),
            author: author.to_owned(),
            name: name.to_owned(),
        })
    }
}

impl std::fmt::Display for ProviderAddress {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}/{}/{}", self.registry, self.author, self.name)
    }
}

/// Sana alkış yok, anca finger snap. - manifest
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    pub address: ProviderAddress,
    pub version: String,
    pub api_version: String,
    pub description: Option<String>,
    pub capabilities: Capabilities,
}

impl Manifest {
    /// Reads and parses a TOML provider manifest from `path`.
    pub fn from_file(path: &Path) -> Result<Manifest> {
        let file = fs::read_to_string(path)
            .with_context(|| format!("failed to read provider manifest `{}`", path.display()))?;

        let manifest: Manifest = from_str(&file)
            .with_context(|| format!("failed to parse provider manifest `{}`", path.display()))?;
        Ok(manifest)
    }

    /// Rejects manifests with blank `name`, `version`, or `api_version` fields.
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

    /// Builds a [`ProviderReference`] from this manifest's address and version.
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
