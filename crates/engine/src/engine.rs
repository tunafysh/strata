use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
};
use strata_config::StarlarkEngine;
use strata_core::{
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

trait ProviderOperations {
    fn execute(
        &mut self,
        operation: ResourceOperation,
        input: OperationInput,
    ) -> Result<OperationOutput>;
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
                provider = %self.installation().source,
                diagnostic = %diagnostic,
                "Terraform provider warning"
            );
        }
        result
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

    fn from_project_root(root: impl AsRef<Path>) -> Result<Self> {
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

        fs::create_dir_all(".strata/providers")?;

        let state = Path::new(".strata").join("state.json");
        let config = Path::new("main.strata");

        if !state.exists() {
            fs::write(state, "{\n\t\"version\": 1\n}")?;
        }

        if !config.exists() {
            fs::write(config, "")?;
        }

        tracing::info!("Project initialized");

        Ok(())
    }

    pub fn parse_configuration(&mut self) -> Result<Vec<ResourceDefinition>> {
        self.load_providers()?;
        self.config_engine.parse()?;
        Ok(self.config_engine.resource_definitions())
    }

    fn load_providers(&mut self) -> Result<()> {
        if self.discover_providers && self.providers.is_none() {
            let (provider_runtime, providers) = detect_providers(&self.project_root)?;
            let provider_schemas = providers
                .iter()
                .map(|(name, provider)| (name.clone(), provider.schema.clone()))
                .collect();

            self.config_engine = StarlarkEngine::with_root_and_providers(
                self.project_root.clone(),
                provider_schemas,
            );
            self.providers = Some(providers);
            self._provider_runtime = provider_runtime;
        }

        Ok(())
    }

    pub fn plan(&mut self) -> Result<Plan> {
        let (_, _, plan) = self.planning_inputs()?;
        Ok(plan)
    }

    pub fn apply(&mut self) -> Result<ApplySummary> {
        self.apply_with_progress(|_| {})
    }

    pub fn apply_with_progress(
        &mut self,
        mut on_success: impl FnMut(&ApplyProgress),
    ) -> Result<ApplySummary> {
        let (desired, mut resources, plan) = self.planning_inputs()?;
        let plan = self.execution_plan(&desired, &resources, plan)?;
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
                    && state.sensitive_attributes != definition.sensitive_attributes
                {
                    state.sensitive_attributes = definition.sensitive_attributes.clone();
                    persist_state(&state_path, &resources).with_context(|| {
                        format!(
                            "failed to persist sensitivity metadata for resource `{}`",
                            change.resource_id.0
                        )
                    })?;
                }
                continue;
            }

            let operation = match change.operation {
                PlannerOperations::Create => ResourceOperation::Create,
                PlannerOperations::Update => ResourceOperation::Update,
                PlannerOperations::Delete => ResourceOperation::Delete,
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
                .providers
                .as_mut()
                .and_then(|providers| providers.get_mut(provider_name))
                .ok_or_else(|| {
                    anyhow::anyhow!("installed provider `{provider_name}` disappeared")
                })?
                .instance
                .execute(operation, input)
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
                    resources.push(state);
                    summary.created += 1;
                }
                (ResourceOperation::Update, OperationOutput::Update(mut state)) => {
                    validate_operation_state(&state, change)?;
                    state.sensitive_attributes =
                        desired_sensitive_attributes.clone().unwrap_or_default();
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

    pub fn destroy(&mut self) -> Result<usize> {
        self.destroy_with_progress(|_| {})
    }

    pub fn destroy_with_progress(
        &mut self,
        mut on_success: impl FnMut(&ApplyProgress),
    ) -> Result<usize> {
        let state_path = self.project_root.join(".strata/state.json");
        let mut resources = self.load_state()?;
        validate_state(&resources, &[])?;
        if resources.is_empty() {
            return Ok(0);
        }

        self.load_providers()?;
        let plan = Planner.plan(&[], &resources);
        let plan = self.execution_plan(&[], &resources, plan)?;
        let mut deleted = 0;

        for planned in plan.changes {
            let change = &planned.change;
            let provider_name = planned
                .provider
                .as_deref()
                .ok_or_else(|| anyhow::anyhow!("planned delete has no provider"))?;
            let input = planned
                .input
                .ok_or_else(|| anyhow::anyhow!("planned delete has no provider input"))?;
            let sensitive_values = sensitive_values_from_input(&input);
            let output = self
                .providers
                .as_mut()
                .and_then(|providers| providers.get_mut(provider_name))
                .ok_or_else(|| anyhow::anyhow!("installed provider `{provider_name}` disappeared"))?
                .instance
                .execute(ResourceOperation::Delete, input)
                .map_err(|error| {
                    let error = redact_sensitive_values(&format!("{error:#}"), &sensitive_values);
                    anyhow::Error::msg(error).context(format!(
                        "failed to destroy resource `{}` using provider `{provider_name}`",
                        change.resource_id.0
                    ))
                })?;

            if output != OperationOutput::Delete {
                bail!(
                    "provider `{provider_name}` returned an unexpected output for deleting resource `{}`",
                    change.resource_id.0
                );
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

        Ok(deleted)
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
                PlannerOperations::Update => OperationInput::Update {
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

    fn planning_inputs(&mut self) -> Result<(Vec<ResourceDefinition>, Vec<ResourceState>, Plan)> {
        let desired = self.parse_configuration()?;
        let resources = self.load_state()?;

        validate_state(&resources, &desired)?;
        let plan = Planner.plan(&desired, &resources);

        Ok((desired, resources, plan))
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

        Ok(state.resources)
    }
}

#[derive(Deserialize, Serialize)]
struct StateFile {
    version: u32,
    #[serde(default)]
    resources: Vec<ResourceState>,
}

struct InstalledProvider {
    schema: ProviderSchema,
    instance: Box<dyn ProviderOperations>,
}

fn detect_providers(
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
                let provider_name = provider.manifest.name.clone();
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
                            instance: Box::new(instance),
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

    let mut terraform_roots = vec![
        root.join(".terraform/providers"),
        root.join(".strata/terraform-providers"),
    ];
    if let Some(paths) = std::env::var_os("STRATA_TERRAFORM_PROVIDER_DIRS") {
        terraform_roots.extend(std::env::split_paths(&paths));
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
    for terraform_root in terraform_roots {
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
            let source_config = terraform_configs.get(&installation.source);
            let name_config = terraform_configs.get(&installation.name);
            if installation.source != installation.name
                && source_config.is_some()
                && name_config.is_some()
            {
                bail!(
                    "Terraform provider `{}` has configuration entries for both its source and name",
                    installation.source
                );
            }
            let (config_key, provider_config) = match source_config.or(name_config) {
                Some(config) => {
                    if !config.is_object() {
                        bail!(
                            "Terraform provider configuration for `{}` must be a JSON object",
                            installation.source
                        );
                    }
                    let key = if source_config.is_some() {
                        installation.source.as_str()
                    } else {
                        installation.name.as_str()
                    };
                    (Some(key.to_owned()), config.clone())
                }
                None => (None, serde_json::json!({})),
            };
            if let Some(config_key) = config_key {
                used_terraform_configs.insert(config_key);
            }
            let mut instance = TerraformProviderInstance::launch_with_config(
                installation.clone(),
                provider_config,
            )
            .with_context(|| {
                format!(
                    "failed to launch Terraform provider `{}`",
                    installation.source
                )
            })?;
            let startup_diagnostics = instance.take_diagnostics();
            if !startup_diagnostics.is_empty() {
                tracing::warn!(
                    provider = %installation.source,
                    diagnostic_count = startup_diagnostics.len(),
                    "Terraform provider returned startup warnings"
                );
            }
            let schema = instance.schema().clone();
            let provider_key = format!(
                "terraform:{}@{}",
                installation.source,
                if installation.version.is_empty() {
                    "unknown"
                } else {
                    &installation.version
                }
            );
            if providers
                .insert(
                    provider_key.clone(),
                    InstalledProvider {
                        schema,
                        instance: Box::new(instance),
                    },
                )
                .is_some()
            {
                bail!("multiple installed providers have the identity `{provider_key}`");
            }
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
    let mut matches = providers.iter().filter(|(_, provider)| {
        provider
            .schema
            .resource_schemas
            .contains_key(&resource_type.0)
    });
    let (name, _) = matches.next().ok_or_else(|| {
        anyhow::anyhow!(
            "no installed provider supports resource type `{}`",
            resource_type.0
        )
    })?;
    if matches.next().is_some() {
        bail!(
            "resource type `{}` is supported by multiple installed providers",
            resource_type.0
        );
    }
    Ok(name.clone())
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
    }
    Ok(())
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

    let contents = serde_json::to_vec_pretty(&StateFile {
        version: 1,
        resources: resources.to_vec(),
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
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::{
        path::PathBuf,
        sync::{Arc, Mutex},
    };
    use strata_core::resource::{ResourceId, ResourceType};

    static NEXT_TEST_DIR: AtomicUsize = AtomicUsize::new(0);

    struct TestProject(PathBuf);

    impl TestProject {
        fn new() -> Self {
            let id = NEXT_TEST_DIR.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir()
                .join(format!("strata-engine-test-{}-{id}", std::process::id()));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TestProject {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).unwrap();
        }
    }

    #[derive(Clone)]
    struct MockProvider {
        calls: Arc<Mutex<Vec<(ResourceOperation, String)>>>,
        fail_on: Option<String>,
    }

    impl ProviderOperations for MockProvider {
        fn execute(
            &mut self,
            operation: ResourceOperation,
            input: OperationInput,
        ) -> Result<OperationOutput> {
            let address = match &input {
                OperationInput::Create { definition } => definition.address.0.clone(),
                OperationInput::Update { desired, .. } => desired.address.0.clone(),
                OperationInput::Delete { state } => state.address.0.clone(),
                OperationInput::Read { address } => address.0.clone(),
            };
            self.calls
                .lock()
                .unwrap()
                .push((operation, address.clone()));
            if self.fail_on.as_deref() == Some(address.as_str()) {
                let sensitive_value = match &input {
                    OperationInput::Create { definition } => definition
                        .sensitive_attributes
                        .iter()
                        .find_map(|name| definition.attributes.get(name)),
                    OperationInput::Update { desired, .. } => desired
                        .sensitive_attributes
                        .iter()
                        .find_map(|name| desired.attributes.get(name)),
                    OperationInput::Delete { state } => state
                        .sensitive_attributes
                        .iter()
                        .find_map(|name| state.attributes.get(name)),
                    OperationInput::Read { .. } => None,
                };
                if let Some(value) = sensitive_value {
                    bail!("mock provider failure: {value}");
                }
                bail!("mock provider failure");
            }

            match (operation, input) {
                (ResourceOperation::Create, OperationInput::Create { definition }) => {
                    let mut attributes = definition.attributes;
                    attributes.insert("provider_result".to_owned(), serde_json::json!("created"));
                    Ok(OperationOutput::Create(ResourceState {
                        address: definition.address,
                        resource_type: definition.resource_type,
                        attributes,
                        sensitive_attributes: definition.sensitive_attributes,
                        provider_metadata: Default::default(),
                    }))
                }
                (ResourceOperation::Update, OperationInput::Update { desired, .. }) => {
                    let mut attributes = desired.attributes;
                    attributes.insert("provider_result".to_owned(), serde_json::json!("updated"));
                    Ok(OperationOutput::Update(ResourceState {
                        address: desired.address,
                        resource_type: desired.resource_type,
                        attributes,
                        sensitive_attributes: desired.sensitive_attributes,
                        provider_metadata: Default::default(),
                    }))
                }
                (ResourceOperation::Delete, OperationInput::Delete { .. }) => {
                    Ok(OperationOutput::Delete)
                }
                _ => bail!("unexpected mock operation input"),
            }
        }
    }

    fn apply_test_engine(
        project: &TestProject,
        configuration: &str,
        resources: Vec<ResourceState>,
        fail_on: Option<&str>,
    ) -> (Engine, Arc<Mutex<Vec<(ResourceOperation, String)>>>) {
        fs::create_dir_all(project.0.join(".strata")).unwrap();
        fs::write(project.0.join("main.strata"), configuration).unwrap();
        fs::write(
            project.0.join(".strata/state.json"),
            serde_json::to_string(&StateFile {
                version: 1,
                resources,
            })
            .unwrap(),
        )
        .unwrap();

        let schema: ProviderSchema = serde_json::from_value(serde_json::json!({
            "resource_schemas": {
                "thing": {
                    "attributes": {
                        "value": {"type": "string", "required": true}
                    }
                }
            }
        }))
        .unwrap();
        let calls = Arc::new(Mutex::new(Vec::new()));
        let provider = InstalledProvider {
            schema: schema.clone(),
            instance: Box::new(MockProvider {
                calls: calls.clone(),
                fail_on: fail_on.map(str::to_owned),
            }),
        };
        let engine = Engine {
            config_engine: StarlarkEngine::with_root_and_providers(
                &project.0,
                BTreeMap::from([("test".to_owned(), schema)]),
            ),
            project_root: fs::canonicalize(&project.0).unwrap(),
            providers: Some(BTreeMap::from([("test".to_owned(), provider)])),
            _provider_runtime: None,
            discover_providers: false,
        };

        (engine, calls)
    }

    fn resource_state(address: &str, value: &str) -> ResourceState {
        ResourceState {
            address: ResourceId(address.to_owned()),
            resource_type: ResourceType("thing".to_owned()),
            attributes: serde_json::from_value(serde_json::json!({"value": value})).unwrap(),
            sensitive_attributes: Default::default(),
            provider_metadata: Default::default(),
        }
    }

    fn resource_state_with_result(address: &str, value: &str, result: &str) -> ResourceState {
        let mut state = resource_state(address, value);
        state
            .attributes
            .insert("provider_result".to_owned(), serde_json::json!(result));
        state
    }

    fn persisted_resources(project: &TestProject) -> Vec<ResourceState> {
        let state: StateFile =
            serde_json::from_slice(&fs::read(project.0.join(".strata/state.json")).unwrap())
                .unwrap();
        state.resources
    }

    #[test]
    fn parse_configuration_returns_resource_definitions() {
        let project = TestProject::new();
        fs::write(
            project.0.join("main.strata"),
            r#"resource("bucket", "demo", {"name": "demo-bucket"})"#,
        )
        .unwrap();
        let providers = BTreeMap::from([(
            "storage".to_owned(),
            serde_json::from_value(serde_json::json!({
                "resource_schemas": {
                    "bucket": {
                        "attributes": {
                            "name": {"type": "string", "required": true}
                        }
                    }
                }
            }))
            .unwrap(),
        )]);
        let mut engine = Engine {
            config_engine: StarlarkEngine::with_root_and_providers(&project.0, providers),
            project_root: project.0.clone(),
            providers: None,
            _provider_runtime: None,
            discover_providers: false,
        };

        let desired_state = engine.parse_configuration().unwrap();

        assert_eq!(desired_state.len(), 1);
        assert_eq!(
            desired_state[0].address,
            ResourceId("bucket.demo".to_owned())
        );
        assert_eq!(
            desired_state[0].resource_type,
            ResourceType("bucket".to_owned())
        );
        assert_eq!(
            desired_state[0].attributes["name"],
            serde_json::json!("demo-bucket")
        );
    }

    #[test]
    fn provider_discovery_returns_empty_when_no_providers_are_installed() {
        let project = TestProject::new();

        assert!(detect_providers(&project.0).unwrap().1.is_empty());
    }

    #[test]
    fn engine_creation_defers_provider_instantiation_until_configuration_is_parsed() {
        let project = TestProject::new();
        let provider_dir = project.0.join(".strata/providers/unused");
        fs::create_dir_all(&provider_dir).unwrap();
        fs::write(
            provider_dir.join("manifest.toml"),
            r#"
name = "unused"
version = "0.1.0"
api_version = "0.1.0"

[capabilities]
filesystem = false
network = false
environment = false
process = false
"#,
        )
        .unwrap();
        fs::write(provider_dir.join("provider.wasm"), "not wasm").unwrap();
        fs::write(project.0.join("main.strata"), "").unwrap();

        let mut engine = Engine::from_project_root(&project.0).unwrap();

        assert!(engine.providers.is_none());
        assert!(!provider_dir.join("data").exists());
        let error = engine.parse_configuration().unwrap_err();
        assert!(format!("{error:#}").contains("failed to compile provider WASM"));
        assert!(provider_dir.join("data").exists());
    }

    #[test]
    fn plan_uses_desired_configuration_and_current_state() {
        let project = TestProject::new();
        fs::create_dir_all(project.0.join(".strata")).unwrap();
        fs::write(
            project.0.join("main.strata"),
            r#"resource("bucket", "demo", {"name": "new"})"#,
        )
        .unwrap();
        fs::write(
            project.0.join(".strata/state.json"),
            serde_json::json!({
                "version": 1,
                "resources": [
                    {
                        "address": "bucket.demo",
                        "resource_type": "bucket",
                        "attributes": {"name": "old"}
                    },
                    {
                        "address": "bucket.old",
                        "resource_type": "bucket",
                        "attributes": {"name": "stale"}
                    }
                ]
            })
            .to_string(),
        )
        .unwrap();
        let providers = BTreeMap::from([(
            "storage".to_owned(),
            serde_json::from_value(serde_json::json!({
                "resource_schemas": {
                    "bucket": {
                        "attributes": {
                            "name": {"type": "string", "required": true}
                        }
                    }
                }
            }))
            .unwrap(),
        )]);
        let mut engine = Engine {
            config_engine: StarlarkEngine::with_root_and_providers(&project.0, providers),
            project_root: project.0.clone(),
            providers: None,
            _provider_runtime: None,
            discover_providers: false,
        };

        let plan = engine.plan().unwrap();

        assert_eq!(plan.changes.len(), 2);
        assert_eq!(
            plan.changes[0].operation,
            strata_planner::PlannerOperations::Update
        );
        assert_eq!(
            plan.changes[0].attribute_changes[0].current,
            Some(serde_json::json!("old"))
        );
        assert_eq!(
            plan.changes[0].attribute_changes[0].desired,
            Some(serde_json::json!("new"))
        );
        assert_eq!(
            plan.changes[1].operation,
            strata_planner::PlannerOperations::Delete
        );
        assert_eq!(plan.changes[1].resource_id.0, "bucket.old");
    }

    #[test]
    fn plan_handles_initialized_project_with_no_resources() {
        let project = TestProject::new();
        fs::create_dir_all(project.0.join(".strata")).unwrap();
        fs::write(project.0.join("main.strata"), "").unwrap();
        fs::write(project.0.join(".strata/state.json"), r#"{"version":1}"#).unwrap();
        let mut engine = Engine {
            config_engine: StarlarkEngine::with_root(&project.0),
            project_root: project.0.clone(),
            providers: None,
            _provider_runtime: None,
            discover_providers: false,
        };

        let plan = engine.plan().unwrap();

        assert!(plan.changes.is_empty());
    }

    #[test]
    fn apply_creates_resource_and_persists_provider_state() {
        let project = TestProject::new();
        let (mut engine, calls) = apply_test_engine(
            &project,
            r#"resource("thing", "created", {"value": "new"})"#,
            Vec::new(),
            None,
        );

        assert_eq!(engine.plan().unwrap().changes.len(), 1);
        let summary = engine.apply().unwrap();

        assert_eq!(summary.created, 1);
        assert_eq!(
            persisted_resources(&project),
            vec![resource_state_with_result(
                "thing.created",
                "new",
                "created"
            )]
        );
        assert_eq!(
            *calls.lock().unwrap(),
            vec![(ResourceOperation::Create, "thing.created".to_owned())]
        );
    }

    #[test]
    fn apply_passes_sensitive_values_to_provider_and_persists_metadata() {
        let project = TestProject::new();
        let expected = std::env::var("CARGO_MANIFEST_DIR").unwrap();
        let configuration = r#"
resource("thing", "secret", {
    "value": "prefix-" + secret("CARGO_MANIFEST_DIR"),
})
"#;
        let (mut engine, calls) = apply_test_engine(&project, configuration, vec![], None);

        engine.apply().unwrap();

        assert_eq!(
            calls.lock().unwrap().as_slice(),
            &[(ResourceOperation::Create, "thing.secret".to_owned())]
        );
        let state = persisted_resources(&project);
        assert!(
            state.len() == 1
                && state[0].attributes["value"] == format!("prefix-{expected}")
                && state[0].sensitive_attributes.contains("value"),
            "provider did not receive and persist the original sensitive value"
        );
        assert!(
            !format!("{:?}", state[0]).contains(&expected),
            "resource state debug output exposed a sensitive value"
        );
    }

    #[test]
    fn apply_redacts_sensitive_values_from_provider_errors() {
        let project = TestProject::new();
        let expected = std::env::var("CARGO_MANIFEST_DIR").unwrap();
        let configuration = r#"
resource("thing", "secret", {
    "value": "prefix-" + secret("CARGO_MANIFEST_DIR"),
})
"#;
        let (mut engine, _) =
            apply_test_engine(&project, configuration, vec![], Some("thing.secret"));

        let error = engine.apply().unwrap_err();
        let message = format!("{error:#}");

        assert!(message.contains("failed to execute Create"));
        assert!(message.contains("thing.secret"));
        assert!(
            !message.contains(&expected),
            "provider error exposed a sensitive value"
        );
        assert!(persisted_resources(&project).is_empty());
    }

    #[test]
    fn apply_persists_sensitivity_metadata_for_noop_resources() {
        let project = TestProject::new();
        let expected = std::env::var("CARGO_MANIFEST_DIR").unwrap();
        let configuration = r#"
resource("thing", "same", {
    "value": secret("CARGO_MANIFEST_DIR"),
})
"#;
        let (mut engine, calls) = apply_test_engine(
            &project,
            configuration,
            vec![resource_state("thing.same", &expected)],
            None,
        );

        engine.apply().unwrap();

        assert!(calls.lock().unwrap().is_empty());
        assert!(
            persisted_resources(&project)[0]
                .sensitive_attributes
                .contains("value")
        );
    }

    #[test]
    fn apply_updates_existing_resource_state() {
        let project = TestProject::new();
        let (mut engine, calls) = apply_test_engine(
            &project,
            r#"resource("thing", "existing", {"value": "new"})"#,
            vec![resource_state("thing.existing", "old")],
            None,
        );

        let summary = engine.apply().unwrap();

        assert_eq!(summary.updated, 1);
        assert_eq!(
            persisted_resources(&project),
            vec![resource_state_with_result(
                "thing.existing",
                "new",
                "updated"
            )]
        );
        assert_eq!(
            *calls.lock().unwrap(),
            vec![(ResourceOperation::Update, "thing.existing".to_owned())]
        );
    }

    #[test]
    fn apply_deletes_resource_and_removes_it_from_state() {
        let project = TestProject::new();
        let (mut engine, calls) =
            apply_test_engine(&project, "", vec![resource_state("thing.old", "old")], None);

        let summary = engine.apply().unwrap();

        assert_eq!(summary.deleted, 1);
        assert!(persisted_resources(&project).is_empty());
        assert_eq!(
            *calls.lock().unwrap(),
            vec![(ResourceOperation::Delete, "thing.old".to_owned())]
        );
    }

    #[test]
    fn destroy_deletes_tracked_resources_without_parsing_configuration() {
        let project = TestProject::new();
        let resources = vec![
            resource_state("thing.first", "first"),
            resource_state("thing.second", "second"),
        ];
        let (mut engine, calls) = apply_test_engine(&project, "resource(", resources, None);
        let mut progress = Vec::new();

        let destroyed = engine
            .destroy_with_progress(|entry| progress.push(entry.clone()))
            .unwrap();

        assert_eq!(destroyed, 2);
        assert!(persisted_resources(&project).is_empty());
        assert_eq!(
            *calls.lock().unwrap(),
            vec![
                (ResourceOperation::Delete, "thing.first".to_owned()),
                (ResourceOperation::Delete, "thing.second".to_owned())
            ]
        );
        assert_eq!(progress.len(), 2);
        assert!(progress.iter().all(|entry| entry.action == "destroyed"));
    }

    #[test]
    fn destroy_preserves_state_after_a_later_provider_failure() {
        let project = TestProject::new();
        let (mut engine, calls) = apply_test_engine(
            &project,
            "",
            vec![
                resource_state("thing.first", "first"),
                resource_state("thing.second", "second"),
            ],
            Some("thing.second"),
        );

        let error = engine.destroy().unwrap_err();

        assert!(format!("{error:#}").contains("failed to destroy resource `thing.second`"));
        assert_eq!(
            persisted_resources(&project),
            vec![resource_state("thing.second", "second")]
        );
        assert_eq!(
            *calls.lock().unwrap(),
            vec![
                (ResourceOperation::Delete, "thing.first".to_owned()),
                (ResourceOperation::Delete, "thing.second".to_owned())
            ]
        );
    }

    #[test]
    fn apply_does_not_invoke_provider_for_noop_resources() {
        let project = TestProject::new();
        let (mut engine, calls) = apply_test_engine(
            &project,
            r#"resource("thing", "same", {"value": "same"})"#,
            vec![resource_state("thing.same", "same")],
            None,
        );
        let state_path = project.0.join(".strata/state.json");
        let original_state = fs::read(&state_path).unwrap();

        let summary = engine.apply().unwrap();

        assert_eq!(summary, ApplySummary::default());
        assert!(calls.lock().unwrap().is_empty());
        assert_eq!(fs::read(state_path).unwrap(), original_state);
    }

    #[test]
    fn provider_failure_does_not_corrupt_persisted_state() {
        let project = TestProject::new();
        let (mut engine, _) = apply_test_engine(
            &project,
            r#"resource("thing", "existing", {"value": "new"})"#,
            vec![resource_state("thing.existing", "old")],
            Some("thing.existing"),
        );
        let state_path = project.0.join(".strata/state.json");
        let original_state = fs::read(&state_path).unwrap();

        let error = engine.apply().unwrap_err();

        assert!(format!("{error:#}").contains("failed to execute Update"));
        assert!(format!("{error:#}").contains("thing.existing"));
        assert_eq!(fs::read(state_path).unwrap(), original_state);
    }

    #[test]
    fn apply_preserves_successful_operations_when_a_later_operation_fails() {
        let project = TestProject::new();
        let (mut engine, _) = apply_test_engine(
            &project,
            r#"
resource("thing", "first", {"value": "first"})
resource("thing", "second", {"value": "second"})
"#,
            Vec::new(),
            Some("thing.second"),
        );

        let error = engine.apply().unwrap_err();

        assert!(format!("{error:#}").contains("thing.second"));
        assert_eq!(
            persisted_resources(&project),
            vec![resource_state_with_result(
                "thing.first",
                "first",
                "created"
            )]
        );
    }
}
