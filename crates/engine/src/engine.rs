use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs,
    future::Future,
    path::{Path, PathBuf},
    pin::Pin,
};
use strata_config::{DiagnosticSeverity, SourceRange, StarlarkEngine, ValidationDiagnostic};
use strata_core::{
    config::StrataConfiguration,
    resource::{
        OperationInput, OperationOutput, ResourceDefinition, ResourceOperation, ResourceState,
        ResourceType,
    },
    schema::ProviderSchema,
};
use strata_planner::{Plan, PlannedResourceChange, Planner, PlannerOperations};
use strata_provider_runtime::{ProviderInstance, ProviderRuntime};
use strata_provider_terraform::ProviderInstance as TerraformProviderInstance;
use thiserror::Error;
use tracing::instrument;

use crate::providers::{
    InstalledProvider, ProviderInfo, detect_providers, list_providers,
    provider_for_data_source_type, provider_for_type, provider_schemas_for_configuration,
};

/// Orchestrates configuration parsing, provider discovery/execution, planning, and state persistence for a Strata project.
pub struct Engine {
    config_engine: StarlarkEngine,
    project_root: PathBuf,
    providers: Option<BTreeMap<String, InstalledProvider>>,
    // Kept alive for the lifetime of instantiated WASM `ProviderInstance`s whose Store references this engine.
    _provider_runtime: Option<ProviderRuntime>,
    discover_providers: bool,
}

/// Progress update emitted after each resource operation succeeds during apply or destroy.
#[derive(Debug, Clone)]
pub struct ApplyProgress {
    pub marker: &'static str,
    pub action: &'static str,
    pub resource_id: strata_core::resource::ResourceId,
    pub resource_type: ResourceType,
}

/// Counts of resources created, updated, and deleted during [`Engine::apply`].
#[derive(Debug, Default, PartialEq, Eq)]
pub struct ApplySummary {
    pub created: usize,
    pub updated: usize,
    pub deleted: usize,
}

pub trait ProviderOperations: Send {
    fn execute<'a>(
        &'a mut self,
        operation: ResourceOperation,
        input: OperationInput,
    ) -> Pin<Box<dyn Future<Output = Result<OperationOutput>> + Send + 'a>>;

    fn configure<'a>(
        &'a mut self,
        config: serde_json::Value,
    ) -> Pin<Box<dyn Future<Output = Result<()>> + Send + 'a>>;

    fn read_data_source<'a>(
        &'a mut self,
        definition: ResourceDefinition,
    ) -> Pin<Box<dyn Future<Output = Result<ResourceState>> + Send + 'a>> {
        Box::pin(async move {
            bail!(
                "provider does not support data sources ({})",
                definition.resource_type.0
            )
        })
    }

    fn requires_replacement<'a>(
        &'a mut self,
        current: ResourceState,
        desired: ResourceDefinition,
    ) -> Pin<Box<dyn Future<Output = Result<bool>> + Send + 'a>> {
        let _ = (current, desired);
        Box::pin(async { Ok(false) })
    }

    fn shutdown(&mut self) -> Pin<Box<dyn Future<Output = Result<()>> + Send + '_>> {
        Box::pin(async { Ok(()) })
    }
}

struct ExecutionPlan {
    changes: Vec<ExecutionChange>,
}

struct ExecutionChange {
    change: PlannedResourceChange,
    provider: Option<String>,
    input: Option<OperationInput>,
}

impl ProviderOperations for ProviderInstance {
    fn read_data_source<'a>(
        &'a mut self,
        definition: ResourceDefinition,
    ) -> Pin<Box<dyn Future<Output = Result<ResourceState>> + Send + 'a>> {
        Box::pin(async move { ProviderInstance::read_data_source(self, definition).await })
    }
    fn execute<'a>(
        &'a mut self,
        operation: ResourceOperation,
        input: OperationInput,
    ) -> Pin<Box<dyn Future<Output = Result<OperationOutput>> + Send + 'a>> {
        Box::pin(async move { ProviderInstance::execute(self, operation, input).await })
    }

    fn configure<'a>(
        &'a mut self,
        config: serde_json::Value,
    ) -> Pin<Box<dyn Future<Output = Result<()>> + Send + 'a>> {
        Box::pin(async move { self.configure(&serde_json::to_string(&config)?).await })
    }
}

impl ProviderOperations for TerraformProviderInstance {
    fn read_data_source<'a>(
        &'a mut self,
        definition: ResourceDefinition,
    ) -> Pin<Box<dyn Future<Output = Result<ResourceState>> + Send + 'a>> {
        Box::pin(async move {
            let result = TerraformProviderInstance::read_data_source(self, &definition).await;
            for diagnostic in self.take_diagnostics() {
                tracing::warn!(provider = %self.installation().address, diagnostic = %diagnostic, "Terraform provider warning");
            }
            result
        })
    }
    fn execute<'a>(
        &'a mut self,
        operation: ResourceOperation,
        input: OperationInput,
    ) -> Pin<Box<dyn Future<Output = Result<OperationOutput>> + Send + 'a>> {
        Box::pin(async move {
            let sensitive_values = sensitive_values_from_input(&input);
            let result = TerraformProviderInstance::execute(self, operation, input).await;
            for diagnostic in self.take_diagnostics() {
                let diagnostic = redact_sensitive_values(&diagnostic, &sensitive_values);
                tracing::warn!(
                    provider = %&self.installation().address,
                    diagnostic = %diagnostic,
                    "Terraform provider warning"
                );
            }
            result
        })
    }

    fn configure<'a>(
        &'a mut self,
        config: serde_json::Value,
    ) -> Pin<Box<dyn Future<Output = Result<()>> + Send + 'a>> {
        Box::pin(async move { self.configure_async(&config).await })
    }

    fn requires_replacement<'a>(
        &'a mut self,
        current: ResourceState,
        desired: ResourceDefinition,
    ) -> Pin<Box<dyn Future<Output = Result<bool>> + Send + 'a>> {
        Box::pin(async move {
            let sensitive_values = sensitive_values_from_input(&OperationInput::Update {
                current: current.clone(),
                desired: desired.clone(),
            });
            let result =
                TerraformProviderInstance::requires_replacement(self, &current, &desired).await;
            for diagnostic in self.take_diagnostics() {
                let diagnostic = redact_sensitive_values(&diagnostic, &sensitive_values);
                tracing::warn!(
                    provider = %&self.installation().address,
                    diagnostic = %diagnostic,
                    "Terraform provider warning"
                );
            }
            result
        })
    }

    fn shutdown(&mut self) -> Pin<Box<dyn Future<Output = Result<()>> + Send + '_>> {
        Box::pin(TerraformProviderInstance::shutdown(self))
    }
}

impl std::fmt::Debug for Engine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Engine")
            .field("config_engine", &self.config_engine)
            .field("project_root", &self.project_root)
            .field(
                "provider_names",
                &self
                    .providers
                    .as_ref()
                    .map(|providers| providers.keys().collect::<Vec<_>>()),
            )
            .field("discover_providers", &self.discover_providers)
            .finish()
    }
}

impl Engine {
    /// Creates an engine rooted at the current working directory.
    pub fn new() -> Result<Self> {
        Self::from_project_root(".")
    }

    /// Creates an engine rooted at `root`, deferring provider loading until configuration or execution runs.
    pub fn from_project_root(root: impl AsRef<Path>) -> Result<Self> {
        let root = fs::canonicalize(root.as_ref()).context("failed to resolve project root")?;

        Ok(Self {
            config_engine: StarlarkEngine::with_root(root.clone()),
            project_root: root,
            providers: None,
            _provider_runtime: None,
            discover_providers: true,
        })
    }

    /// Builds an engine with schemas only; planning uses the persisted state without live reads.
    pub fn with_providers(providers: BTreeMap<String, ProviderSchema>) -> Self {
        Self {
            config_engine: StarlarkEngine::with_providers(providers),
            project_root: PathBuf::from("."),
            providers: None,
            _provider_runtime: None,
            discover_providers: false,
        }
    }

    /// Initializes `.strata/` directories, default `config.toml`, empty `state.json`, and `main.strata` under `project_root`.
    #[instrument(name = "Project Initialization", err)]
    pub fn init(&self) -> Result<(), EngineError> {
        tracing::info!("Initializing Strata Project");

        let strata_dir = self.project_root.join(".strata");
        if strata_dir.exists() {
            return Err(EngineError::AlreadyInitialized);
        }

        tracing::debug!("Creating project directories");

        fs::create_dir_all(&strata_dir)?;
        fs::create_dir_all(strata_dir.join("providers"))?;
        fs::create_dir_all(strata_dir.join("terraform-providers"))?;

        let state = strata_dir.join("state.json");
        let main = self.project_root.join("main.strata");
        let config = strata_dir.join("config.toml");

        if !state.exists() {
            fs::write(state, "{\n\t\"version\": 1\n}")?;
        }

        if !config.exists() {
            fs::write(
                config,
                toml::to_string_pretty(&StrataConfiguration::default())?,
            )?;
        }

        if !main.exists() {
            fs::write(main, "")?;
        }

        tracing::info!("Project initialized");

        Ok(())
    }

    /// Lists installed WASM and Terraform providers without instantiating or launching them.
    pub fn providers(&self) -> Result<Vec<ProviderInfo>> {
        list_providers(&self.project_root)
    }

    /// Loads providers (if enabled) and evaluates `main.strata` into resource definitions.
    #[tracing::instrument(level = "debug", skip(self))]
    pub async fn parse_configuration(&mut self) -> Result<Vec<ResourceDefinition>> {
        self.load_providers().await?;
        self.config_engine.collect_data_sources()?;

        let configurations = self.config_engine.provider_configurations();

        if let Some(providers) = &mut self.providers {
            for (name, provider) in providers {
                if let Some(instance) = &mut provider.instance {
                    let config = configurations
                        .get(name)
                        .cloned()
                        .unwrap_or_else(|| serde_json::json!({}));

                    instance
                        .configure(config)
                        .await
                        .with_context(|| format!("failed to configure provider `{name}`"))?;
                }
            }
        }

        let data_sources = self.config_engine.data_source_definitions();
        let mut resolved = BTreeMap::new();
        let mut pending = data_sources;
        while !pending.is_empty() {
            let ready = pending.iter().position(|source| {
                source
                    .depends_on
                    .iter()
                    .all(|dep| resolved.contains_key(&dep.0))
            });
            let Some(index) = ready else {
                bail!("data source dependency cycle or missing dependency detected");
            };
            let source = pending.remove(index);
            let provider_name = provider_for_data_source_type(
                self.providers
                    .as_ref()
                    .ok_or_else(|| anyhow::anyhow!("providers were not loaded"))?,
                &source.resource_type,
            )?;
            let state = self
                .run_provider_task(&provider_name, "data source read", move |instance| {
                    instance.read_data_source(source)
                })
                .await?;
            resolved.insert(state.address.0, serde_json::Value::Object(state.attributes));
            self.config_engine.set_data_source_results(resolved.clone());
            if !pending.is_empty() {
                self.config_engine.collect_data_sources()?;
                pending = self
                    .config_engine
                    .data_source_definitions()
                    .into_iter()
                    .filter(|definition| !resolved.contains_key(&definition.address.0))
                    .collect();
            }
        }
        self.config_engine.set_data_source_results(resolved);
        // Re-evaluate with provider results so data[type][name] expressions in resource configs
        // are converted to their final JSON values. This is the same Starlark execution path.
        self.config_engine.parse()?;
        let definitions = self.config_engine.resource_definitions();
        tracing::debug!(resources = definitions.len(), "Parsed configuration");
        Ok(definitions)
    }

    /// Validates project configuration, failing if any diagnostic has `Error` severity.
    #[tracing::instrument(level = "debug", skip(self))]
    pub async fn validate(&mut self) -> Result<()> {
        let diagnostics = self.analyze_configuration(&[]).await;
        let errors = diagnostics
            .iter()
            .filter(|diagnostic| diagnostic.severity == DiagnosticSeverity::Error)
            .count();
        if errors > 0 {
            tracing::warn!(errors, "Configuration validation failed");
            bail!("configuration validation reported {errors} errors");
        }
        tracing::info!("Configuration validation succeeded");
        Ok(())
    }

    /// Loads providers, analyzes `main.strata` with optional unsaved `sources` overlays, and shuts providers down.
    #[tracing::instrument(
        level = "debug",
        skip(self, sources),
        fields(overlay_count = sources.len())
    )]
    pub async fn analyze_configuration(
        &mut self,
        sources: &[(PathBuf, String)],
    ) -> Vec<ValidationDiagnostic> {
        if let Err(error) = self.load_providers().await {
            return vec![ValidationDiagnostic {
                file: PathBuf::from("main.strata"),
                range: SourceRange::default(),
                severity: DiagnosticSeverity::Error,
                message: format!("Provider configuration error: {error:#}"),
            }];
        }
        let diagnostics = self
            .config_engine
            .analyze_file_with_sources("main.strata", sources);
        let mut diagnostics = diagnostics;
        if let Err(error) = self.shutdown_providers().await {
            diagnostics.push(ValidationDiagnostic {
                file: PathBuf::from("main.strata"),
                range: SourceRange::default(),
                severity: DiagnosticSeverity::Error,
                message: format!("Failed to shut down providers after validation: {error:#}"),
            });
        }
        diagnostics
    }

    #[tracing::instrument(level = "debug", skip(self))]
    async fn load_providers(&mut self) -> Result<()> {
        if self.discover_providers && self.providers.is_none() {
            let (provider_runtime, providers) = detect_providers(&self.project_root).await?;
            tracing::info!(
                provider_count = providers.len(),
                "Loaded installed providers"
            );
            let provider_schemas = providers
                .iter()
                .map(|(name, provider)| (name.clone(), provider.schema.clone()))
                .collect();
            let provider_schemas = provider_schemas_for_configuration(provider_schemas);

            self.config_engine = StarlarkEngine::with_root_and_providers(
                self.project_root.clone(),
                provider_schemas,
            );
            self.providers = Some(providers);
            self._provider_runtime = provider_runtime;
        }

        Ok(())
    }

    /// Computes an execution [`Plan`] by comparing parsed configuration against `.strata/state.json`
    /// and querying providers for replacement requirements on updates.
    #[tracing::instrument(level = "debug", skip(self))]
    pub async fn plan(&mut self) -> Result<Plan> {
        let (_, _, plan) = self.planning_inputs().await?;
        Ok(plan)
    }

    /// Plans and applies infrastructure changes, persisting state after each completed operation.
    pub async fn apply(&mut self) -> Result<ApplySummary> {
        self.apply_with_progress(|_| {}).await
    }

    /// Plans and applies infrastructure changes, invoking `on_success` after each resource change.
    pub async fn apply_with_progress(
        &mut self,
        on_success: impl FnMut(&ApplyProgress),
    ) -> Result<ApplySummary> {
        self.apply_with_progress_and_status(on_success, |_| {})
            .await
    }

    /// Plans and applies infrastructure changes with status stage updates and per-resource callbacks.
    ///
    /// Replacements destroy the prior resource first, persist its removal, then create the replacement;
    /// if creation fails, it attempts to restore the prior resource and reports whether restoration succeeded.
    #[tracing::instrument(level = "info", skip(self, on_success, on_status))]
    pub async fn apply_with_progress_and_status(
        &mut self,
        mut on_success: impl FnMut(&ApplyProgress),
        mut on_status: impl FnMut(&'static str),
    ) -> Result<ApplySummary> {
        on_status("Planning...");
        let (desired, mut resources, plan) = self.planning_inputs().await?;
        let plan = self.execution_plan(&desired, &resources, plan)?;
        on_status("Applying...");
        let mut summary = ApplySummary::default();
        let state_path = self.project_root.join(".strata/state.json");

        for planned in plan.changes {
            let change = &planned.change;
            if change.operation == PlannerOperations::NoOp {
                let Some(definition) = desired
                    .iter()
                    .find(|definition| definition.address == change.resource_id)
                else {
                    continue;
                };
                if let Some(state) = resources
                    .iter_mut()
                    .find(|state| state.address == change.resource_id)
                    && (state.sensitive_attributes != definition.sensitive_attributes
                        || state.depends_on != definition.depends_on)
                {
                    state.sensitive_attributes = definition.sensitive_attributes.clone();
                    state.depends_on = definition.depends_on.clone();
                    persist_state(&state_path, &resources).with_context(|| {
                        format!(
                            "failed to persist sensitivity metadata for resource `{}`",
                            change.resource_id.0
                        )
                    })?;
                }
                continue;
            }

            if change.operation == PlannerOperations::Replace {
                let provider_name = planned
                    .provider
                    .as_deref()
                    .ok_or_else(|| anyhow::anyhow!("planned replacement has no provider"))?;
                let input = planned
                    .input
                    .ok_or_else(|| anyhow::anyhow!("planned replacement has no provider input"))?;
                let OperationInput::Update { current, desired } = input else {
                    bail!(
                        "planned replacement for `{}` is not an update",
                        change.resource_id.0
                    );
                };
                let restore_definition = ResourceDefinition {
                    address: current.address.clone(),
                    resource_type: current.resource_type.clone(),
                    attributes: current.attributes.clone(),
                    depends_on: current.depends_on.clone(),
                    sensitive_attributes: current.sensitive_attributes.clone(),
                };
                let delete_input = OperationInput::Delete { state: current };
                let sensitive_values = sensitive_values_from_input(&delete_input);
                let delete_output = self
                    .execute_provider(
                        provider_name,
                        ResourceOperation::Delete,
                        delete_input,
                    )
                    .await
                    .map_err(|error| {
                        let error =
                            redact_sensitive_values(&format!("{error:#}"), &sensitive_values);
                        anyhow::Error::msg(error).context(format!(
                            "failed to destroy existing resource `{}` for replacement using provider `{provider_name}`",
                            change.resource_id.0
                        ))
                    })?;
                if delete_output != OperationOutput::Delete {
                    bail!(
                        "provider `{provider_name}` returned an unexpected output while destroying `{}` for replacement",
                        change.resource_id.0
                    );
                }
                let state_index = resources
                    .iter()
                    .position(|state| state.address == change.resource_id)
                    .ok_or_else(|| {
                        anyhow::anyhow!(
                            "replaced resource `{}` disappeared from state",
                            change.resource_id.0
                        )
                    })?;
                resources.remove(state_index);
                persist_state(&state_path, &resources).with_context(|| {
                    format!(
                        "failed to persist state after destroying `{}` for replacement",
                        change.resource_id.0
                    )
                })?;
                summary.deleted += 1;
                on_success(&ApplyProgress {
                    marker: "-",
                    action: "destroyed for replacement",
                    resource_id: change.resource_id.clone(),
                    resource_type: change.resource_type.clone(),
                });

                let create_input = OperationInput::Create {
                    definition: desired.clone(),
                };
                let sensitive_values = sensitive_values_from_input(&create_input);
                let create_result = self
                    .execute_provider(provider_name, ResourceOperation::Create, create_input)
                    .await;
                let create_output = match create_result {
                    Ok(output) => output,
                    Err(error) => {
                        let error =
                            redact_sensitive_values(&format!("{error:#}"), &sensitive_values);
                        tracing::warn!(
                            resource_id = %change.resource_id.0,
                            provider = provider_name,
                            error = %error,
                            "Replacement create failed; attempting to restore prior resource"
                        );
                        let restore_sensitive_attributes =
                            restore_definition.sensitive_attributes.clone();
                        let restore_dependencies = restore_definition.depends_on.clone();
                        let restore_input = OperationInput::Create {
                            definition: restore_definition,
                        };
                        let restore_sensitive_values = sensitive_values_from_input(&restore_input);
                        let restore_result = self
                            .execute_provider(
                                provider_name,
                                ResourceOperation::Create,
                                restore_input,
                            )
                            .await;
                        match restore_result {
                            Ok(OperationOutput::Create(mut restored_state)) => {
                                if let Err(restore_error) =
                                    validate_operation_state(&restored_state, change)
                                {
                                    tracing::error!(
                                        resource_id = %change.resource_id.0,
                                        provider = provider_name,
                                        "Restored resource returned invalid state after replacement failure"
                                    );
                                    bail!(
                                        "failed to create replacement for resource `{}` using provider `{provider_name}`: {error}; restoring the prior resource returned invalid state: {restore_error}; the state records its absence",
                                        change.resource_id.0
                                    );
                                }
                                restored_state.sensitive_attributes = restore_sensitive_attributes;
                                restored_state.depends_on = restore_dependencies;
                                resources.push(restored_state);
                                persist_state(&state_path, &resources).with_context(|| {
                                    format!(
                                        "failed to persist state while restoring resource `{}` after replacement creation failed",
                                        change.resource_id.0
                                    )
                                })?;
                                tracing::info!(
                                    resource_id = %change.resource_id.0,
                                    provider = provider_name,
                                    "Restored prior resource after replacement creation failure"
                                );
                                bail!(
                                    "failed to create replacement for resource `{}` using provider `{provider_name}`: {error}; the prior resource was restored",
                                    change.resource_id.0
                                );
                            }
                            Ok(_) => bail!(
                                "failed to create replacement for resource `{}` using provider `{provider_name}`: {error}; restoring the prior resource returned an unexpected output, and the state records its absence",
                                change.resource_id.0
                            ),
                            Err(restore_error) => {
                                let restore_error = redact_sensitive_values(
                                    &format!("{restore_error:#}"),
                                    &restore_sensitive_values,
                                );
                                tracing::error!(
                                    resource_id = %change.resource_id.0,
                                    provider = provider_name,
                                    error = %restore_error,
                                    "Failed to restore prior resource after replacement failure"
                                );
                                bail!(
                                    "failed to create replacement for resource `{}` using provider `{provider_name}`: {error}; restoring the prior resource also failed: {restore_error}; the state records its absence",
                                    change.resource_id.0
                                );
                            }
                        }
                    }
                };
                let OperationOutput::Create(mut new_state) = create_output else {
                    bail!(
                        "provider `{provider_name}` returned an unexpected output while creating replacement for `{}`",
                        change.resource_id.0
                    );
                };
                validate_operation_state(&new_state, change)?;
                new_state.sensitive_attributes = desired.sensitive_attributes.clone();
                new_state.depends_on = desired.depends_on.clone();
                resources.push(new_state);
                persist_state(&state_path, &resources).with_context(|| {
                    format!(
                        "failed to persist state after creating replacement for `{}`",
                        change.resource_id.0
                    )
                })?;
                summary.created += 1;
                on_success(&ApplyProgress {
                    marker: "+",
                    action: "recreated",
                    resource_id: change.resource_id.clone(),
                    resource_type: change.resource_type.clone(),
                });
                continue;
            }

            let operation = match change.operation {
                PlannerOperations::Create => ResourceOperation::Create,
                PlannerOperations::Update => ResourceOperation::Update,
                PlannerOperations::Delete => ResourceOperation::Delete,
                PlannerOperations::Replace => unreachable!("replacements are handled above"),
                PlannerOperations::NoOp => unreachable!("no-op changes were skipped"),
            };
            let provider_name = planned
                .provider
                .as_deref()
                .ok_or_else(|| anyhow::anyhow!("planned operation has no provider"))?;
            let input = planned
                .input
                .ok_or_else(|| anyhow::anyhow!("planned operation has no provider input"))?;
            let sensitive_values = sensitive_values_from_input(&input);
            let (desired_sensitive_attributes, desired_depends_on) = match &input {
                OperationInput::Create { definition } => (
                    Some(definition.sensitive_attributes.clone()),
                    definition.depends_on.clone(),
                ),
                OperationInput::Update { desired, .. } => (
                    Some(desired.sensitive_attributes.clone()),
                    desired.depends_on.clone(),
                ),
                OperationInput::Delete { .. } | OperationInput::Read { .. } => (None, Vec::new()),
            };

            let output = self
                .execute_provider(provider_name, operation, input)
                .await
                .map_err(|error| {
                    let error = redact_sensitive_values(&format!("{error:#}"), &sensitive_values);
                    anyhow::Error::msg(error).context(format!(
                        "failed to execute {operation:?} for resource `{}` using provider `{provider_name}`",
                        change.resource_id.0
                    ))
                })?;

            match (operation, output) {
                (ResourceOperation::Create, OperationOutput::Create(mut state)) => {
                    validate_operation_state(&state, change)?;
                    state.sensitive_attributes = desired_sensitive_attributes.unwrap_or_default();
                    state.depends_on = desired_depends_on;
                    resources.push(state);
                    summary.created += 1;
                }
                (ResourceOperation::Update, OperationOutput::Update(mut state)) => {
                    validate_operation_state(&state, change)?;
                    state.sensitive_attributes = desired_sensitive_attributes.unwrap_or_default();
                    state.depends_on = desired_depends_on;
                    let state_index = resources
                        .iter()
                        .position(|state| state.address == change.resource_id)
                        .ok_or_else(|| {
                            anyhow::anyhow!(
                                "updated resource `{}` disappeared from state",
                                change.resource_id.0
                            )
                        })?;
                    resources[state_index] = state;
                    summary.updated += 1;
                }
                (ResourceOperation::Delete, OperationOutput::Delete) => {
                    let state_index = resources
                        .iter()
                        .position(|state| state.address == change.resource_id)
                        .ok_or_else(|| {
                            anyhow::anyhow!(
                                "deleted resource `{}` disappeared from state",
                                change.resource_id.0
                            )
                        })?;
                    resources.remove(state_index);
                    summary.deleted += 1;
                }
                (_, _) => {
                    bail!(
                        "provider `{provider_name}` returned an unexpected output for {operation:?} of resource `{}`",
                        change.resource_id.0
                    );
                }
            }

            persist_state(&state_path, &resources).with_context(|| {
                format!(
                    "failed to persist state after {operation:?} for resource `{}`",
                    change.resource_id.0
                )
            })?;
            let (marker, action) = match operation {
                ResourceOperation::Create => ("+", "created"),
                ResourceOperation::Update => ("~", "updated"),
                ResourceOperation::Delete => ("-", "deleted"),
                ResourceOperation::Read => unreachable!("read is not a planned apply operation"),
            };
            on_success(&ApplyProgress {
                marker,
                action,
                resource_id: change.resource_id.clone(),
                resource_type: change.resource_type.clone(),
            });
        }

        tracing::info!(
            created = summary.created,
            updated = summary.updated,
            deleted = summary.deleted,
            "Apply completed"
        );
        Ok(summary)
    }

    /// Destroys all resources tracked in `.strata/state.json` in reverse dependency order.
    pub async fn destroy(&mut self) -> Result<usize> {
        self.destroy_with_progress(|_| {}).await
    }

    /// Destroys all tracked resources, invoking `on_success` after each deletion.
    pub async fn destroy_with_progress(
        &mut self,
        on_success: impl FnMut(&ApplyProgress),
    ) -> Result<usize> {
        self.destroy_with_progress_and_status(on_success, |_| {})
            .await
    }

    /// Destroys all tracked resources in reverse dependency order, skipping resources whose dependents failed to delete.
    #[tracing::instrument(level = "info", skip(self, on_success, on_status))]
    pub async fn destroy_with_progress_and_status(
        &mut self,
        mut on_success: impl FnMut(&ApplyProgress),
        mut on_status: impl FnMut(&'static str),
    ) -> Result<usize> {
        on_status("Planning...");
        let state_path = self.project_root.join(".strata/state.json");
        let mut resources = self.load_state()?;
        validate_state(&resources, &[])?;
        if resources.is_empty() {
            return Ok(0);
        }

        self.load_providers().await?;
        let plan = Planner.plan(&[], &resources);
        let destruction_order = dependency_order(
            resources
                .iter()
                .map(|state| (&state.address, state.depends_on.as_slice())),
        )?;
        let order_index = destruction_order
            .iter()
            .enumerate()
            .map(|(index, id)| (id.0.as_str(), index))
            .collect::<BTreeMap<_, _>>();
        let mut changes = plan.changes;
        changes.sort_by_key(|change| {
            order_index
                .get(change.resource_id.0.as_str())
                .copied()
                .unwrap_or(usize::MAX)
        });
        on_status("Destroying...");
        let mut deleted = 0;
        let mut failures = Vec::new();

        for change in changes {
            if let Some(dependent) = resources.iter().find(|state| {
                state
                    .depends_on
                    .iter()
                    .any(|dependency| dependency == &change.resource_id)
            }) {
                failures.push(format!(
                    "{}: not destroyed because dependent resource {} remains managed",
                    change.resource_id.0, dependent.address.0
                ));
                continue;
            }
            let provider_name = match self
                .providers
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("providers were not loaded to destroy resources"))
                .and_then(|providers| provider_for_type(providers, &change.resource_type))
            {
                Ok(provider_name) => provider_name,
                Err(error) => {
                    failures.push(format!(
                        "{}: failed to find a provider for destruction: {error:#}",
                        change.resource_id.0
                    ));
                    continue;
                }
            };
            let state = match resources
                .iter()
                .find(|state| state.address == change.resource_id)
            {
                Some(state) => state.clone(),
                None => {
                    failures.push(format!(
                        "{}: resource disappeared from state before destruction",
                        change.resource_id.0
                    ));
                    continue;
                }
            };
            let input = OperationInput::Delete { state };
            let sensitive_values = sensitive_values_from_input(&input);
            let output = match self
                .execute_provider(&provider_name, ResourceOperation::Delete, input)
                .await
            {
                Ok(output) => output,
                Err(error) => {
                    let error = redact_sensitive_values(&format!("{error:#}"), &sensitive_values);
                    failures.push(format!(
                        "{}: failed to destroy using provider {provider_name}: {error:#}",
                        change.resource_id.0
                    ));
                    continue;
                }
            };

            if output != OperationOutput::Delete {
                failures.push(format!(
                    "{}: provider `{provider_name}` returned an unexpected output for delete",
                    change.resource_id.0,
                ));
                continue;
            }
            let state_index = resources
                .iter()
                .position(|state| state.address == change.resource_id)
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "destroyed resource `{}` disappeared from state",
                        change.resource_id.0
                    )
                })?;
            resources.remove(state_index);
            persist_state(&state_path, &resources).with_context(|| {
                format!(
                    "failed to persist state after destroying resource `{}`",
                    change.resource_id.0
                )
            })?;
            deleted += 1;
            on_success(&ApplyProgress {
                marker: "-",
                action: "destroyed",
                resource_id: change.resource_id.clone(),
                resource_type: change.resource_type.clone(),
            });
        }

        if !failures.is_empty() {
            tracing::warn!(
                destroyed = deleted,
                failures = failures.len(),
                "Destroy partially completed with failures"
            );
            bail!(
                "destroy partially completed: {deleted} of {} resources destroyed; {} failure(s):\n{}",
                deleted + failures.len(),
                failures.len(),
                failures
                    .iter()
                    .map(|failure| format!("  - {failure}"))
                    .collect::<Vec<_>>()
                    .join("\n")
            );
        }
        tracing::info!(destroyed = deleted, "Destroy completed");
        Ok(deleted)
    }

    async fn run_provider_task<T: Send + 'static>(
        &mut self,
        provider_name: &str,
        task_label: &str,
        operation: impl for<'a> FnOnce(
            &'a mut dyn ProviderOperations,
        ) -> Pin<Box<dyn Future<Output = Result<T>> + Send + 'a>>,
    ) -> Result<T> {
        let mut instance = self
            .providers
            .as_mut()
            .and_then(|providers| providers.get_mut(provider_name))
            .ok_or_else(|| anyhow::anyhow!("installed provider `{provider_name}` disappeared"))?
            .instance
            .take()
            .ok_or_else(|| anyhow::anyhow!("provider `{provider_name}` is already executing"))?;
        let operation_result = operation(instance.as_mut()).await;
        self.providers
            .as_mut()
            .and_then(|providers| providers.get_mut(provider_name))
            .ok_or_else(|| anyhow::anyhow!("installed provider `{provider_name}` disappeared"))?
            .instance = Some(instance);
        operation_result.with_context(|| format!("{task_label} failed"))
    }

    #[tracing::instrument(
        level = "debug",
        skip(self, input),
        fields(provider = provider_name, ?operation)
    )]
    async fn execute_provider(
        &mut self,
        provider_name: &str,
        operation: ResourceOperation,
        input: OperationInput,
    ) -> Result<OperationOutput> {
        self.run_provider_task(provider_name, "provider operation task", move |instance| {
            instance.execute(operation, input)
        })
        .await
    }

    async fn provider_requires_replacement(
        &mut self,
        provider_name: &str,
        current: ResourceState,
        desired: ResourceDefinition,
    ) -> Result<bool> {
        self.run_provider_task(provider_name, "provider planning task", move |instance| {
            instance.requires_replacement(current, desired)
        })
        .await
    }

    fn execution_plan(
        &self,
        desired: &[ResourceDefinition],
        resources: &[ResourceState],
        plan: Plan,
    ) -> Result<ExecutionPlan> {
        let mut changes = Vec::with_capacity(plan.changes.len());

        for change in plan.changes {
            if change.operation == PlannerOperations::NoOp {
                changes.push(ExecutionChange {
                    change,
                    provider: None,
                    input: None,
                });
                continue;
            }

            let providers = self.providers.as_ref().ok_or_else(|| {
                anyhow::anyhow!("providers were not loaded to apply planned changes")
            })?;
            let provider = provider_for_type(providers, &change.resource_type)?;
            let desired_definition = desired
                .iter()
                .find(|definition| definition.address == change.resource_id);
            let current_state = resources
                .iter()
                .find(|state| state.address == change.resource_id);
            let input = match change.operation {
                PlannerOperations::Create => OperationInput::Create {
                    definition: desired_definition
                        .ok_or_else(|| {
                            anyhow::anyhow!(
                                "planned create for resource `{}` has no desired definition",
                                change.resource_id.0
                            )
                        })?
                        .clone(),
                },
                PlannerOperations::Update | PlannerOperations::Replace => OperationInput::Update {
                    current: current_state
                        .ok_or_else(|| {
                            anyhow::anyhow!(
                                "planned update for resource `{}` has no current state",
                                change.resource_id.0
                            )
                        })?
                        .clone(),
                    desired: desired_definition
                        .ok_or_else(|| {
                            anyhow::anyhow!(
                                "planned update for resource `{}` has no desired definition",
                                change.resource_id.0
                            )
                        })?
                        .clone(),
                },
                PlannerOperations::Delete => OperationInput::Delete {
                    state: current_state
                        .ok_or_else(|| {
                            anyhow::anyhow!(
                                "planned delete for resource `{}` has no current state",
                                change.resource_id.0
                            )
                        })?
                        .clone(),
                },
                PlannerOperations::NoOp => unreachable!("no-op changes have no provider input"),
            };

            changes.push(ExecutionChange {
                change,
                provider: Some(provider),
                input: Some(input),
            });
        }

        Ok(ExecutionPlan { changes })
    }

    async fn planning_inputs(
        &mut self,
    ) -> Result<(Vec<ResourceDefinition>, Vec<ResourceState>, Plan)> {
        let desired = self.parse_configuration().await?;
        let resources = self.load_state()?;

        validate_state(&resources, &desired)?;
        let mut plan = Planner.plan(&desired, &resources);
        for change in &mut plan.changes {
            if change.operation != PlannerOperations::Update {
                continue;
            }
            let Some(provider_name) = self
                .providers
                .as_ref()
                .map(|providers| provider_for_type(providers, &change.resource_type))
                .transpose()?
            else {
                continue;
            };
            let current = resources
                .iter()
                .find(|state| state.address == change.resource_id)
                .cloned()
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "planned update for resource `{}` has no current state",
                        change.resource_id.0
                    )
                })?;
            let definition = desired
                .iter()
                .find(|definition| definition.address == change.resource_id)
                .cloned()
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "planned update for resource `{}` has no desired definition",
                        change.resource_id.0
                    )
                })?;
            let schema_requires_replacement = self
                .providers
                .as_ref()
                .and_then(|providers| providers.get(&provider_name))
                .and_then(|provider| {
                    provider
                        .schema
                        .resource_schemas
                        .get(&change.resource_type.0)
                })
                .is_some_and(|schema| {
                    change.attribute_changes.iter().any(|attribute_change| {
                        schema
                            .attributes
                            .get(&attribute_change.name)
                            .is_some_and(|attribute| attribute.requires_replace)
                    })
                });
            let requires_replacement = if schema_requires_replacement {
                true
            } else {
                self.provider_requires_replacement(&provider_name, current, definition)
                    .await
                    .with_context(|| {
                        format!(
                            "failed to determine whether resource `{}` requires replacement",
                            change.resource_id.0
                        )
                    })?
            };
            if requires_replacement {
                tracing::debug!(
                    resource_id = %change.resource_id.0,
                    resource_type = %change.resource_type.0,
                    schema_driven = schema_requires_replacement,
                    "Upgraded planned update to replacement"
                );
                change.operation = PlannerOperations::Replace;
            }
        }

        Ok((desired, resources, plan))
    }

    /// Shuts down any active provider instances (notably Terraform plugin child processes).
    #[tracing::instrument(level = "debug", skip(self))]
    pub async fn shutdown_providers(&mut self) -> Result<()> {
        let Some(providers) = self.providers.as_mut() else {
            return Ok(());
        };
        tracing::debug!(provider_count = providers.len(), "Shutting down providers");
        let mut errors = Vec::new();
        for (name, provider) in providers {
            let Some(instance) = provider.instance.as_mut() else {
                errors.push(format!("{name}: provider instance is unavailable"));
                continue;
            };
            if let Err(error) = instance.shutdown().await {
                errors.push(format!("{name}: {error:#}"));
            }
        }
        if !errors.is_empty() {
            tracing::warn!(
                error_count = errors.len(),
                "Provider shutdown reported errors"
            );
            bail!("failed to shut down providers: {}", errors.join("; "));
        }
        Ok(())
    }

    #[tracing::instrument(level = "debug", skip(self))]
    fn load_state(&self) -> Result<Vec<ResourceState>> {
        let state_path = self.project_root.join(".strata/state.json");
        let state_contents = fs::read_to_string(&state_path)
            .with_context(|| format!("failed to read current state `{}`", state_path.display()))?;
        let state: StateFile = serde_json::from_str(&state_contents)
            .with_context(|| format!("failed to parse current state `{}`", state_path.display()))?;

        if state.version != 1 {
            bail!(
                "unsupported state file version {} in `{}`",
                state.version,
                state_path.display()
            );
        }

        if state.resources.iter().any(|resource| {
            resource
                .sensitive_attributes
                .iter()
                .any(|name| resource.attributes.contains_key(name))
        }) {
            tracing::warn!("Stripping sensitive attribute values from persisted state file");
            persist_state(&state_path, &state.resources)
                .context("failed to remove sensitive values from persisted state")?;
        }

        tracing::debug!(resources = state.resources.len(), "Loaded state file");
        Ok(state.resources)
    }
}

/// JSON schema for `.strata/state.json`.
#[derive(Deserialize, Serialize)]
pub struct StateFile {
    version: u32,
    #[serde(default)]
    resources: Vec<ResourceState>,
}

fn sensitive_values_from_input(input: &OperationInput) -> Vec<String> {
    let mut values = Vec::new();
    let mut append = |attributes: &serde_json::Map<String, serde_json::Value>,
                      sensitive: &std::collections::BTreeSet<String>| {
        for name in sensitive {
            if let Some(value) = attributes.get(name) {
                append_sensitive_value(value, &mut values);
            }
        }
    };

    match input {
        OperationInput::Create { definition } => {
            append(&definition.attributes, &definition.sensitive_attributes)
        }
        OperationInput::Update { current, desired } => {
            append(&current.attributes, &current.sensitive_attributes);
            append(&desired.attributes, &desired.sensitive_attributes);
        }
        OperationInput::Delete { state } => append(&state.attributes, &state.sensitive_attributes),
        OperationInput::Read { .. } => {}
    }

    values
}

fn append_sensitive_value(value: &serde_json::Value, sensitive_values: &mut Vec<String>) {
    let encoded = value.to_string();
    if !encoded.is_empty() && !sensitive_values.contains(&encoded) {
        sensitive_values.push(encoded);
    }

    match value {
        serde_json::Value::String(value) => {
            if !value.is_empty() && !sensitive_values.contains(value) {
                sensitive_values.push(value.clone());
            }
        }
        serde_json::Value::Array(items) => {
            for item in items {
                append_sensitive_value(item, sensitive_values);
            }
        }
        serde_json::Value::Object(object_values) => {
            for item in object_values.values() {
                append_sensitive_value(item, sensitive_values);
            }
        }
        _ => {}
    }
}

fn redact_sensitive_values(message: &str, values: &[String]) -> String {
    let mut values = values.to_vec();
    values.sort_unstable_by_key(|value| std::cmp::Reverse(value.len()));
    values.iter().fold(message.to_owned(), |message, value| {
        message.replace(value, "(sensitive value)")
    })
}

fn validate_state(resources: &[ResourceState], desired: &[ResourceDefinition]) -> Result<()> {
    let mut addresses = BTreeMap::<&str, &ResourceType>::new();
    for state in resources {
        if let Some(existing_type) =
            addresses.insert(state.address.0.as_str(), &state.resource_type)
        {
            bail!(
                "duplicate resource `{}` in current state (types `{}` and `{}`)",
                state.address.0,
                existing_type.0,
                state.resource_type.0
            );
        }
    }
    for definition in desired {
        if let Some(current_type) = addresses.get(definition.address.0.as_str())
            && *current_type != &definition.resource_type
        {
            bail!(
                "resource `{}` has conflicting types in configuration and current state",
                definition.address.0
            );
        }
        for dependency in &definition.depends_on {
            if dependency == &definition.address {
                bail!(
                    "resource `{}` cannot depend on itself",
                    definition.address.0
                );
            }
            if !desired
                .iter()
                .any(|candidate| candidate.address == *dependency)
            {
                bail!(
                    "resource `{}` depends on unknown resource `{}`",
                    definition.address.0,
                    dependency.0
                );
            }
        }
    }
    dependency_order(
        resources
            .iter()
            .map(|state| (&state.address, state.depends_on.as_slice())),
    )?;
    dependency_order(
        desired
            .iter()
            .map(|definition| (&definition.address, definition.depends_on.as_slice())),
    )?;
    Ok(())
}

fn dependency_order<'a>(
    resources: impl IntoIterator<
        Item = (
            &'a strata_core::resource::ResourceId,
            &'a [strata_core::resource::ResourceId],
        ),
    >,
) -> Result<Vec<strata_core::resource::ResourceId>> {
    let entries = resources
        .into_iter()
        .map(|(address, dependencies)| (address.clone(), dependencies.to_vec()))
        .collect::<Vec<_>>();
    let indices = entries
        .iter()
        .enumerate()
        .map(|(index, (address, _))| (address.0.as_str(), index))
        .collect::<BTreeMap<_, _>>();
    let mut dependents_remaining = vec![0usize; entries.len()];
    let mut dependencies_by_index = vec![Vec::new(); entries.len()];

    for (index, (_, dependencies)) in entries.iter().enumerate() {
        let mut seen = std::collections::BTreeSet::new();
        for dependency in dependencies {
            if !seen.insert(dependency.0.as_str()) {
                continue;
            }
            if let Some(dependency_index) = indices.get(dependency.0.as_str()) {
                dependents_remaining[*dependency_index] += 1;
                dependencies_by_index[index].push(*dependency_index);
            }
        }
    }

    let mut ready = std::collections::VecDeque::new();
    for (index, count) in dependents_remaining.iter().enumerate() {
        if *count == 0 {
            ready.push_back(index);
        }
    }

    let mut ordered = Vec::with_capacity(entries.len());
    while let Some(index) = ready.pop_front() {
        ordered.push(entries[index].0.clone());
        for dependency_index in &dependencies_by_index[index] {
            dependents_remaining[*dependency_index] -= 1;
            if dependents_remaining[*dependency_index] == 0 {
                ready.push_back(*dependency_index);
            }
        }
    }
    if ordered.len() != entries.len() {
        let cycle_members = entries
            .iter()
            .enumerate()
            .filter(|(index, _)| dependents_remaining[*index] > 0)
            .map(|(_, (address, _))| address.0.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        bail!("resource dependency cycle detected among: {cycle_members}");
    }
    Ok(ordered)
}

fn validate_operation_state(state: &ResourceState, change: &PlannedResourceChange) -> Result<()> {
    if state.address != change.resource_id || state.resource_type != change.resource_type {
        bail!(
            "provider returned state for `{}` ({}) while applying resource `{}` ({})",
            state.address.0,
            state.resource_type.0,
            change.resource_id.0,
            change.resource_type.0
        );
    }
    Ok(())
}

// Strip values of attributes marked sensitive before writing state to disk so secrets
// are never persisted in `.strata/state.json`.
fn persist_state(path: &Path, resources: &[ResourceState]) -> Result<()> {
    static NEXT_TEMP_FILE: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

    let resource_count = resources.len();
    let resources = resources
        .iter()
        .cloned()
        .map(|mut resource| {
            for name in &resource.sensitive_attributes {
                resource.attributes.remove(name);
            }
            resource
        })
        .collect();
    let contents = serde_json::to_vec_pretty(&StateFile {
        version: 1,
        resources,
    })
    .context("failed to serialize updated state")?;
    let temp_path = path.with_file_name(format!(
        ".state.json.{}.{}.tmp",
        std::process::id(),
        NEXT_TEMP_FILE.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let result = (|| -> Result<()> {
        use std::io::Write;
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp_path)
            .with_context(|| {
                format!("failed to create temporary state `{}`", temp_path.display())
            })?;
        file.write_all(&contents).with_context(|| {
            format!("failed to write temporary state `{}`", temp_path.display())
        })?;
        file.sync_all()
            .with_context(|| format!("failed to sync temporary state `{}`", temp_path.display()))?;
        fs::rename(&temp_path, path).with_context(|| {
            format!(
                "failed to replace state `{}` with `{}`",
                path.display(),
                temp_path.display()
            )
        })?;
        Ok(())
    })();

    if result.is_err() && temp_path.exists() {
        let _ = fs::remove_file(&temp_path);
    } else if result.is_ok() {
        tracing::debug!(resources = resource_count, "Persisted state file");
    }
    result
}

/// Errors returned by [`Engine::init`].
#[derive(Debug, Error)]
pub enum EngineError {
    #[error("Project already initialized.")]
    AlreadyInitialized,

    #[error("Failed to access project files: {0}")]
    Io(#[from] std::io::Error),

    #[error("TOML serialization failed: {0}")]
    Toml(#[from] toml::ser::Error),
}

#[cfg(test)]
#[path = "engine_tests.rs"]
mod tests;
