use std::{
    cell::{Cell, RefCell},
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    sync::{Arc, RwLock},
};

use anyhow::{Result, anyhow};
use starlark::environment::{FrozenModule, Globals};

use strata_core::{
    resource::{DataSourceDefinition, ResourceDefinition},
    schema::ProviderSchema,
};

use super::{evaluation, globals::build_globals, structs::ValidationDiagnostic};

/// Evaluates `.strata` modules against installed provider schemas.
#[derive(Debug)]
pub struct StarlarkEngine {
    pub(super) globals: Globals,
    pub(super) root: PathBuf,
    pub(super) providers: BTreeMap<String, ProviderSchema>,

    pub(super) resources: RefCell<BTreeMap<String, ResourceDefinition>>,
    pub(super) data_sources: RefCell<BTreeMap<String, DataSourceDefinition>>,
    pub(super) known_data_sources: RefCell<BTreeSet<String>>,

    // Results are inputs to evaluation, so resetting declaration state must
    // not erase them.
    pub(super) data_source_results: RefCell<BTreeMap<String, serde_json::Value>>,
    pub(super) resource_results: RefCell<BTreeMap<String, serde_json::Value>>,

    pub(super) collect_only: Cell<bool>,
    pub(super) provider_configs: RefCell<BTreeMap<String, serde_json::Value>>,
    pub(super) generated_files: RefCell<BTreeMap<PathBuf, String>>,

    pub(super) declared_resources: Arc<RwLock<BTreeSet<String>>>,
    pub(super) declared_data_sources: Arc<RwLock<BTreeSet<String>>>,
}

impl StarlarkEngine {
    /// Creates an engine rooted at `.` with no provider schemas.
    pub fn new() -> Self {
        Self::with_root(".")
    }

    /// Creates an engine rooted at `root` with no provider schemas.
    pub fn with_root(root: impl Into<PathBuf>) -> Self {
        Self::with_root_and_providers(root, BTreeMap::new())
    }

    /// Creates an engine rooted at `.` with preloaded provider schemas.
    pub fn with_providers(providers: BTreeMap<String, ProviderSchema>) -> Self {
        Self::with_root_and_providers(".", providers)
    }

    /// Creates an engine rooted at `root` and registers built-in Starlark globals.
    pub fn with_root_and_providers(
        root: impl Into<PathBuf>,
        providers: BTreeMap<String, ProviderSchema>,
    ) -> Self {
        let root = root.into();

        tracing::debug!(
            root = %root.display(),
            providers = providers.len(),
            "Initialized Starlark engine"
        );

        Self {
            globals: build_globals(),
            root,
            providers,
            resources: RefCell::new(BTreeMap::new()),
            data_sources: RefCell::new(BTreeMap::new()),
            known_data_sources: RefCell::new(BTreeSet::new()),
            data_source_results: RefCell::new(BTreeMap::new()),
            resource_results: RefCell::new(BTreeMap::new()),
            collect_only: Cell::new(false),
            provider_configs: RefCell::new(BTreeMap::new()),
            generated_files: RefCell::new(BTreeMap::new()),
            declared_resources: Arc::new(RwLock::new(BTreeSet::new())),
            declared_data_sources: Arc::new(RwLock::new(BTreeSet::new())),
        }
    }

    /// Replaces the resource results made available to Starlark evaluation.
    pub fn set_resource_results(&self, results: BTreeMap<String, serde_json::Value>) {
        let count = results.len();
        *self.resource_results.borrow_mut() = results;

        tracing::debug!(results = count, "Updated resource results");
    }

    /// Returns a snapshot of resources registered by the most recent evaluation.
    pub fn resource_definitions(&self) -> Vec<ResourceDefinition> {
        self.resources.borrow().values().cloned().collect()
    }

    /// Returns a snapshot of data sources registered by the most recent evaluation.
    pub fn data_source_definitions(&self) -> Vec<DataSourceDefinition> {
        self.data_sources.borrow().values().cloned().collect()
    }

    /// Replaces the data-source results made available to Starlark evaluation.
    pub fn set_data_source_results(&self, results: BTreeMap<String, serde_json::Value>) {
        let count = results.len();
        *self.data_source_results.borrow_mut() = results;

        tracing::debug!(results = count, "Updated data-source results");
    }

    /// Returns the provider configurations declared by the most recent evaluation.
    pub fn provider_configurations(&self) -> BTreeMap<String, serde_json::Value> {
        self.provider_configs.borrow().clone()
    }

    /// Parses and evaluates `main.strata` under the project root.
    pub fn parse(&self) -> Result<FrozenModule> {
        self.parse_file("main.strata")
    }

    /// Parses and evaluates `path` relative to the project root.
    pub fn parse_file(&self, path: impl AsRef<Path>) -> Result<FrozenModule> {
        evaluation::parse_file(self, path.as_ref())
    }

    /// Collects data-source declarations without requiring resolved results.
    ///
    /// Resources are deliberately not registered during this pass.
    #[tracing::instrument(level = "debug", skip(self))]
    pub fn collect_data_sources(&self) -> Result<()> {
        let previous = self.collect_only.replace(true);

        // Always restore the previous mode, including when parsing fails.
        let result = self.parse();
        self.collect_only.set(previous);

        match &result {
            Ok(_) => tracing::debug!(
                data_sources = self.data_sources.borrow().len(),
                "Completed data-source collection"
            ),
            Err(error) => tracing::warn!(
                error = %error,
                "Data-source collection failed"
            ),
        }

        result.map(|_| ())
    }

    /// Evaluates `path` and returns diagnostics instead of stopping at the first error.
    pub fn analyze_file(
        &self,
        path: impl AsRef<Path>,
        source: Option<&str>,
    ) -> Vec<ValidationDiagnostic> {
        let path = path.as_ref();

        let overrides = source
            .map(|source| vec![(path.to_path_buf(), source.to_owned())])
            .unwrap_or_default();

        self.analyze_file_with_sources(path, &overrides)
    }

    /// Evaluates a file and its `load()` dependencies using in-memory source overrides.
    pub fn analyze_file_with_sources(
        &self,
        path: impl AsRef<Path>,
        sources: &[(PathBuf, String)],
    ) -> Vec<ValidationDiagnostic> {
        evaluation::analyze_file_with_sources(self, path.as_ref(), sources)
    }

    /// Clears declarations and generated files from the previous evaluation.
    ///
    /// Externally supplied resource and data-source results are intentionally
    /// retained because they are inputs to the next evaluation.
    pub(super) fn reset_state(&self) -> Result<()> {
        // Acquire all fallible borrows before mutating state, so a borrow
        // conflict cannot leave the engine half-reset.
        let mut resources = self.resources.try_borrow_mut()?;
        let mut data_sources = self.data_sources.try_borrow_mut()?;
        let mut known_data_sources = self.known_data_sources.try_borrow_mut()?;
        let mut provider_configs = self.provider_configs.try_borrow_mut()?;
        let mut generated_files = self.generated_files.try_borrow_mut()?;

        let mut declared_resources = self
            .declared_resources
            .write()
            .map_err(|_| anyhow!("Declared resource registry is poisoned."))?;

        let mut declared_data_sources = self
            .declared_data_sources
            .write()
            .map_err(|_| anyhow!("Declared data source registry is poisoned."))?;

        let previous_resources = resources.len();
        let previous_data_sources = data_sources.len();
        let previous_providers = provider_configs.len();
        let previous_files = generated_files.len();

        resources.clear();
        data_sources.clear();
        known_data_sources.clear();
        provider_configs.clear();
        generated_files.clear();
        declared_resources.clear();
        declared_data_sources.clear();

        tracing::debug!(
            previous_resources,
            previous_data_sources,
            previous_providers,
            previous_generated_files = previous_files,
            "Reset Starlark evaluation state"
        );

        Ok(())
    }
}

impl Default for StarlarkEngine {
    fn default() -> Self {
        Self::new()
    }
}
