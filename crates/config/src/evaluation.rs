use std::{
    cell::RefCell,
    collections::{BTreeMap, HashMap},
    fs,
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::{Context, Result, bail};
use starlark::{
    environment::{FrozenModule, Module},
    eval::{Evaluator, ReturnFileLoader},
    syntax::{AstModule, Dialect},
    values::FrozenHeapName,
};

use super::{
    engine::StarlarkEngine,
    structs::{
        DataValue, DataValueKind, DataValueState, DiagnosticSeverity, LocatedStarlarkError,
        ProviderContext, SourceRange, ValidationDiagnostic,
    },
    utils::{diagnostic_from_error, display_module_path, resolve_path},
};

/// Parses and evaluates an entry module using the engine's configured providers.
pub(super) fn parse_file(engine: &StarlarkEngine, path: &Path) -> Result<FrozenModule> {
    let root = fs::canonicalize(&engine.root)
        .with_context(|| format!("failed to resolve project root `{}`", engine.root.display()))?;

    let entry = resolve_path(&root, path)?;

    tracing::info!(
        entry = %display_module_path(&root, &entry),
        "Starting Starlark evaluation"
    );

    engine.reset_state()?;

    let data_source_results = engine.data_source_results.borrow();
    let resource_results = engine.resource_results.borrow();

    let context = ProviderContext {
        root: &root,
        providers: &engine.providers,
        resources: &engine.resources,
        data_sources: &engine.data_sources,
        known_data_sources: &engine.known_data_sources,
        data_source_results: &data_source_results,
        resource_results: &resource_results,
        collect_only: engine.collect_only.get(),
        provider_configs: &engine.provider_configs,
        generated_files: &engine.generated_files,
        declared_data_sources: Arc::clone(&engine.declared_data_sources),
        declared_resources: Arc::clone(&engine.declared_resources),
        diagnostics: None,
    };

    let module = evaluate_module(
        engine,
        &root,
        &entry,
        &context,
        &mut Vec::new(),
        &mut HashMap::new(),
        None,
    )
    .map_err(|error| {
        tracing::error!(
            entry = %display_module_path(&root, &entry),
            error = %error,
            "Starlark evaluation failed"
        );

        error
    })?;

    tracing::info!(
        resources = engine.resources.borrow().len(),
        data_sources = engine.data_sources.borrow().len(),
        provider_configs = engine.provider_configs.borrow().len(),
        generated_files = engine.generated_files.borrow().len(),
        "Completed Starlark evaluation"
    );

    Ok(module)
}

/// Evaluates an entry module while collecting validation and evaluation diagnostics.
pub(super) fn analyze_file_with_sources(
    engine: &StarlarkEngine,
    path: &Path,
    sources: &[(PathBuf, String)],
) -> Vec<ValidationDiagnostic> {
    let mut diagnostics = Vec::new();

    let root = match fs::canonicalize(&engine.root) {
        Ok(root) => root,
        Err(error) => {
            diagnostics.push(ValidationDiagnostic {
                file: path.to_path_buf(),
                range: SourceRange::default(),
                severity: DiagnosticSeverity::Error,
                message: format!(
                    "failed to resolve project root `{}`: {error}",
                    engine.root.display()
                ),
            });

            return diagnostics;
        }
    };

    let entry = match resolve_path(&root, path) {
        Ok(entry) => entry,
        Err(error) => {
            diagnostics.push(ValidationDiagnostic {
                file: path.to_path_buf(),
                range: SourceRange::default(),
                severity: DiagnosticSeverity::Error,
                message: error.to_string(),
            });

            return diagnostics;
        }
    };

    if let Err(error) = engine.reset_state() {
        diagnostics.push(ValidationDiagnostic {
            file: path.to_path_buf(),
            range: SourceRange::default(),
            severity: DiagnosticSeverity::Error,
            message: error.to_string(),
        });

        return diagnostics;
    }

    let data_source_results = engine.data_source_results.borrow();
    let resource_results = engine.resource_results.borrow();
    let collector = RefCell::new(Vec::new());

    let context = ProviderContext {
        root: &root,
        providers: &engine.providers,
        resources: &engine.resources,
        data_sources: &engine.data_sources,
        known_data_sources: &engine.known_data_sources,
        data_source_results: &data_source_results,
        resource_results: &resource_results,
        collect_only: engine.collect_only.get(),
        provider_configs: &engine.provider_configs,
        generated_files: &engine.generated_files,
        declared_data_sources: Arc::clone(&engine.declared_data_sources),
        declared_resources: Arc::clone(&engine.declared_resources),
        diagnostics: Some(&collector),
    };

    let mut overrides = BTreeMap::new();

    for (file, source) in sources {
        match resolve_path(&root, file) {
            Ok(file) => {
                overrides.insert(file, source.clone());
            }
            Err(error) => {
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

    if let Err(error) = evaluate_module(
        engine,
        &root,
        &entry,
        &context,
        &mut Vec::new(),
        &mut HashMap::new(),
        Some(&overrides),
    ) {
        diagnostics.push(diagnostic_from_error(&error, path));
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
        resources = engine.resources.borrow().len(),
        data_sources = engine.data_sources.borrow().len(),
        "Completed Starlark configuration analysis"
    );

    diagnostics
}

/// Loads a module once, detects recursive `load()` cycles, and caches successful results.
fn evaluate_module(
    engine: &StarlarkEngine,
    root: &Path,
    path: &Path,
    context: &ProviderContext<'_>,
    active: &mut Vec<PathBuf>,
    cache: &mut HashMap<PathBuf, FrozenModule>,
    overrides: Option<&BTreeMap<PathBuf, String>>,
) -> Result<FrozenModule> {
    if let Some(module) = cache.get(path) {
        tracing::trace!(
            module = %display_module_path(root, path),
            "Starlark module cache hit"
        );

        return Ok(module.clone());
    }

    if let Some(cycle_start) = active.iter().position(|active_path| active_path == path) {
        let mut cycle = active[cycle_start..]
            .iter()
            .map(|path| display_module_path(root, path))
            .collect::<Vec<_>>();

        cycle.push(display_module_path(root, path));

        bail!("cyclic Starlark module load: {}", cycle.join(" -> "));
    }

    let display_path = display_module_path(root, path);

    tracing::trace!(
        module = %display_path,
        depth = active.len(),
        "Loading Starlark module"
    );

    active.push(path.to_path_buf());

    let result = evaluate_module_inner(engine, root, path, context, active, cache, overrides);

    // The stack must be restored for both successful and failed evaluations.
    active.pop();

    let module = result.map_err(|error| {
        tracing::debug!(
            module = %display_path,
            error = %error,
            "Failed to evaluate Starlark module"
        );

        error
    })?;

    cache.insert(path.to_path_buf(), module.clone());

    tracing::trace!(
        module = %display_path,
        cached_modules = cache.len(),
        "Cached Starlark module"
    );

    Ok(module)
}

/// Parses a module, recursively loads its dependencies, and evaluates its Starlark code.
fn evaluate_module_inner(
    engine: &StarlarkEngine,
    root: &Path,
    path: &Path,
    context: &ProviderContext<'_>,
    active: &mut Vec<PathBuf>,
    cache: &mut HashMap<PathBuf, FrozenModule>,
    overrides: Option<&BTreeMap<PathBuf, String>>,
) -> Result<FrozenModule> {
    let source = match overrides.and_then(|overrides| overrides.get(path)) {
        Some(source) => source.clone(),
        None => fs::read_to_string(path)
            .with_context(|| format!("failed to read Starlark module `{}`", path.display()))?,
    };

    let display_path = display_module_path(root, path);

    let ast = AstModule::parse(&display_path, source, &Dialect::Standard)
        .map_err(|error| anyhow::Error::new(LocatedStarlarkError::new(error)))?;

    let mut loaded_modules = Vec::new();

    for load in ast.loads() {
        let loaded_path = resolve_path(root, Path::new(load.module_id)).map_err(|error| {
            if context.diagnostics.is_some() {
                anyhow::Error::new(LocatedStarlarkError::at_span(&load.span, error.to_string()))
            } else {
                error
            }
        })?;

        let loaded_module = evaluate_module(
            engine,
            root,
            &loaded_path,
            context,
            active,
            cache,
            overrides,
        )?;

        loaded_modules.push((load.module_id.to_owned(), loaded_module));
    }

    let modules = loaded_modules
        .iter()
        .map(|(name, module)| (name.as_str(), module))
        .collect::<HashMap<_, _>>();

    let loader = ReturnFileLoader { modules: &modules };

    tracing::trace!(
        module = %display_path,
        dependencies = loaded_modules.len(),
        "Evaluating Starlark module"
    );

    Module::with_temp_heap(|module| -> starlark::Result<FrozenModule> {
        let heap = module.heap();
        let schema_types = collect_schema_types(context);

        let data_source_results = context
            .data_source_results
            .iter()
            .map(|(key, value)| (key.clone(), value.to_string()))
            .collect();

        let resource_results = context
            .resource_results
            .iter()
            .map(|(key, value)| (key.clone(), value.to_string()))
            .collect();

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
            evaluator.eval_module(ast, &engine.globals)?;
        }

        Ok(module.freeze_named(FrozenHeapName::User(Box::new(display_path)))?)
    })
    .map_err(|error| anyhow::Error::new(LocatedStarlarkError::new(error)))
    .context("failed to evaluate Starlark module")
}

/// Builds the type-name lookup exposed to Starlark from installed provider schemas.
fn collect_schema_types(context: &ProviderContext<'_>) -> BTreeMap<String, Vec<String>> {
    let mut types = BTreeMap::new();

    for provider in context.providers.values() {
        for (ty, schema) in &provider.resource_schemas {
            types
                .entry(ty.clone())
                .or_insert_with(|| schema.attributes.keys().cloned().collect());
        }

        for (ty, schema) in &provider.data_source_schemas {
            types
                .entry(ty.clone())
                .or_insert_with(|| schema.attributes.keys().cloned().collect());
        }
    }

    types
}
