use anyhow::{ anyhow, Result };
use serde::{Deserialize, Serialize};
use tracing::warn;

use std::{ fs, path::PathBuf, process::Command };

mod protocol;

#[derive(Clone, Deserialize, Serialize)]
pub struct TerraformProvider {
    name: String,
    source: String,
    version: String,
    platform: String,
    executable: String
}

pub struct RunningProvider {
    pub provider: TerraformProvider,
    pub process: std::process::Child,
}


pub struct TerraformAdapter {
    root: PathBuf,
    providers: Vec<(TerraformProvider, PathBuf)>,
    running: Vec<RunningProvider>
}

impl TerraformAdapter {

    fn start_provider(
        &mut self,
        provider: &TerraformProvider,
        executable: &PathBuf,
    ) -> Result<()> {
        if self.running.iter().any(|p| p.provider.name == provider.name) {
            warn!("Provider {} is already running", provider.name);
            return Ok(());
        }
    
        let process = Command::new(executable)
            .env("TF_PLUGIN_MAGIC_COOKIE", "d602bf8f470bc67ca7faa0386276bbdd4330efaf76d1a219cb4d6991ca9872b2")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::inherit())
            .spawn()?;
    
        self.running.push(RunningProvider {
            provider: provider.clone(),
            process,
        });
    
        Ok(())
    }

    pub fn new() -> Self {
        Self::with_root(PathBuf::from(".strata").join("terraform-providers"))
    }

    pub fn with_root(root: PathBuf) -> Self {
        Self {
            root,
            providers: Vec::new(),
            running: Vec::new()
        }
    }

    pub fn discover(&mut self) -> Result<()>{

        let entries = fs::read_dir(&self.root)?;

        for entry in entries {
            let provider_dir = entry?.path();
            let manifest_path = provider_dir.join("manifest.toml");

            if !provider_dir.is_dir() {
                continue;
            }

            if !manifest_path.is_file() {
                warn!("No manifest file found. Please remove this provider or create a manifest.toml file in here if you want to use the provider.");
                continue;
            }

            let manifest: TerraformProvider = toml::from_str(&fs::read_to_string(manifest_path)?)?;

            let executable_path = provider_dir.join(&manifest.executable);

            if !executable_path.is_file() {
                warn!("No provider executable found. Please either redownload the provider or remove it ");
                continue;
            }

            self.providers.push((manifest, executable_path));
        }

        Ok(())
    } 

    pub fn launch_provider(&mut self, name: &str) -> Result<()> {
        let (provider, executable) = self.providers
            .iter()
            .find(|(provider, _)| provider.name == name)
            .map(|(provider, executable)| (provider.clone(), executable.clone()))
            .ok_or(anyhow!("Provider {name} not found"))?;

        self.start_provider(&provider, &executable)?;

        Ok(())
    }

    pub fn launch_all_providers(&mut self) -> Result<()> {
        let providers = self.providers.clone();
        for (provider, executable) in &providers {
            self.start_provider(provider, executable)?;
        }
        Ok(())
    }


}

impl Default for TerraformAdapter {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for TerraformAdapter {
    fn drop(&mut self) {
        for provider in &mut self.running {
            if let Err(error) = provider.process.kill() {
                warn!("Failed to kill provider process: {error}");
            }

            if let Err(error) = provider.process.wait() {
                warn!("Failed to wait for provider process: {error}");
            }
        }
    }
}