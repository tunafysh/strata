//! Terraform Plugin Protocol v5/v6 compatibility for Strata.
//!
//! The engine discovers providers from `.terraform/providers` and
//! `.strata/terraform-providers`. Additional roots can be supplied through
//! `STRATA_TERRAFORM_PROVIDER_DIRS`. Provider configuration can be supplied as
//! a JSON object keyed by source address or provider name in
//! `STRATA_TERRAFORM_PROVIDER_CONFIGS`.
//!
//! Terraform providers run as native child processes with the current user's
//! permissions and inherited environment; unlike WASM providers, they are not
//! sandboxed by Strata and should only be installed from trusted sources.

pub mod discovery;
pub mod instance;
pub mod protocol;
pub mod schema;
pub mod value;

use std::{collections::BTreeMap, path::PathBuf};

use anyhow::{Context, Result, bail};
use discovery::{TerraformProviderInstallation, discover_providers};
use instance::TerraformProvider;

pub use discovery::TerraformProviderInstallation as ProviderInstallation;
pub use instance::TerraformProvider as ProviderInstance;

pub struct TerraformAdapter {
    root: PathBuf,
    installations: Vec<TerraformProviderInstallation>,
    running: BTreeMap<String, TerraformProvider>,
}

impl TerraformAdapter {
    pub fn new() -> Self {
        Self::with_root(PathBuf::from(".terraform/providers"))
    }

    pub fn with_root(root: PathBuf) -> Self {
        Self {
            root,
            installations: Vec::new(),
            running: BTreeMap::new(),
        }
    }

    pub fn discover(&mut self) -> Result<&[TerraformProviderInstallation]> {
        self.installations = discover_providers(&self.root).with_context(|| {
            format!(
                "failed to discover Terraform providers in `{}`",
                self.root.display()
            )
        })?;
        Ok(&self.installations)
    }

    pub fn installations(&self) -> &[TerraformProviderInstallation] {
        &self.installations
    }

    pub async fn launch_provider(&mut self, provider: &str) -> Result<()> {
        if self.running.contains_key(provider) {
            return Ok(());
        }
        let matches = self
            .installations
            .iter()
            .filter(|installation| {
                installation.address.name == provider
                    || installation.address.to_string() == provider
            })
            .cloned()
            .collect::<Vec<_>>();
        let installation = match matches.as_slice() {
            [installation] => installation.clone(),
            [] => bail!("Terraform provider `{provider}` was not discovered"),
            _ => bail!(
                "Terraform provider selector `{provider}` matches multiple installed versions"
            ),
        };
        let key = installation.address.to_string().clone();
        let instance = TerraformProvider::launch(installation)
            .await
            .with_context(|| format!("failed to launch Terraform provider `{key}`"))?;
        self.running.insert(key, instance);
        Ok(())
    }

    pub async fn launch_all_providers(&mut self) -> Result<()> {
        let installations = self.installations.clone();
        let mut sources = BTreeMap::<String, usize>::new();
        for installation in &installations {
            *sources
                .entry(installation.address.to_string().clone())
                .or_default() += 1;
        }
        for installation in installations {
            if sources[&installation.address.to_string()] > 1 {
                bail!(
                    "multiple versions of Terraform provider `{}` are installed; select one version explicitly",
                    installation.address
                );
            }
            self.launch_provider(&installation.address.to_string())
                .await?;
        }
        Ok(())
    }

    pub async fn shutdown(&mut self) -> Result<()> {
        let mut errors = Vec::new();
        for (source, provider) in &mut self.running {
            if let Err(error) = provider.shutdown().await {
                errors.push(format!("{source}: {error:#}"));
            }
        }
        if !errors.is_empty() {
            bail!(
                "failed to shut down Terraform providers: {}",
                errors.join("; ")
            );
        }
        Ok(())
    }

    pub fn running_providers(&self) -> &BTreeMap<String, TerraformProvider> {
        &self.running
    }

    pub fn running_providers_mut(&mut self) -> &mut BTreeMap<String, TerraformProvider> {
        &mut self.running
    }
}

impl Default for TerraformAdapter {
    fn default() -> Self {
        Self::new()
    }
}
