
use anyhow::{Context, Result, anyhow, bail};
use starlark::{
    environment::{FrozenModule, Globals, GlobalsBuilder, Module},
    eval::{Evaluator, ReturnFileLoader},
    starlark_module, starlark_simple_value,
    syntax::{AstModule, Dialect},
    values::{
        FrozenHeapName, Heap, StarlarkValue, Value, ValueLike as _, dict::DictRef, list::ListRef,
        none::NoneType, starlark_value,
    },
};
use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet, HashMap},
    fs,
    path::{Path, PathBuf},
    sync::{Arc, RwLock},
};
use strata_core::{
    resource::{ResourceAttributes, ResourceDefinition, ResourceId, ResourceType},
    schema::ProviderSchema,
};

use crate::{
    structs::{
        DataValue, DataValueKind, DataValueState, DiagnosticSeverity, LocatedStarlarkError,
        ProviderContext, SensitiveString, SourceRange, ValidationDiagnostic,
    }, utils::{
        collect_config_errors, diagnostic_from_error, diagnostic_from_eval, display_module_path, find_provider_by_name, find_provider_for_data_source, find_provider_for_resource, is_relative_within_root, provider_context, read_environment, record_or_return_error, resolve_path, validate_config,
    },
};

pub mod structs;
pub mod utils;

#[starlark_value(type = "sensitive_string")]
impl<'v> StarlarkValue<'v> for SensitiveString {
    fn add(&self, rhs: Value<'v>, heap: Heap<'v>) -> Option<starlark::Result<Value<'v>>> {
        let rhs = if let Some(rhs) = rhs.unpack_str() {
            rhs.to_owned()
        } else {
            rhs.downcast_ref::<Self>()?.0.clone()
        };

        Some(Ok(heap.alloc(Self(format!("{}{rhs}", self.0)))))
    }

    fn radd(&self, lhs: Value<'v>, heap: Heap<'v>) -> Option<starlark::Result<Value<'v>>> {
        let lhs = lhs.unpack_str()?;
        Some(Ok(heap.alloc(Self(format!("{lhs}{}", self.0)))))
    }
}

starlark_simple_value!(SensitiveString);

#[starlark_module]
fn strata_globals(builder: &mut GlobalsBuilder) {
    fn data_source<'v>(
        #[starlark(require = pos)] ty: String,
        #[starlark(require = pos)] name: String,
        #[starlark(require = pos)] config: DictRef<'v>,
        #[starlark(default = NoneType)] depends_on: Value<'v>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<NoneType> {
        let context = provider_context(eval)?;

        let result = (|| -> anyhow::Result<()> {
            let provider = find_provider_for_data_source(context.providers, &ty)?;
            let schema = &provider.data_source_schemas[&ty];

            let (attributes, sensitive_attributes, attribute_references) =
                validate_config(config, schema, eval.heap())?;

            let dependencies = utils::parse_dependencies(depends_on)?;
            let address = format!("{}.{name}", &ty);

            let owned_ty: String = ty.clone();

            let definition = ResourceDefinition {
                address: ResourceId(address.clone()),
                resource_type: ResourceType(owned_ty),
                attributes,
                attribute_references,
                create_before_destroy: false,
                recreate: false,
                depends_on: dependencies,
                sensitive_attributes,
            };

            let mut sources = context
                .data_sources
                .try_borrow_mut()
                .map_err(|_| anyhow!("Data source registry is already borrowed."))?;

            if sources.contains_key(&address) {
                bail!("Duplicate data source address `{address}`.");
            }

            sources.insert(address.clone(), definition);
            drop(sources);

            context.known_data_sources.borrow_mut().insert(address.clone());

            context
                .declared_data_sources
                .write()
                .map_err(|_| anyhow!("Declared data source registry is poisoned."))?
                .insert(address.clone());

            tracing::debug!(
                address = %address,
                "Registered data source"
            );

            Ok(())
        })();

        if let Err(error) = &result {
            tracing::warn!(
                data_source_type = %ty,
                name = %name,
                error = %error,
                "Failed to register data source"
            );
        }

        record_or_return_error(eval, context.diagnostics, result)
    }

    fn provider<'v>(
        #[starlark(require = pos)] name: String,
        #[starlark(require = pos)] config: DictRef<'v>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<NoneType> {
        let context = provider_context(eval)?;

        let result = (|| -> anyhow::Result<()> {
            let provider_name = find_provider_by_name(context.providers, &name)?;

            let mut values = serde_json::Map::new();

            for (key, value) in config.iter() {
                let key = key
                    .unpack_str()
                    .ok_or_else(|| anyhow!("Provider configuration keys must be strings."))?;

                if values.contains_key(key) {
                    bail!("Duplicate provider configuration key `{key}`.");
                }

                let value = value.to_json_value().map_err(|_| {
                    anyhow!("Provider configuration attribute `{key}` is not JSON-compatible.")
                })?;

                values.insert(key.to_owned(), value);
            }

            let config = serde_json::Value::Object(values);
            let attribute_count = config.as_object().map_or(0, |values| values.len());

            let mut configs = context
                .provider_configs
                .try_borrow_mut()
                .map_err(|_| anyhow!("Provider configuration registry is already borrowed."))?;

            if configs.contains_key(&provider_name) {
                bail!("Provider `{provider_name}` is already configured.");
            }

            configs.insert(provider_name.clone(), config);

            tracing::debug!(
                provider = %provider_name,
                attributes = attribute_count,
                "Registered provider configuration"
            );

            Ok(())
        })();

        if let Err(error) = &result {
            tracing::warn!(
                provider = %name,
                error = %error,
                "Failed to register provider configuration"
            );
        }

        record_or_return_error(eval, context.diagnostics, result)
    }

    fn resource<'v>(
        #[starlark(require = pos)] ty: String,
        #[starlark(require = pos)] name: String,
        #[starlark(require = pos)] config: DictRef<'v>,
        #[starlark(default = NoneType)] depends_on: Value<'v>,
        #[starlark(default = false)] create_before_destroy: bool,
        #[starlark(default = false)] recreate: bool,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<NoneType> {
        let context = provider_context(eval)?;

        let result = (|| -> anyhow::Result<()> {
            let provider = find_provider_for_resource(context.providers, &ty)?;
            let schema = &provider.resource_schemas[&ty];

            let (attributes, sensitive_attributes, attribute_references) =
                if context.collect_only {
                    (ResourceAttributes::new(), BTreeSet::new(), Vec::new())
                } else if context.diagnostics.is_some() {
                    let (attributes, sensitive_attributes, attribute_references, errors) =
                        collect_config_errors(config, schema, eval.heap());

                    if !errors.is_empty() {
                        if let Some(diagnostics) = context.diagnostics {
                            diagnostics.borrow_mut().extend(errors.into_iter().map(
                                |message| {
                                    diagnostic_from_eval(
                                        eval,
                                        DiagnosticSeverity::Error,
                                        message,
                                    )
                                },
                            ));
                        }

                        tracing::debug!(
                            resource_type = %ty,
                            name = %name,
                            "Skipped resource registration due to configuration errors"
                        );

                        return Ok(());
                    }

                    (attributes, sensitive_attributes, attribute_references)
                } else {
                    validate_config(config, schema, eval.heap())?
                };

            let address = format!("{}.{name}", &ty);

            let depends_on = if depends_on.is_none() {
                Vec::new()
            } else {
                let list = ListRef::from_value(depends_on)
                    .ok_or_else(|| anyhow!("`depends_on` must be a list of resource addresses."))?;

                list.iter()
                    .map(|value| {
                        value
                            .unpack_str()
                            .map(|address| ResourceId(address.to_owned()))
                            .ok_or_else(|| {
                                anyhow!("`depends_on` entries must be resource addresses.")
                            })
                    })
                    .collect::<anyhow::Result<Vec<_>>>()?
            };

            let dependency_count = depends_on.len();

            let owned_ty: String = ty.clone();

            let definition = ResourceDefinition {
                address: ResourceId(address.clone()),
                resource_type: ResourceType(owned_ty),
                attributes,
                attribute_references,
                create_before_destroy,
                recreate,
                depends_on,
                sensitive_attributes,
            };

            let mut resources = context
                .resources
                .try_borrow_mut()
                .map_err(|_| anyhow!("Resource registry is already mutably borrowed."))?;

            if resources.contains_key(&address) {
                bail!("Duplicate resource address `{address}`.");
            }

            resources.insert(address.clone(), definition);
            drop(resources);

            context
                .declared_resources
                .write()
                .map_err(|_| anyhow!("Declared resource registry is poisoned."))?
                .insert(address.clone());

            tracing::debug!(
                address = %address,
                create_before_destroy,
                recreate,
                dependencies = dependency_count,
                "Registered resource"
            );

            Ok(())
        })();

        if let Err(error) = &result {
            tracing::warn!(
                resource_type = %ty,
                name = %name,
                error = %error,
                "Failed to register resource"
            );
        }

        record_or_return_error(eval, context.diagnostics, result)
    }

    fn file<'v>(
        #[starlark(require = pos)] path: String,
        #[starlark(require = pos)] content: String,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<NoneType> {
        let context = provider_context(eval)?;

        let result = (|| -> anyhow::Result<()> {
            let relative = Path::new(&path);

            if path.is_empty() || !is_relative_within_root(relative) {
                bail!("Generated file path `{path}` must stay within the project root.");
            }

            let destination = context.root.join(relative);

            let mut ancestor = destination.as_path();

            while !ancestor.exists() {
                ancestor = ancestor
                    .parent()
                    .ok_or_else(|| anyhow!("Invalid generated file path `{path}`."))?;
            }

            let resolved = fs::canonicalize(ancestor)
                .with_context(|| format!("Failed to resolve generated file path `{path}`."))?;

            if !resolved.starts_with(context.root) {
                bail!("Generated file path `{path}` must stay within the project root.");
            }

            let mut files = context
                .generated_files
                .try_borrow_mut()
                .map_err(|_| anyhow!("Generated file registry is already borrowed."))?;

            if files.contains_key(relative) {
                bail!("Generated file `{path}` is already declared.");
            }

            let content_length = content.len();

            files.insert(relative.to_path_buf(), content);

            tracing::debug!(
                path = %path,
                content_bytes = content_length,
                "Registered generated file"
            );

            Ok(())
        })();

        if let Err(error) = &result {
            tracing::warn!(
                path = %path,
                error = %error,
                "Failed to register generated file"
            );
        }

        record_or_return_error(eval, context.diagnostics, result)
    }

    fn template<'v>(
        #[starlark(require = pos)] source: String,
        #[starlark(require = pos)] variables: DictRef<'v>,
    ) -> anyhow::Result<String> {
        let mut values = serde_json::Map::new();

        for (key, value) in variables.iter() {
            let key = key
                .unpack_str()
                .ok_or_else(|| anyhow!("Template variable names must be strings."))?;

            let value = value.to_json_value().map_err(|error| {
                anyhow!("Template variable `{key}` is not JSON-compatible: {error}")
            })?;

            values.insert(key.to_owned(), value);
        }

        let context = tera::Context::from_serialize(&values)
            .context("Failed to construct template context.")?;

        tera::Tera::one_off(&source, &context, false).context("Failed to render template.")
    }

    fn env(#[starlark(require = pos)] name: String) -> anyhow::Result<String> {
        read_environment(&name)
    }

    fn secret(#[starlark(require = pos)] name: String) -> anyhow::Result<SensitiveString> {
        read_environment(&name).map(SensitiveString)
    }
}

/// Evaluates `.strata` Starlark modules against installed provider schemas and collects
/// declared resources, provider configurations, and generated files.
#[derive(Debug)]
pub struct StarlarkEngine {
    globals: Globals,
    root: PathBuf,
    providers: BTreeMap<String, ProviderSchema>,
    resources: RefCell<BTreeMap<String, ResourceDefinition>>,
    data_sources: RefCell<BTreeMap<String, ResourceDefinition>>,
    known_data_sources: RefCell<BTreeSet<String>>,
    data_source_results: RefCell<BTreeMap<String, serde_json::Value>>,
    resource_results: RefCell<BTreeMap<String, serde_json::Value>>,
    collect_only: std::cell::Cell<bool>,
    provider_configs: RefCell<BTreeMap<String, serde_json::Value>>,
    generated_files: RefCell<BTreeMap<PathBuf, String>>,
    declared_resources: Arc<RwLock<BTreeSet<String>>>,
    declared_data_sources: Arc<RwLock<BTreeSet<String>>>,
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

    /// Creates an engine rooted at `.` with preloaded `providers`.
    pub fn with_providers(providers: BTreeMap<String, ProviderSchema>) -> Self {
        Self::with_root_and_providers(".", providers)
    }

    /// Creates an engine rooted at `root` and registers Strata's built-in Starlark globals.
    pub fn with_root_and_providers(
        root: impl Into<PathBuf>,
        providers: BTreeMap<String, ProviderSchema>,
    ) -> Self {
        let globals = GlobalsBuilder::standard().with(strata_globals).build();
        let root = root.into();

        tracing::debug!(
            root = %root.display(),
            providers = providers.len(),
            "Initialized Starlark engine"
        );

        Self {
            root,
            globals,
            providers,
            generated_files: RefCell::new(BTreeMap::new()),
            provider_configs: RefCell::new(BTreeMap::new()),
            resources: RefCell::new(BTreeMap::new()),
            data_sources: RefCell::new(BTreeMap::new()),
            known_data_sources: RefCell::new(BTreeSet::new()),
            data_source_results: RefCell::new(BTreeMap::new()),
            resource_results: RefCell::new(BTreeMap::new()),
            collect_only: std::cell::Cell::new(false),
            declared_data_sources: Arc::new(RwLock::new(BTreeSet::new())),
            declared_resources: Arc::new(RwLock::new(BTreeSet::new())),
        }
    }

    pub fn set_resource_results(&self, results: BTreeMap<String, serde_json::Value>) {
        let count = results.len();
        *self.resource_results.borrow_mut() = results;

        tracing::debug!(
            results = count,
            "Updated resource results"
        );
    }

    /// Returns a snapshot of all resources registered by the last evaluation.
    pub fn resource_definitions(&self) -> Vec<ResourceDefinition> {
        self.resources.borrow().values().cloned().collect()
    }

    pub fn data_source_definitions(&self) -> Vec<ResourceDefinition> {
        self.data_sources.borrow().values().cloned().collect()
    }

    /// Collects data-source declarations without requiring resolved results.
    #[tracing::instrument(level = "debug", skip(self))]
    pub fn collect_data_sources(&self) -> Result<()> {
        tracing::debug!("Starting data-source collection");

        let previous = self.collect_only.replace(true);
        let result = self.parse().map(|_| ());
        self.collect_only.set(previous);

        match &result {
            Ok(()) => tracing::debug!(
                data_sources = self.known_data_sources.borrow().len(),
                "Completed data-source collection"
            ),
            Err(error) => tracing::warn!(
                error = %error,
                "Data-source collection failed"
            ),
        }

        result
    }

    pub fn set_data_source_results(&self, results: BTreeMap<String, serde_json::Value>) {
        let count = results.len();
        *self.data_source_results.borrow_mut() = results;

        tracing::debug!(
            results = count,
            "Updated data-source results"
        );
    }

    /// Parses and evaluates `main.strata` under the project root.
    pub fn parse(&self) -> Result<FrozenModule> {
        self.parse_file("main.strata")
    }

    fn reset_state(&self) -> Result<()> {
        let mut declared_resources = self
            .declared_resources
            .write()
            .map_err(|_| anyhow!("Declared resource registry is poisoned."))?;

        let mut declared_data_sources = self
            .declared_data_sources
            .write()
            .map_err(|_| anyhow!("Declared data source registry is poisoned."))?;

        let previous_resources = self.resources.borrow().len();
        let previous_data_sources = self.data_sources.borrow().len();
        let previous_providers = self.provider_configs.borrow().len();
        let previous_files = self.generated_files.borrow().len();

        self.resources.borrow_mut().clear();
        self.data_sources.borrow_mut().clear();
        self.known_data_sources.borrow_mut().clear();
        self.provider_configs.borrow_mut().clear();
        self.generated_files.borrow_mut().clear();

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

    pub fn provider_configurations(&self) -> BTreeMap<String, serde_json::Value> {
        self.provider_configs.borrow().clone()
    }

    /// Parses and evaluates `path` relative to the project root, failing on the first error.
    #[tracing::instrument(
        level = "debug",
        skip(self, path),
        fields(entry = %path.as_ref().display())
    )]
    pub fn parse_file(&self, path: impl AsRef<Path>) -> Result<FrozenModule> {
        let root = fs::canonicalize(&self.root)
            .with_context(|| format!("failed to resolve project root `{}`", self.root.display()))?;

        let entry = resolve_path(&root, path.as_ref())?;

        tracing::info!(
            entry = %display_module_path(&root, &entry),
            "Starting Starlark evaluation"
        );

        self.reset_state()?;

        let data_source_results = self.data_source_results.borrow();
        let resource_results = self.resource_results.borrow();

        let context = ProviderContext {
            root: &root,
            providers: &self.providers,
            resources: &self.resources,
            data_sources: &self.data_sources,
            known_data_sources: &self.known_data_sources,
            data_source_results: &data_source_results,
            resource_results: &resource_results,
            collect_only: self.collect_only.get(),
            provider_configs: &self.provider_configs,
            generated_files: &self.generated_files,
            declared_data_sources: Arc::clone(&self.declared_data_sources),
            declared_resources: Arc::clone(&self.declared_resources),
            diagnostics: None,
        };

        let result = self.evaluate_module(
            &root,
            &entry,
            &context,
            &mut Vec::new(),
            &mut HashMap::new(),
            None,
        );

        let module = match result {
            Ok(module) => module,
            Err(error) => {
                tracing::error!(
                    entry = %display_module_path(&root, &entry),
                    error = %error,
                    "Starlark evaluation failed"
                );

                return Err(error);
            }
        };

        tracing::info!(
            resources = self.resources.borrow().len(),
            data_sources = self.data_sources.borrow().len(),
            provider_configs = self.provider_configs.borrow().len(),
            generated_files = self.generated_files.borrow().len(),
            "Completed Starlark evaluation"
        );

        Ok(module)
    }

    /// Evaluates `path` in diagnostic-collection mode, optionally substituting `source` from memory.
    pub fn analyze_file(
        &self,
        path: impl AsRef<Path>,
        source: Option<&str>,
    ) -> Vec<ValidationDiagnostic> {
        let source_override = source.map(|source| (path.as_ref().to_path_buf(), source.to_owned()));
        self.analyze_file_with_sources(path.as_ref(), source_override.as_slice())
    }

    /// Evaluates `path` and its `load()` dependencies using unsaved in-memory `sources` overrides,
    /// accumulating schema and evaluation errors instead of aborting on the first global call failure.
    #[tracing::instrument(
        level = "debug",
        skip(self, path, sources),
        fields(entry = %path.as_ref().display(), overlay_count = sources.len())
    )]
    pub fn analyze_file_with_sources(
        &self,
        path: impl AsRef<Path>,
        sources: &[(PathBuf, String)],
    ) -> Vec<ValidationDiagnostic> {
        let mut diagnostics = Vec::new();

        let root = match fs::canonicalize(&self.root) {
            Ok(root) => root,
            Err(error) => {
                tracing::error!(
                    root = %self.root.display(),
                    error = %error,
                    "Failed to resolve project root during analysis"
                );

                diagnostics.push(ValidationDiagnostic {
                    file: path.as_ref().to_path_buf(),
                    range: SourceRange::default(),
                    severity: DiagnosticSeverity::Error,
                    message: format!(
                        "failed to resolve project root `{}`: {error}",
                        self.root.display()
                    ),
                });

                return diagnostics;
            }
        };

        let entry = match resolve_path(&root, path.as_ref()) {
            Ok(entry) => entry,
            Err(error) => {
                tracing::warn!(
                    entry = %path.as_ref().display(),
                    error = %error,
                    "Invalid Starlark analysis entry"
                );

                diagnostics.push(ValidationDiagnostic {
                    file: path.as_ref().to_path_buf(),
                    range: SourceRange::default(),
                    severity: DiagnosticSeverity::Error,
                    message: error.to_string(),
                });

                return diagnostics;
            }
        };

        if let Err(error) = self.reset_state() {
            tracing::error!(
                error = %error,
                "Failed to reset engine state before analysis"
            );

            diagnostics.push(ValidationDiagnostic {
                file: path.as_ref().to_path_buf(),
                range: SourceRange::default(),
                severity: DiagnosticSeverity::Error,
                message: error.to_string(),
            });

            return diagnostics;
        }

        let data_source_results = self.data_source_results.borrow();
        let resource_results = self.resource_results.borrow();
        let collector = RefCell::new(Vec::new());

        let context = ProviderContext {
            root: &root,
            providers: &self.providers,
            resources: &self.resources,
            data_sources: &self.data_sources,
            known_data_sources: &self.known_data_sources,
            data_source_results: &data_source_results,
            resource_results: &resource_results,
            collect_only: self.collect_only.get(),
            provider_configs: &self.provider_configs,
            generated_files: &self.generated_files,
            declared_data_sources: Arc::clone(&self.declared_data_sources),
            declared_resources: Arc::clone(&self.declared_resources),
            diagnostics: Some(&collector),
        };

        let mut overrides = BTreeMap::new();

        for (file, source) in sources {
            match resolve_path(&root, file) {
                Ok(file) => {
                    tracing::trace!(
                        file = %display_module_path(&root, &file),
                        "Registered in-memory source override"
                    );

                    overrides.insert(file, source.clone());
                }
                Err(error) => {
                    tracing::warn!(
                        file = %file.display(),
                        error = %error,
                        "Rejected source override"
                    );

                    diagnostics.push(ValidationDiagnostic {
                        file: file.clone(),
                        range: SourceRange::default(),
                        severity: DiagnosticSeverity::Error,
                        message: error.to_string(),
                    });
                }
            }
        }

        tracing::debug!(
            entry = %display_module_path(&root, &entry),
            overrides = overrides.len(),
            "Starting Starlark configuration analysis"
        );

        let mut active = Vec::new();
        let mut cache = HashMap::new();

        if let Err(error) = self.evaluate_module(
            &root,
            &entry,
            &context,
            &mut active,
            &mut cache,
            Some(&overrides),
        ) {
            tracing::warn!(
                entry = %display_module_path(&root, &entry),
                error = %error,
                "Starlark analysis evaluation failed"
            );

            diagnostics.push(diagnostic_from_error(&error, path.as_ref()));
        }

        diagnostics.extend(collector.into_inner());

        let error_count = diagnostics
            .iter()
            .filter(|diagnostic| diagnostic.severity == DiagnosticSeverity::Error)
            .count();

        let warning_count = diagnostics
            .iter()
            .filter(|diagnostic| diagnostic.severity == DiagnosticSeverity::Warning)
            .count();

        tracing::info!(
            diagnostics = diagnostics.len(),
            errors = error_count,
            warnings = warning_count,
            resources = self.resources.borrow().len(),
            data_sources = self.data_sources.borrow().len(),
            "Completed Starlark configuration analysis"
        );

        diagnostics
    }

    fn evaluate_module(
        &self,
        root: &Path,
        path: &Path,
        context: &ProviderContext<'_>,
        active: &mut Vec<PathBuf>,
        cache: &mut HashMap<PathBuf, FrozenModule>,
        overrides: Option<&BTreeMap<PathBuf, String>>,
    ) -> Result<FrozenModule> {
        let display_path = display_module_path(root, path);

        if let Some(module) = cache.get(path) {
            tracing::trace!(
                module = %display_path,
                "Starlark module cache hit"
            );

            return Ok(module.clone());
        }

        if let Some(cycle_start) = active.iter().position(|active_path| active_path == path) {
            let mut cycle = active[cycle_start..]
                .iter()
                .map(|path| display_module_path(root, path))
                .collect::<Vec<_>>();

            cycle.push(display_path.clone());

            let cycle_display = cycle.join(" -> ");

            tracing::warn!(
                module = %display_path,
                cycle = %cycle_display,
                "Detected cyclic Starlark module load"
            );

            bail!("cyclic Starlark module load: {cycle_display}");
        }

        tracing::trace!(
            module = %display_path,
            depth = active.len(),
            "Loading Starlark module"
        );

        active.push(path.to_path_buf());

        let result = self.evaluate_module_inner(root, path, context, active, cache, overrides);

        active.pop();

        let module = match result {
            Ok(module) => module,
            Err(error) => {
                tracing::debug!(
                    module = %display_path,
                    error = %error,
                    "Failed to evaluate Starlark module"
                );

                return Err(error);
            }
        };

        cache.insert(path.to_path_buf(), module.clone());

        tracing::trace!(
            module = %display_path,
            cached_modules = cache.len(),
            "Cached Starlark module"
        );

        Ok(module)
    }

    fn evaluate_module_inner(
        &self,
        root: &Path,
        path: &Path,
        context: &ProviderContext<'_>,
        active: &mut Vec<PathBuf>,
        cache: &mut HashMap<PathBuf, FrozenModule>,
        overrides: Option<&BTreeMap<PathBuf, String>>,
    ) -> Result<FrozenModule> {
        let source = match overrides.and_then(|overrides| overrides.get(path)) {
            Some(source) => {
                tracing::trace!(
                    module = %display_module_path(root, path),
                    "Using in-memory Starlark source"
                );

                source.clone()
            }
            None => fs::read_to_string(path)
                .with_context(|| format!("failed to read Starlark module `{}`", path.display()))?,
        };

        let display_path = display_module_path(root, path);

        tracing::trace!(
            module = %display_path,
            source_bytes = source.len(),
            "Parsing Starlark module"
        );

        let ast = AstModule::parse(&display_path, source, &Dialect::Standard)
            .map_err(|error| anyhow::Error::new(LocatedStarlarkError::new(error)))?;

        let mut modules = Vec::new();

        for load in ast.loads() {
            tracing::trace!(
                module = %display_path,
                dependency = %load.module_id,
                "Resolving Starlark load"
            );

            let loaded_path = resolve_path(root, Path::new(load.module_id)).map_err(|error| {
                if context.diagnostics.is_some() {
                    anyhow::Error::new(LocatedStarlarkError::at_span(
                        &load.span,
                        error.to_string(),
                    ))
                } else {
                    error
                }
            })?;

            let loaded_module =
                self.evaluate_module(root, &loaded_path, context, active, cache, overrides)?;

            modules.push((load.module_id.to_owned(), loaded_module));
        }

        let dependency_count = modules.len();

        let modules = modules
            .iter()
            .map(|(name, module)| (name.as_str(), module))
            .collect();

        let loader = ReturnFileLoader { modules: &modules };

        tracing::trace!(
            module = %display_path,
            dependencies = dependency_count,
            "Evaluating Starlark module"
        );

        Module::with_temp_heap(|module| -> starlark::Result<FrozenModule> {
            let heap = module.heap();
            let mut schema_types = BTreeMap::<String, Vec<String>>::new();

            for provider in context.providers.values() {
                for (ty, schema) in &provider.resource_schemas {
                    schema_types
                        .entry(ty.clone())
                        .or_insert_with(|| schema.attributes.keys().cloned().collect());
                }

                for (ty, schema) in &provider.data_source_schemas {
                    schema_types
                        .entry(ty.clone())
                        .or_insert_with(|| schema.attributes.keys().cloned().collect());
                }
            }

            let data_source_results: BTreeMap<String, String> = context
                .data_source_results
                .iter()
                .map(|(key, value)| (key.clone(), value.to_string()))
                .collect();

            let resource_results: BTreeMap<String, String> = context
                .resource_results
                .iter()
                .map(|(key, value)| (key.clone(), value.to_string()))
                .collect();

            let declared_resource_count = context
                .declared_resources
                .read()
                .map(|registry| registry.len())
                .unwrap_or_default();

            let declared_data_source_count = context
                .declared_data_sources
                .read()
                .map(|registry| registry.len())
                .unwrap_or_default();

            tracing::trace!(
                module = %display_path,
                schema_types = schema_types.len(),
                declared_resources = declared_resource_count,
                declared_data_sources = declared_data_source_count,
                resource_results = resource_results.len(),
                data_source_results = data_source_results.len(),
                "Prepared Starlark evaluation context"
            );

            let state = Arc::new(DataValueState {
                schema_types: schema_types.clone(),
                declared_data_sources: Arc::clone(&context.declared_data_sources),
                declared_resources: Arc::clone(&context.declared_resources),
                data_source_results,
                resource_results,
                collect_only: context.collect_only,
            });

            for ty in schema_types.keys() {
                module.set(
                    ty,
                    heap.alloc(DataValue {
                        state: Arc::clone(&state),
                        kind: DataValueKind::Type(ty.clone()),
                    }),
                );
            }

            {
                let mut evaluator = Evaluator::new(&module);

                evaluator.set_loader(&loader);
                evaluator.extra = Some(context);

                evaluator.eval_module(ast, &self.globals)?;
            }

            Ok(module.freeze_named(FrozenHeapName::User(Box::new(display_path)))?)
        })
        .map_err(|error| anyhow::Error::new(LocatedStarlarkError::new(error)))
        .context("failed to evaluate Starlark module")
    }
}

impl Default for StarlarkEngine {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests;
