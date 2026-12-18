use std::{
    fs,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::manifest::{Manifest, ProviderAddress};

/// Pinned reference to a specific provider version.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderReference {
    pub address: ProviderAddress,
    pub version: String,
}

/// Validated on-disk layout of an installed Strata WASM provider.
pub struct Provider {
    pub manifest: Manifest,
    pub wasm_path: PathBuf,
    pub data_dir: PathBuf,
    pub project_dir: PathBuf,
}

impl Provider {
    /// Loads and validates a WASM provider from `provider_dir`, creating its `data/` subdirectory if missing.
    pub fn from_dir(
        provider_dir: impl AsRef<Path>,
        project_dir: impl AsRef<Path>,
    ) -> Result<Provider> {
        let provider_dir = provider_dir.as_ref();

        let manifest_path = provider_dir.join("manifest.toml");
        let wasm_path = provider_dir.join("provider.wasm");
        let data_dir = provider_dir.join("data");
        let project_dir = project_dir.as_ref().to_path_buf();

        if !data_dir.exists() {
            fs::create_dir(&data_dir).with_context(|| {
                format!(
                    "failed to create provider data directory `{}`",
                    data_dir.display()
                )
            })?;
        } else if !data_dir.is_dir() {
            bail!("File data in provider directory is obstructing the data directory.");
        }

        if !manifest_path.is_file() {
            bail!("No manifest file included or it couldn't be found.");
        }

        if !wasm_path.is_file() {
            bail!("No wasm binary included or it couldn't be found.");
        }

        let manifest: Manifest = Manifest::from_file(&manifest_path)?;

        manifest.validate()?;

        let provider = Provider {
            manifest,
            wasm_path,
            data_dir,
            project_dir,
        };

        Ok(provider)
    }
}
