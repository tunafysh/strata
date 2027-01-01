use anyhow::{Context, Result, bail};
use std::{
    collections::BTreeMap,
    fs,
    future::Future,
    path::{Path, PathBuf},
    pin::Pin,
};
use strata_config::{
    StarlarkEngine,
    structs::{DiagnosticSeverity, SourceRange, ValidationDiagnostic},
};
use strata_core::{
    config::StrataConfiguration,
    resource::{
        Definition, OperationInput, OperationOutput, ResourceDefinition, ResourceId,
        ResourceOperation, ResourceState, ResourceType,
    },
    schema::ProviderSchema,
};
use strata_planner::{Plan, PlannedResourceChange, Planner, PlannerOperations};
use strata_provider_runtime::ProviderRuntime;
use thiserror::Error;
use tracing::instrument;

pub use crate::provider_ops::ProviderOperations;
pub use crate::state::StateFile;

use crate::{
    ordering::{build_destroy_order, order_apply_changes},
    providers::{
        InstalledProvider, ProviderInfo, detect_providers, list_providers,
        provider_for_data_source_type, provider_for_type, provider_schemas_for_configuration,
        remove_provider,
    },
    redaction::{redact_sensitive_values, sensitive_values_from_input},
    state::{
        missing_state_resource_error, persist_state, validate_operation_state,
        validate_resource_address_query, validate_state,
    },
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
    pub resource_id: ResourceId,
    pub resource_type: ResourceType,
}

/// Counts of resources created, updated, and deleted during [`Engine::apply`].
#[derive(Debug, Default, PartialEq, Eq)]
pub struct ApplySummary {
    pub created: usize,
    pub updated: usize,
    pub deleted: usize,
}

struct ExecutionPlan {
    changes: Vec<ExecutionChange>,
}

pub struct ExecutionChange {
    pub(crate) change: PlannedResourceChange,
    provider: Option<String>,
    input: Option<OperationInput>,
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
    #[instrument(name = "Project Initialization", skip(self), err)]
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
    #[tracing::instrument(level = "debug", skip(self))]
    pub fn providers(&self) -> Result<Vec<ProviderInfo>> {
        list_providers(&self.project_root)
    }

    /// Removes a matching provider installation from this project without touching registries.
    #[tracing::instrument(level = "info", skip(self), fields(provider = address_or_name))]
    pub fn remove_provider(&self, address_or_name: &str) -> Result<ProviderInfo> {
        remove_provider(&self.project_root, address_or_name)
    }

    /// Reads the managed resource records from the project state file.
    #[tracing::instrument(level = "debug", skip(self))]
    pub fn state_resources(&self) -> Result<Vec<ResourceState>> {
        self.load_state()
    }

    /// Reads one managed resource record by exact address from the project state file.
    #[tracing::instrument(level = "debug", skip(self), fields(resource_id = address))]
    pub fn state_resource(&self, address: &str) -> Result<ResourceState> {
        validate_resource_address_query(address)?;
        let resources = self.load_state()?;
        resources
            .into_iter()
            .find(|resource| resource.address.0 == address)
            .ok_or_else(|| missing_state_resource_error(address))
    }

    /// Returns the current state file as normalized JSON without changing its format.
    #[tracing::instrument(level = "debug", skip(self))]
    pub fn state_pull(&self) -> Result<String> {
        let path = self.project_root.join(".strata/state.json");
        let contents = fs::read_to_string(&path)
            .with_context(|| format!("failed to read state `{}`", path.display()))?;
        let value: serde_json::Value = serde_json::from_str(&contents)
            .with_context(|| format!("failed to parse state `{}`", path.display()))?;
        if value.get("version").and_then(serde_json::Value::as_u64) != Some(1) {
            bail!(
                "unsupported or missing state file version in `{}`",
                path.display()
            );
        }
        serde_json::to_string_pretty(&value).context("failed to format state JSON")
    }

    /// Removes one resource from Strata state without invoking its provider.
    #[tracing::instrument(level = "info", skip(self), fields(resource_id = address))]
    pub fn state_remove(&self, address: &str) -> Result<()> {
        validate_resource_address_query(address)?;
        let mut resources = self.load_state()?;
        let Some(index) = resources
            .iter()
            .position(|resource| resource.address.0 == address)
        else {
            return Err(missing_state_resource_error(address));
        };
        resources.remove(index);
        persist_state(&self.project_root.join(".strata/state.json"), &resources)
            .with_context(|| format!("failed to remove `{address}` from state"))
    }

    /// Loads providers (if enabled) and evaluates `main.strata` into resource definitions.
    #[tracing::instrument(level = "debug", skip(self))]
    pub async fn parse_configuration(&mut self) -> Result<Vec<ResourceDefinition>> {
        self.load_providers().await?;
        self.config_engine.collect_data_sources()?;
        self.configure_providers().await?;
        self.resolve_data_sources().await?;
        // Re-evaluate with provider results so type.name.attribute expressions in
        // resource configs are converted to their final JSON values.
        self.config_engine.parse()?;
        let definitions = self.config_engine.resource_definitions();
        tracing::debug!(resources = definitions.len(), "Parsed configuration");
        Ok(definitions)
    }

    #[tracing::instrument(level = "debug", skip(self))]
    async fn configure_providers(&mut self) -> Result<()> {
        let configurations = self.config_engine.provider_configurations();

        if let Some(providers) = &mut self.providers {
            for (name, provider) in providers {
                if let Some(instance) = &mut provider.instance {
                    let config = configurations
                        .get(name)
                        .cloned()
                        .unwrap_or_else(|| serde_json::json!({}));

                    tracing::debug!(provider = %name, "Configuring provider");
                    instance
                        .configure(config)
                        .await
                        .with_context(|| format!("failed to configure provider `{name}`"))?;
                }
            }
        }

        Ok(())
    }

    #[tracing::instrument(level = "debug", skip(self))]
    async fn resolve_data_sources(&mut self) -> Result<()> {
        let data_sources = self.config_engine.data_source_definitions();
        let mut resolved = BTreeMap::new();
        let mut pending = data_sources;
        if !pending.is_empty() {
            tracing::debug!(count = pending.len(), "Resolving data sources");
        }
        while !pending.is_empty() {
            let ready = pending.iter().position(|source| {
                source
                    .definition
                    .depends_on
                    .iter()
                    .all(|dep| resolved.contains_key(&dep.0))
            });
            let Some(index) = ready else {
                bail!("data source dependency cycle or missing dependency detected");
            };
            let source = pending.remove(index);
            let source_address = source.definition.address.0.clone();
            let source_type = source.definition.resource_type.0.clone();
            let provider_name = provider_for_data_source_type(
                self.providers
                    .as_ref()
                    .ok_or_else(|| anyhow::anyhow!("providers were not loaded"))?,
                &source.definition.resource_type,
            )?;
            tracing::debug!(
                data_source = %source_address,
                resource_type = %source_type,
                provider = %provider_name,
                "Reading data source"
            );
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
                    .filter(|definition| !resolved.contains_key(&definition.definition.address.0))
                    .collect();
            }
        }
        self.config_engine.set_data_source_results(resolved);
        Ok(())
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

    #[tracing::instrument(
        level = "debug",
        skip(self, context, current, desired, resources, summary, on_success),
        fields(
            provider = context.provider_name,
            resource_id = %context.change.resource_id.0,
            resource_type = %context.change.resource_type.0
        )
    )]
    async fn apply_replacement_delete_first(
        &mut self,
        context: ReplacementContext<'_>,
        current: ResourceState,
        desired: ResourceDefinition,
        resources: &mut Vec<ResourceState>,
        summary: &mut ApplySummary,
        on_success: &mut impl FnMut(&ApplyProgress),
    ) -> Result<()> {
        let ReplacementContext {
            provider_name,
            provider_label,
            change,
            state_path,
        } = context;
        let restore_definition = ResourceDefinition {
            definition: Definition {
                address: current.address.clone(),
                resource_type: current.resource_type.clone(),
                attributes: current.attributes.clone(),
                attribute_references: Vec::new(),
                depends_on: current.depends_on.clone(),
                sensitive_attributes: current.sensitive_attributes.clone(),
            },
            create_before_destroy: current.create_before_destroy,
            recreate: false,
        };

        // Destroy the existing instance.
        let delete_output = self
            .execute_redacted(
                provider_name,
                ResourceOperation::Delete,
                OperationInput::Delete { state: current },
            )
            .await
            .with_context(|| {
                format!(
                    "failed to destroy existing resource `{}` for replacement using provider `{provider_name}`",
                    change.resource_id.0
                )
            })?;

        if delete_output != OperationOutput::Delete {
            bail!(
                "provider `{provider_name}` returned an unexpected output while destroying `{}` for replacement",
                change.resource_id.0
            );
        }

        let state_index = find_state_index(resources, &change.resource_id, "replaced")?;
        resources.remove(state_index);

        persist_state(state_path, resources).with_context(|| {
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

        // Create the replacement.
        let create_output = match self
            .execute_redacted(
                provider_name,
                ResourceOperation::Create,
                OperationInput::Create {
                    definition: desired.clone(),
                },
            )
            .await
        {
            Ok(output) => output,
            Err(error) => {
                return self
                    .restore_prior_resource(context, restore_definition, resources, error)
                    .await;
            }
        };

        let OperationOutput::Create(mut new_state) = create_output else {
            bail!(
                "provider `{provider_name}` returned an unexpected output while creating replacement for `{}`",
                change.resource_id.0
            );
        };

        validate_operation_state(&new_state, change)?;
        apply_desired_metadata(&mut new_state, &desired, provider_label);

        resources.push(new_state);

        persist_state(state_path, resources).with_context(|| {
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

        Ok(())
    }

    async fn restore_prior_resource(
        &mut self,
        context: ReplacementContext<'_>,
        restore_definition: ResourceDefinition,
        resources: &mut Vec<ResourceState>,
        create_error: anyhow::Error,
    ) -> Result<()> {
        let ReplacementContext {
            provider_name,
            provider_label,
            change,
            state_path,
        } = context;
        let error = format!("{create_error:#}");

        tracing::warn!(
            resource_id = %change.resource_id.0,
            provider = provider_name,
            error = %error,
            "Replacement create failed; attempting to restore prior resource"
        );

        let restore_input = OperationInput::Create {
            definition: restore_definition.clone(),
        };
        let restore_sensitive_values = sensitive_values_from_input(&restore_input);

        match self
            .execute_provider(provider_name, ResourceOperation::Create, restore_input)
            .await
        {
            Ok(OperationOutput::Create(mut restored_state)) => {
                if let Err(restore_error) = validate_operation_state(&restored_state, change) {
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

                apply_desired_metadata(&mut restored_state, &restore_definition, provider_label);

                resources.push(restored_state);

                persist_state(state_path, resources).with_context(|| {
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
        let planning: Pin<Box<dyn Future<Output = Result<_>> + Send + '_>> =
            Box::pin(self.planning_inputs());
        let (desired, mut resources, plan) = planning.await?;
        let mut plan = self.execution_plan(&desired, &resources, plan)?;
        order_apply_changes(&mut plan.changes, &desired, &resources)?;
        on_status("Applying...");
        let mut summary = ApplySummary::default();
        let state_path = self.project_root.join(".strata/state.json");

        for planned in plan.changes {
            if planned.change.operation == PlannerOperations::NoOp {
                self.sync_noop_metadata(
                    &mut resources,
                    &desired,
                    &planned.change.resource_id,
                    &state_path,
                )?;
                continue;
            }

            if planned.change.operation == PlannerOperations::Replace {
                Box::pin(self.apply_replacement(
                    planned,
                    &mut resources,
                    &state_path,
                    &mut summary,
                    &mut on_success,
                ))
                .await?;
                continue;
            }

            Box::pin(self.apply_single_change(
                planned,
                &mut resources,
                &state_path,
                &mut summary,
                &mut on_success,
            ))
            .await?;
        }

        tracing::info!(
            created = summary.created,
            updated = summary.updated,
            deleted = summary.deleted,
            "Apply completed"
        );
        Ok(summary)
    }

    fn sync_noop_metadata(
        &self,
        resources: &mut [ResourceState],
        desired: &[ResourceDefinition],
        resource_id: &ResourceId,
        state_path: &Path,
    ) -> Result<()> {
        let Some(definition) = desired
            .iter()
            .find(|definition| definition.definition.address == *resource_id)
        else {
            return Ok(());
        };
        let provider_label = self
            .providers
            .as_ref()
            .and_then(|providers| {
                provider_for_type(providers, &definition.definition.resource_type).ok()
            })
            .map(|name| self.provider_label(&name));
        if let Some(state) = resources
            .iter_mut()
            .find(|state| state.address == *resource_id)
            && (state.sensitive_attributes != definition.definition.sensitive_attributes
                || state.depends_on != definition.definition.depends_on
                || state.create_before_destroy != definition.create_before_destroy
                || (state.provider.is_none() && provider_label.is_some()))
        {
            state.sensitive_attributes = definition.definition.sensitive_attributes.clone();
            state.depends_on = definition.definition.depends_on.clone();
            state.create_before_destroy = definition.create_before_destroy;
            if state.provider.is_none() {
                state.provider = provider_label;
            }
            persist_state(state_path, resources).with_context(|| {
                format!(
                    "failed to persist metadata for resource `{}`",
                    resource_id.0
                )
            })?;
        }
        Ok(())
    }

    async fn apply_replacement(
        &mut self,
        planned: ExecutionChange,
        resources: &mut Vec<ResourceState>,
        state_path: &Path,
        summary: &mut ApplySummary,
        on_success: &mut impl FnMut(&ApplyProgress),
    ) -> Result<()> {
        let change = &planned.change;
        let provider_name = planned
            .provider
            .as_deref()
            .ok_or_else(|| anyhow::anyhow!("planned replacement has no provider"))?;
        let provider_label = self.provider_label(provider_name);
        let input = planned
            .input
            .ok_or_else(|| anyhow::anyhow!("planned replacement has no provider input"))?;
        let OperationInput::Update { current, desired } = input else {
            bail!(
                "planned replacement for `{}` is not an update",
                change.resource_id.0
            );
        };

        let context = ReplacementContext {
            provider_name,
            provider_label: &provider_label,
            change,
            state_path,
        };
        if desired.create_before_destroy {
            self.apply_replacement_create_first(
                context, current, desired, resources, summary, on_success,
            )
            .await
        } else {
            self.apply_replacement_delete_first(
                context, current, desired, resources, summary, on_success,
            )
            .await
        }
    }

    async fn apply_single_change(
        &mut self,
        planned: ExecutionChange,
        resources: &mut Vec<ResourceState>,
        state_path: &Path,
        summary: &mut ApplySummary,
        on_success: &mut impl FnMut(&ApplyProgress),
    ) -> Result<()> {
        let change = &planned.change;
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
        let provider_label = self.provider_label(provider_name);
        let input = planned
            .input
            .ok_or_else(|| anyhow::anyhow!("planned operation has no provider input"))?;
        let desired_metadata = match &input {
            OperationInput::Create { definition } => Some((
                definition.definition.sensitive_attributes.clone(),
                definition.definition.depends_on.clone(),
                definition.create_before_destroy,
            )),
            OperationInput::Update { desired, .. } => Some((
                desired.definition.sensitive_attributes.clone(),
                desired.definition.depends_on.clone(),
                desired.create_before_destroy,
            )),
            OperationInput::Delete { .. } | OperationInput::Read { .. } => None,
        };

        let output = self
            .execute_redacted(provider_name, operation, input)
            .await
            .with_context(|| {
                format!(
                    "failed to execute {operation:?} for resource `{}` using provider `{provider_name}`",
                    change.resource_id.0
                )
            })?;

        match (operation, output) {
            (ResourceOperation::Create, OperationOutput::Create(mut state)) => {
                validate_operation_state(&state, change)?;
                if let Some((sensitive_attributes, depends_on, create_before_destroy)) =
                    desired_metadata
                {
                    state.sensitive_attributes = sensitive_attributes;
                    state.depends_on = depends_on;
                    state.create_before_destroy = create_before_destroy;
                }
                state.provider = Some(provider_label);
                resources.push(state);
                summary.created += 1;
            }
            (ResourceOperation::Update, OperationOutput::Update(mut state)) => {
                validate_operation_state(&state, change)?;
                if let Some((sensitive_attributes, depends_on, create_before_destroy)) =
                    desired_metadata
                {
                    state.sensitive_attributes = sensitive_attributes;
                    state.depends_on = depends_on;
                    state.create_before_destroy = create_before_destroy;
                }
                state.provider = Some(provider_label);
                let state_index = find_state_index(resources, &change.resource_id, "updated")?;
                resources[state_index] = state;
                summary.updated += 1;
            }
            (ResourceOperation::Delete, OperationOutput::Delete) => {
                let state_index = find_state_index(resources, &change.resource_id, "deleted")?;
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

        persist_state(state_path, resources).with_context(|| {
            format!(
                "failed to persist state after {operation:?} for resource `{}`",
                change.resource_id.0
            )
        })?;
        let (marker, action) = match operation {
            ResourceOperation::Create => ("+", "created"),
            ResourceOperation::ReCreate => ("-/+", "created"),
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
        Ok(())
    }

    #[tracing::instrument(
        level = "debug",
        skip(self, context, current, desired, resources, summary, on_success),
        fields(
            provider = context.provider_name,
            resource_id = %context.change.resource_id.0,
            resource_type = %context.change.resource_type.0
        )
    )]
    async fn apply_replacement_create_first(
        &mut self,
        context: ReplacementContext<'_>,
        current: ResourceState,
        desired: ResourceDefinition,
        resources: &mut Vec<ResourceState>,
        summary: &mut ApplySummary,
        on_success: &mut impl FnMut(&ApplyProgress),
    ) -> Result<()> {
        let ReplacementContext {
            provider_name,
            provider_label,
            change,
            state_path,
        } = context;
        let mut new_state = match self
            .execute_redacted(
                provider_name,
                ResourceOperation::Create,
                OperationInput::Create {
                    definition: desired.clone(),
                },
            )
            .await
            .with_context(|| {
                format!(
                    "failed to create replacement for resource `{}` before destroying the current instance",
                    change.resource_id.0
                )
            })?
        {
            OperationOutput::Create(state) => state,
            _ => bail!(
                "provider `{provider_name}` returned an unexpected output while creating replacement for `{}`",
                change.resource_id.0
            ),
        };
        validate_operation_state(&new_state, change)?;
        apply_desired_metadata(&mut new_state, &desired, provider_label);

        let state_index = find_state_index(resources, &change.resource_id, "replaced")?;
        let mut replacement_resources = resources.clone();
        replacement_resources[state_index] = new_state.clone();
        if let Err(error) = persist_state(state_path, &replacement_resources) {
            return self
                .cleanup_untracked_replacement(provider_name, new_state, change, error)
                .await;
        }
        *resources = replacement_resources;

        let delete_input = OperationInput::Delete { state: current };
        let delete_sensitive_values = sensitive_values_from_input(&delete_input);
        let delete_result = self
            .execute_provider(provider_name, ResourceOperation::Delete, delete_input)
            .await;
        match delete_result {
            Ok(OperationOutput::Delete) => {}
            Ok(_) => bail!(
                "replacement for `{}` was created and recorded, but provider `{provider_name}` returned an unexpected output while deleting the prior instance; state tracks the replacement",
                change.resource_id.0
            ),
            Err(error) => {
                let error =
                    redact_sensitive_values(&format!("{error:#}"), &delete_sensitive_values);
                tracing::error!(
                    resource_id = %change.resource_id.0,
                    provider = provider_name,
                    error = %error,
                    "Failed to delete prior instance after recording replacement"
                );
                return Err(anyhow::Error::msg(error).context(format!(
                    "replacement for `{}` was created and recorded, but deleting the prior instance failed; state tracks the replacement and the prior instance may remain",
                    change.resource_id.0
                )));
            }
        }

        summary.deleted += 1;
        summary.created += 1;
        on_success(&ApplyProgress {
            marker: "+",
            action: "recreated before destroying prior instance",
            resource_id: change.resource_id.clone(),
            resource_type: change.resource_type.clone(),
        });
        Ok(())
    }

    async fn cleanup_untracked_replacement(
        &mut self,
        provider_name: &str,
        new_state: ResourceState,
        change: &PlannedResourceChange,
        persist_error: anyhow::Error,
    ) -> Result<()> {
        tracing::warn!(
            resource_id = %change.resource_id.0,
            provider = provider_name,
            "Failed to persist replacement state; attempting cleanup of new instance"
        );
        let cleanup_input = OperationInput::Delete { state: new_state };
        let cleanup_sensitive_values = sensitive_values_from_input(&cleanup_input);
        let cleanup = self
            .execute_provider(provider_name, ResourceOperation::Delete, cleanup_input)
            .await;
        let cleanup_detail = match cleanup {
            Ok(OperationOutput::Delete) => "the new instance was cleaned up".to_owned(),
            Ok(_) => "cleanup returned an unexpected provider output".to_owned(),
            Err(cleanup_error) => {
                let redacted = redact_sensitive_values(
                    &format!("{cleanup_error:#}"),
                    &cleanup_sensitive_values,
                );
                tracing::error!(
                    resource_id = %change.resource_id.0,
                    provider = provider_name,
                    error = %redacted,
                    "Failed to clean up untracked replacement instance"
                );
                format!("cleanup failed: {redacted}")
            }
        };
        Err(persist_error).with_context(|| {
            format!(
                "failed to persist replacement state for `{}`; {cleanup_detail}; the prior resource remains tracked",
                change.resource_id.0
            )
        })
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
        let plan = Planner.plan(&[], &resources)?;
        let order_index = build_destroy_order(&resources)?;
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
            match self
                .destroy_resource(&change, &mut resources, &state_path, &mut on_success)
                .await?
            {
                Ok(()) => deleted += 1,
                Err(failure) => {
                    tracing::warn!(
                        resource_id = %change.resource_id.0,
                        reason = %failure,
                        "Failed to destroy resource"
                    );
                    failures.push(failure);
                }
            }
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

    async fn destroy_resource(
        &mut self,
        change: &PlannedResourceChange,
        resources: &mut Vec<ResourceState>,
        state_path: &Path,
        on_success: &mut impl FnMut(&ApplyProgress),
    ) -> Result<std::result::Result<(), String>> {
        if let Some(dependent) = resources.iter().find(|state| {
            state
                .depends_on
                .iter()
                .any(|dependency| dependency == &change.resource_id)
        }) {
            return Ok(Err(format!(
                "{}: not destroyed because dependent resource {} remains managed",
                change.resource_id.0, dependent.address.0
            )));
        }
        let provider_name = match self
            .providers
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("providers were not loaded to destroy resources"))
            .and_then(|providers| provider_for_type(providers, &change.resource_type))
        {
            Ok(provider_name) => provider_name,
            Err(error) => {
                return Ok(Err(format!(
                    "{}: failed to find a provider for destruction: {error:#}",
                    change.resource_id.0
                )));
            }
        };
        let Some(state) = resources
            .iter()
            .find(|state| state.address == change.resource_id)
            .cloned()
        else {
            return Ok(Err(format!(
                "{}: resource disappeared from state before destruction",
                change.resource_id.0
            )));
        };
        let output = match self
            .execute_redacted(
                &provider_name,
                ResourceOperation::Delete,
                OperationInput::Delete { state },
            )
            .await
        {
            Ok(output) => output,
            Err(error) => {
                return Ok(Err(format!(
                    "{}: failed to destroy using provider {provider_name}: {error:#}",
                    change.resource_id.0
                )));
            }
        };

        if output != OperationOutput::Delete {
            return Ok(Err(format!(
                "{}: provider `{provider_name}` returned an unexpected output for delete",
                change.resource_id.0,
            )));
        }
        let state_index = find_state_index(resources, &change.resource_id, "destroyed")?;
        resources.remove(state_index);
        persist_state(state_path, resources).with_context(|| {
            format!(
                "failed to persist state after destroying resource `{}`",
                change.resource_id.0
            )
        })?;
        on_success(&ApplyProgress {
            marker: "-",
            action: "destroyed",
            resource_id: change.resource_id.clone(),
            resource_type: change.resource_type.clone(),
        });
        Ok(Ok(()))
    }

    fn provider_label(&self, provider_name: &str) -> String {
        self.providers
            .as_ref()
            .and_then(|providers| providers.get(provider_name))
            .and_then(|provider| provider.address.as_ref().map(ToString::to_string))
            .unwrap_or_else(|| provider_name.to_owned())
    }

    async fn run_provider_task<T: Send + 'static>(
        &mut self,
        provider_name: &str,
        task_label: &str,
        operation: impl for<'a> FnOnce(
            &'a mut dyn ProviderOperations,
        ) -> Pin<Box<dyn Future<Output = Result<T>> + Send + 'a>>,
    ) -> Result<T> {
        let instance = self
            .providers
            .as_mut()
            .and_then(|providers| providers.get_mut(provider_name))
            .ok_or_else(|| anyhow::anyhow!("installed provider `{provider_name}` disappeared"))?
            .instance
            .as_deref_mut()
            .ok_or_else(|| anyhow::anyhow!("provider `{provider_name}` is already executing"))?;

        operation(instance)
            .await
            .with_context(|| format!("{task_label} failed"))
    }

    async fn execute_redacted(
        &mut self,
        provider_name: &str,
        operation: ResourceOperation,
        input: OperationInput,
    ) -> Result<OperationOutput> {
        let sensitive_values = sensitive_values_from_input(&input);
        self.execute_provider(provider_name, operation, input)
            .await
            .map_err(|error| {
                let error = redact_sensitive_values(&format!("{error:#}"), &sensitive_values);
                anyhow::Error::msg(error)
            })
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

    #[tracing::instrument(
        level = "debug",
        skip(self, current, desired),
        fields(
            provider = provider_name,
            resource_id = %desired.definition.address.0,
            resource_type = %desired.definition.resource_type.0
        )
    )]
    async fn provider_replacement_attributes(
        &mut self,
        provider_name: &str,
        current: ResourceState,
        desired: ResourceDefinition,
    ) -> Result<Vec<String>> {
        self.run_provider_task(provider_name, "provider planning task", move |instance| {
            instance.replacement_attributes(current, desired)
        })
        .await
    }

    #[tracing::instrument(
        level = "debug",
        skip(self, desired, resources, plan),
        fields(planned_changes = plan.changes.len())
    )]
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
                .find(|definition| definition.definition.address == change.resource_id);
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

    #[tracing::instrument(level = "debug", skip(self))]
    async fn planning_inputs(
        &mut self,
    ) -> Result<(Vec<ResourceDefinition>, Vec<ResourceState>, Plan)> {
        let desired = self.parse_configuration().await?;
        let resources = self.load_state()?;

        validate_state(&resources, &desired)?;
        let mut plan = Planner.plan(&desired, &resources)?;
        self.evaluate_replacements(&mut plan, &desired, &resources)
            .await?;

        Ok((desired, resources, plan))
    }

    #[tracing::instrument(
        level = "debug",
        skip(self, plan, desired, resources),
        fields(planned_changes = plan.changes.len())
    )]
    async fn evaluate_replacements(
        &mut self,
        plan: &mut Plan,
        desired: &[ResourceDefinition],
        resources: &[ResourceState],
    ) -> Result<()> {
        for change in &mut plan.changes {
            if !matches!(
                change.operation,
                PlannerOperations::Update | PlannerOperations::NoOp
            ) {
                continue;
            }

            let definition = desired
                .iter()
                .find(|definition| definition.definition.address == change.resource_id)
                .cloned()
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "planned change for resource `{}` has no desired definition",
                        change.resource_id.0
                    )
                })?;

            // Explicit recreation takes priority over normal planning.
            if definition.recreate {
                change.operation = PlannerOperations::Replace;
                change.replacement_attributes = vec!["<requested>".to_owned()];
                change.create_before_destroy = definition.create_before_destroy;

                tracing::debug!(
                    resource_id = %change.resource_id.0,
                    resource_type = %change.resource_type.0,
                    create_before_destroy = definition.create_before_destroy,
                    "Upgraded planned change to requested replacement"
                );

                continue;
            }

            // No provider replacement checks are needed for unchanged resources.
            if change.operation == PlannerOperations::NoOp {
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

            let schema_replacement_attributes = change
                .attribute_changes
                .iter()
                .filter(|attribute_change| {
                    self.providers
                        .as_ref()
                        .and_then(|providers| providers.get(&provider_name))
                        .and_then(|provider| {
                            provider
                                .schema
                                .resource_schemas
                                .get(&change.resource_type.0)
                        })
                        .and_then(|schema| schema.attributes.get(&attribute_change.name))
                        .is_some_and(|attribute| attribute.requires_replace)
                })
                .map(|attribute_change| attribute_change.name.clone())
                .collect::<Vec<_>>();

            let schema_requires_replacement = !schema_replacement_attributes.is_empty();

            let replacement_attributes = if schema_requires_replacement {
                schema_replacement_attributes
            } else {
                self.provider_replacement_attributes(&provider_name, current, definition)
                    .await
                    .with_context(|| {
                        format!(
                            "failed to determine whether resource `{}` requires replacement",
                            change.resource_id.0
                        )
                    })?
            };

            if !replacement_attributes.is_empty() {
                tracing::debug!(
                    resource_id = %change.resource_id.0,
                    resource_type = %change.resource_type.0,
                    schema_driven = schema_requires_replacement,
                    "Upgraded planned update to replacement"
                );

                change.operation = PlannerOperations::Replace;
                change.replacement_attributes = replacement_attributes;
            }
        }

        Ok(())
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

    fn load_state(&self) -> Result<Vec<ResourceState>> {
        crate::state::load_state(&self.project_root)
    }
}

#[derive(Clone, Copy)]
struct ReplacementContext<'a> {
    provider_name: &'a str,
    provider_label: &'a str,
    change: &'a PlannedResourceChange,
    state_path: &'a Path,
}

fn apply_desired_metadata(
    state: &mut ResourceState,
    definition: &ResourceDefinition,
    provider_label: &str,
) {
    state.sensitive_attributes = definition.definition.sensitive_attributes.clone();
    state.depends_on = definition.definition.depends_on.clone();
    state.create_before_destroy = definition.create_before_destroy;
    state.provider = Some(provider_label.to_owned());
}

fn find_state_index(
    resources: &[ResourceState],
    resource_id: &ResourceId,
    action: &str,
) -> Result<usize> {
    resources
        .iter()
        .position(|state| state.address == *resource_id)
        .ok_or_else(|| {
            anyhow::anyhow!(
                "{action} resource `{}` disappeared from state",
                resource_id.0
            )
        })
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
