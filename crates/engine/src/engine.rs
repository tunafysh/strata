use anyhow::Result;
use std::{collections::BTreeMap, fs, path::Path};
use strata_core::schema::ProviderSchema;
use thiserror::Error;
use tracing::instrument;

#[derive(Debug)]
pub struct Engine {
    providers: BTreeMap<String, ProviderSchema>,
}

impl Engine {
    pub fn new() -> Self {
        Self {
            providers: BTreeMap::new(),
        }
    }

    #[instrument(name = "Project Initialization", err)]
    pub fn init(&self) -> Result<(), EngineError> {
        tracing::info!("Initializing Strata Project");

        if Path::new(".strata").exists() {
            return Err(EngineError::AlreadyInitialized);
        }

        tracing::debug!("Creating project directories");

        fs::create_dir_all(".strata/providers")?;

        let state = Path::new(".strata").join("state.json");
        let config = Path::new("strata.star");

        if !state.exists() {
            fs::write(state, "{\n\t\"version\": 1\n}")?;
        }

        if !config.exists() {
            fs::write(config, "")?;
        }

        tracing::info!("Project initialized");

        Ok(())
    }

    pub fn plan(&self) {}
}

#[derive(Debug, Error)]
pub enum EngineError {
    #[error("Project already initialized.")]
    AlreadyInitialized,

    #[error("Failed to access project files: {0}")]
    Io(#[from] std::io::Error),
}
