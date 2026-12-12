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
    manifest::{Manifest, ProviderAddress},
    provider::Provider,
    resource::{
        OperationInput, OperationOutput, ResourceDefinition, ResourceOperation, ResourceState,
        ResourceType,
    },
    schema::ProviderSchema,
};
use strata_planner::{Plan, PlannedResourceChange, Planner, PlannerOperations};
use strata_provider_runtime::{ProviderInstance, ProviderRuntime};
use strata_provider_terraform::{
    ProviderInstance as TerraformProviderInstance, discovery::discover_providers,
};
use thiserror::Error;
use tokio::task::JoinSet;
use tracing::instrument;

pub struct Engine {
    config_engine: StarlarkEngine,
    project_root: PathBuf,
    providers: Option<BTreeMap<String, InstalledProvider>>,
    _provider_runtime: Option<ProviderRuntime>,
    discover_providers: bool,
}

#[derive(Debug, Clone)]
pub struct ApplyProgress {
    pub marker: &'static str,
    pub action: &'static str,
    pub resource_id: strata_core::resource::ResourceId,
    pub resource_type: ResourceType,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct ApplySummary {
    pub created: usize,
    pub updated: usize,
    pub deleted: usize,
}

trait ProviderOperations: Send {
    fn execute(
        &mut self,
        operation: ResourceOperation,
        input: OperationInput,
    ) -> Result<OperationOutput>;

    fn requires_replacement(
        &mut self,
        _current: &ResourceState,
        _desired: &ResourceDefinition,
    ) -> Result<bool> {
        Ok(false)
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
    fn execute(
        &mut self,
        operation: ResourceOperation,
        input: OperationInput,
    ) -> Result<OperationOutput> {
        ProviderInstance::execute(self, operation, input)
    }
}

impl ProviderOperations for TerraformProviderInstance {
    fn execute(
        &mut self,
        operation: ResourceOperation,
        input: OperationInput,
    ) -> Result<OperationOutput> {
        let sensitive_values = sensitive_values_from_input(&input);
        let result = TerraformProviderInstance::execute(self, operation, input);
        for diagnostic in self.take_diagnostics() {
            let diagnostic = redact_sensitive_values(&diagnostic, &sensitive_values);
            tracing::warn!(
                provider = %&self.installation().address,
                diagnostic = %diagnostic,
                "Terraform provider warning"
            );
        }
        result
    }

    fn requires_replacement(
        &mut self,
        current: &ResourceState,
        desired: &ResourceDefinition,
    ) -> Result<bool> {
        let sensitive_values = sensitive_values_from_input(&OperationInput::Update {
            current: current.clone(),
            desired: desired.clone(),
        });
        let result = TerraformProviderInstance::requires_replacement(self, current, desired);
        for diagnostic in self.take_diagnostics() {
            let diagnostic = redact_sensitive_values(&diagnostic, &sensitive_values);
            tracing::warn!(
                provider = %&self.installation().address,
                diagnostic = %diagnostic,
                "Terraform provider warning"
            );
        }
        result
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
    pub fn new() -> Result<Self> {
        Self::from_project_root(".")
    }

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

    #[instrument(name = "Project Initialization", err)]
    pub fn init(&self) -> Result<(), EngineError> {
        tracing::info!("Initializing Strata Project");

        if Path::new(".strata").exists() {
            return Err(EngineError::AlreadyInitialized);
        }

        tracing::debug!("Creating project directories");

        fs::create_dir_all(".strata")?;
        fs::create_dir_all(&Path::new(".strata").join("providers"))?;
        fs::create_dir_all(&Path::new(".strata").join("terraform-providers"))?;

        let state = Path::new(".strata").join("state.json");
        let main = Path::new("main.strata");
        let config = Path::new(".strata").join("config.toml");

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

    pub fn providers(&self) -> Result<Vec<ProviderInfo>> {
        list_providers(&self.project_root)
    }

    pub async fn parse_configuration(&mut self) -> Result<Vec<ResourceDefinition>> {
        self.load_providers().await?;
        self.config_engine.parse()?;
        Ok(self.config_engine.resource_definitions())
    }

    pub async fn validate(&mut self) -> Result<()> {
        let diagnostics = self.analyze_configuration(&[]).await;
        let errors = diagnostics
            .iter()
            .filter(|diagnostic| diagnostic.severity == DiagnosticSeverity::Error)
            .count();
        if errors > 0 {
            bail!("configuration validation reported {errors} errors");
        }
        Ok(())
    }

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

    async fn load_providers(&mut self) -> Result<()> {
        if self.discover_providers && self.providers.is_none() {
            let (provider_runtime, providers) = detect_providers(&self.project_root).await?;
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

    pub async fn plan(&mut self) -> Result<Plan> {
        let (_, _, plan) = self.planning_inputs().await?;
        Ok(plan)
    }

    pub async fn apply(&mut self) -> Result<ApplySummary> {
        self.apply_with_progress(|_| {}).await
    }

    pub async fn apply_with_progress(
        &mut self,
        on_success: impl FnMut(&ApplyProgress),
    ) -> Result<ApplySummary> {
        self.apply_with_progress_and_status(on_success, |_| {})
            .await
    }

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
                        let restore_input = OperationInput::Create {
                            definition: restore_definition,
                        };
                        let (restore_sensitive_attributes, restore_dependencies) =
                            match &restore_input {
                                OperationInput::Create { definition } => (
                                    definition.sensitive_attributes.clone(),
                                    definition.depends_on.clone(),
                                ),
                                _ => unreachable!("restore input is a create operation"),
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
            let desired_sensitive_attributes = match &input {
                OperationInput::Create { definition } => {
                    Some(definition.sensitive_attributes.clone())
                }
                OperationInput::Update { desired, .. } => {
                    Some(desired.sensitive_attributes.clone())
                }
                OperationInput::Delete { .. } | OperationInput::Read { .. } => None,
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
                    state.sensitive_attributes =
                        desired_sensitive_attributes.clone().unwrap_or_default();
                    state.depends_on = desired
                        .iter()
                        .find(|definition| definition.address == change.resource_id)
                        .map(|definition| definition.depends_on.clone())
                        .unwrap_or_default();
                    resources.push(state);
                    summary.created += 1;
                }
                (ResourceOperation::Update, OperationOutput::Update(mut state)) => {
                    validate_operation_state(&state, change)?;
                    state.sensitive_attributes =
                        desired_sensitive_attributes.clone().unwrap_or_default();
                    state.depends_on = desired
                        .iter()
                        .find(|definition| definition.address == change.resource_id)
                        .map(|definition| definition.depends_on.clone())
                        .unwrap_or_default();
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

        Ok(summary)
    }

    pub async fn destroy(&mut self) -> Result<usize> {
        self.destroy_with_progress(|_| {}).await
    }

    pub async fn destroy_with_progress(
        &mut self,
        on_success: impl FnMut(&ApplyProgress),
    ) -> Result<usize> {
        self.destroy_with_progress_and_status(on_success, |_| {})
            .await
    }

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
        Ok(deleted)
    }

    async fn execute_provider(
        &mut self,
        provider_name: &str,
        operation: ResourceOperation,
        input: OperationInput,
    ) -> Result<OperationOutput> {
        let mut instance = self
            .providers
            .as_mut()
            .and_then(|providers| providers.get_mut(provider_name))
            .ok_or_else(|| anyhow::anyhow!("installed provider `{provider_name}` disappeared"))?
            .instance
            .take()
            .ok_or_else(|| anyhow::anyhow!("provider `{provider_name}` is already executing"))?;
        let (returned_instance, result) = tokio::task::spawn_blocking(move || {
            let result = instance.execute(operation, input);
            (instance, result)
        })
        .await
        .context("provider operation task failed")?;
        self.providers
            .as_mut()
            .and_then(|providers| providers.get_mut(provider_name))
            .ok_or_else(|| anyhow::anyhow!("installed provider `{provider_name}` disappeared"))?
            .instance = Some(returned_instance);
        result
    }

    async fn provider_requires_replacement(
        &mut self,
        provider_name: &str,
        current: ResourceState,
        desired: ResourceDefinition,
    ) -> Result<bool> {
        let provider = self
            .providers
            .as_mut()
            .and_then(|providers| providers.get_mut(provider_name))
            .ok_or_else(|| anyhow::anyhow!("installed provider `{provider_name}` disappeared"))?;
        let mut instance = provider
            .instance
            .take()
            .ok_or_else(|| anyhow::anyhow!("provider `{provider_name}` is already executing"))?;
        let (returned_instance, result) = tokio::task::spawn_blocking(move || {
            let result = instance.requires_replacement(&current, &desired);
            (instance, result)
        })
        .await
        .context("provider planning task failed")?;
        self.providers
            .as_mut()
            .and_then(|providers| providers.get_mut(provider_name))
            .ok_or_else(|| anyhow::anyhow!("installed provider `{provider_name}` disappeared"))?
            .instance = Some(returned_instance);
        result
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
                change.operation = PlannerOperations::Replace;
            }
        }

        Ok((desired, resources, plan))
    }

    pub async fn shutdown_providers(&mut self) -> Result<()> {
        let Some(providers) = self.providers.as_mut() else {
            return Ok(());
        };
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
            bail!("failed to shut down providers: {}", errors.join("; "));
        }
        Ok(())
    }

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
            persist_state(&state_path, &state.resources)
                .context("failed to remove sensitive values from persisted state")?;
        }

        Ok(state.resources)
    }
}

#[derive(Deserialize, Serialize)]
pub struct StateFile {
    version: u32,
    #[serde(default)]
    resources: Vec<ResourceState>,
}

pub struct InstalledProvider {
    schema: ProviderSchema,
    instance: Option<Box<dyn ProviderOperations + Send>>,
}

#[derive(Serialize, Deserialize)]
pub struct ProviderInfo {
    pub address: ProviderAddress,
    pub version: String,
}

fn list_providers(root: &Path) -> Result<Vec<ProviderInfo>> {
    let providers_dir = root.join(".strata/providers");
    if providers_dir.exists() && !providers_dir.is_dir() {
        bail!(
            "provider installation path `{}` is not a directory",
            providers_dir.display()
        );
    }

    let mut providers = Vec::new();
    if providers_dir.is_dir() {
        let mut provider_dirs = fs::read_dir(&providers_dir)
            .with_context(|| format!("failed to read `{}`", providers_dir.display()))?
            .map(|entry| {
                entry.map(|entry| entry.path()).with_context(|| {
                    format!("failed to read an entry in `{}`", providers_dir.display())
                })
            })
            .collect::<Result<Vec<_>>>()?;
        provider_dirs.retain(|path| path.is_dir());
        provider_dirs.sort();

        for provider_dir in provider_dirs {
            let manifest_path = provider_dir.join("manifest.toml");
            let manifest = Manifest::from_file(&manifest_path).with_context(|| {
                format!(
                    "failed to load provider manifest `{}`",
                    manifest_path.display()
                )
            })?;
            manifest.validate().with_context(|| {
                format!("invalid provider manifest `{}`", manifest_path.display())
            })?;
            if !provider_dir.join("provider.wasm").is_file() {
                bail!(
                    "provider component `{}` is missing `provider.wasm`",
                    provider_dir.display()
                );
            }

            providers.push(ProviderInfo {
                address: manifest.address,
                version: manifest.version,
            });
        }
    }

    let mut seen_executables = std::collections::BTreeSet::new();
    for terraform_root in terraform_provider_roots(root) {
        for installation in discover_providers(&terraform_root).with_context(|| {
            format!(
                "failed to discover Terraform providers in `{}`",
                terraform_root.display()
            )
        })? {
            let executable = fs::canonicalize(&installation.executable).with_context(|| {
                format!(
                    "failed to resolve Terraform provider `{}`",
                    installation.executable.display()
                )
            })?;
            if seen_executables.insert(executable) {
                providers.push(ProviderInfo {
                    address: installation.address,
                    version: installation.version,
                });
            }
        }
    }

    providers.sort_by(|left, right| {
        (&left.address, &left.version).cmp(&(&right.address, &right.version))
    });
    Ok(providers)
}

fn terraform_provider_roots(root: &Path) -> Vec<PathBuf> {
    let mut roots = vec![
        root.join(".terraform/providers"),
        root.join(".strata/terraform-providers"),
    ];
    if let Some(paths) = std::env::var_os("STRATA_TERRAFORM_PROVIDER_DIRS") {
        roots.extend(std::env::split_paths(&paths));
    }
    roots
}

async fn detect_providers(
    root: &Path,
) -> Result<(Option<ProviderRuntime>, BTreeMap<String, InstalledProvider>)> {
    let providers_dir = root.join(".strata/providers");
    if providers_dir.exists() && !providers_dir.is_dir() {
        bail!(
            "provider installation path `{}` is not a directory",
            providers_dir.display()
        );
    }

    let mut providers = BTreeMap::new();
    let mut provider_runtime = None;
    if providers_dir.is_dir() {
        let mut provider_dirs = fs::read_dir(&providers_dir)
            .with_context(|| format!("failed to read `{}`", providers_dir.display()))?
            .map(|entry| {
                entry.map(|entry| entry.path()).with_context(|| {
                    format!("failed to read an entry in `{}`", providers_dir.display())
                })
            })
            .collect::<Result<Vec<_>>>()?;
        provider_dirs.retain(|path| path.is_dir());
        provider_dirs.sort();

        if !provider_dirs.is_empty() {
            let runtime =
                ProviderRuntime::new().context("failed to initialize provider runtime")?;
            for provider_dir in provider_dirs {
                let provider = Provider::from_dir(&provider_dir, root).with_context(|| {
                    format!("failed to load provider from `{}`", provider_dir.display())
                })?;
                let provider_name = provider.manifest.address.name.clone();
                let mut instance = runtime
                    .instantiate(provider)
                    .with_context(|| format!("failed to instantiate provider `{provider_name}`"))?;
                let schema_json = instance.get_schema().with_context(|| {
                    format!("failed to get schema from provider `{provider_name}`")
                })?;
                let schema = serde_json::from_str(&schema_json).with_context(|| {
                    format!("provider `{provider_name}` returned an invalid schema")
                })?;

                if providers
                    .insert(
                        provider_name.clone(),
                        InstalledProvider {
                            schema,
                            instance: Some(Box::new(instance)),
                        },
                    )
                    .is_some()
                {
                    bail!("multiple installed providers have the name `{provider_name}`");
                }
            }
            provider_runtime = Some(runtime);
        }
    }

    let terraform_configs = match std::env::var("STRATA_TERRAFORM_PROVIDER_CONFIGS") {
        Ok(contents) => serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(&contents)
            .context("STRATA_TERRAFORM_PROVIDER_CONFIGS must be a JSON object keyed by provider source or name")?,
        Err(std::env::VarError::NotPresent) => serde_json::Map::new(),
        Err(std::env::VarError::NotUnicode(_)) => {
            bail!("STRATA_TERRAFORM_PROVIDER_CONFIGS is not valid Unicode")
        }
    };
    let mut used_terraform_configs = std::collections::BTreeSet::new();
    let mut seen_executables = std::collections::BTreeSet::new();
    let mut terraform_launches = JoinSet::new();
    for terraform_root in terraform_provider_roots(root) {
        if !terraform_root.exists() {
            continue;
        }
        for installation in discover_providers(&terraform_root).with_context(|| {
            format!(
                "failed to discover Terraform providers in `{}`",
                terraform_root.display()
            )
        })? {
            let executable = fs::canonicalize(&installation.executable).with_context(|| {
                format!(
                    "failed to resolve Terraform provider `{}`",
                    installation.executable.display()
                )
            })?;
            if !seen_executables.insert(executable) {
                continue;
            }
            let source = installation.address.to_string();
            let name = &installation.address.name;

            let source_config = terraform_configs.get(&source);
            let name_config = terraform_configs.get(name);
            let (config_key, provider_config) = match source_config.or(name_config) {
                Some(config) => {
                    if !config.is_object() {
                        bail!(
                            "Terraform provider configuration for `{}` must be a JSON object",
                            format!(
                                "{}/{}",
                                installation.address.author, installation.address.name
                            )
                        );
                    }
                    let key = if source_config.is_some() {
                        &installation.address.to_string()
                    } else {
                        installation.address.name.as_str()
                    };
                    (Some(key.to_owned()), config.clone())
                }
                None => (None, serde_json::json!({})),
            };
            if let Some(config_key) = config_key {
                used_terraform_configs.insert(config_key);
            }
            let version = installation.version.clone();
            terraform_launches.spawn(async move {
                let mut instance =
                    TerraformProviderInstance::launch_with_config(installation, provider_config)
                        .await
                        .with_context(|| {
                            format!("failed to launch Terraform provider `{source}`")
                        })?;
                let startup_diagnostics = instance.take_diagnostics();
                Ok::<_, anyhow::Error>((source, version, instance, startup_diagnostics))
            });
        }
    }

    while let Some(result) = terraform_launches.join_next().await {
        let (source, version, instance, startup_diagnostics) =
            result.context("Terraform provider startup task failed")??;
        if !startup_diagnostics.is_empty() {
            tracing::warn!(
                provider = %source,
                diagnostic_count = startup_diagnostics.len(),
                "Terraform provider returned startup warnings"
            );
        }
        let schema = instance.schema().clone();
        let provider_key = format!(
            "terraform:{}@{}",
            source,
            if version.is_empty() {
                "unknown"
            } else {
                &version
            }
        );
        if providers
            .insert(
                provider_key.clone(),
                InstalledProvider {
                    schema,
                    instance: Some(Box::new(instance)),
                },
            )
            .is_some()
        {
            bail!("multiple installed providers have the identity `{provider_key}`");
        }
    }
    if let Some(unused_config) = terraform_configs
        .keys()
        .find(|key| !used_terraform_configs.contains(*key))
    {
        bail!(
            "Terraform provider configuration has no matching installed provider `{unused_config}`"
        );
    }

    Ok((provider_runtime, providers))
}

fn provider_for_type(
    providers: &BTreeMap<String, InstalledProvider>,
    resource_type: &ResourceType,
) -> Result<String> {
    let matches = providers
        .iter()
        .filter(|(_, provider)| {
            provider
                .schema
                .resource_schemas
                .contains_key(&resource_type.0)
        })
        .map(|(name, _)| name.clone())
        .collect::<Vec<_>>();

    match preferred_provider_name(&matches) {
        Some(name) => Ok(name.to_owned()),
        None if matches.is_empty() => bail!(
            "no installed provider supports resource type `{}`",
            resource_type.0
        ),
        None => bail!(
            "resource type `{}` is supported by multiple installed providers",
            resource_type.0
        ),
    }
}

fn provider_schemas_for_configuration(
    mut schemas: BTreeMap<String, ProviderSchema>,
) -> BTreeMap<String, ProviderSchema> {
    let mut providers_by_resource = BTreeMap::<String, Vec<String>>::new();
    for (provider_name, schema) in &schemas {
        for resource_type in schema.resource_schemas.keys() {
            providers_by_resource
                .entry(resource_type.clone())
                .or_default()
                .push(provider_name.clone());
        }
    }

    for (resource_type, provider_names) in providers_by_resource {
        if let Some(preferred) = preferred_provider_name(&provider_names).map(str::to_owned) {
            for provider_name in provider_names {
                if provider_name != preferred
                    && let Some(schema) = schemas.get_mut(&provider_name)
                {
                    schema.resource_schemas.remove(&resource_type);
                }
            }
        }
    }

    schemas
}

fn preferred_provider_name(provider_names: &[String]) -> Option<&str> {
    match provider_names {
        [provider_name] => Some(provider_name),
        _ => {
            let terraform_providers = provider_names
                .iter()
                .filter(|provider_name| provider_name.starts_with("terraform:"))
                .collect::<Vec<_>>();
            match terraform_providers.as_slice() {
                [provider_name] => Some(provider_name),
                _ => None,
            }
        }
    }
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

fn persist_state(path: &Path, resources: &[ResourceState]) -> Result<()> {
    static NEXT_TEMP_FILE: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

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
        fs::remove_file(&temp_path).with_context(|| {
            format!("failed to remove temporary state `{}`", temp_path.display())
        })?;
    }
    result
}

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
