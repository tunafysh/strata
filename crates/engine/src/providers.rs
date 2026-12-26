use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use strata_core::{
    manifest::{Manifest, ProviderAddress},
    provider::Provider,
    resource::ResourceType,
    schema::ProviderSchema,
};
use strata_provider_runtime::ProviderRuntime;
use strata_provider_terraform::{
    ProviderInstance as TerraformProviderInstance, discovery::discover_providers,
};
use tokio::task::JoinSet;

use super::ProviderOperations;

/// Loaded provider entry holding its translated schema and active runtime instance.
pub struct InstalledProvider {
    pub(super) address: Option<ProviderAddress>,
    pub(super) schema: ProviderSchema,
    pub(super) instance: Option<Box<dyn ProviderOperations + Send>>,
}

/// Summary metadata for an installed WASM or Terraform provider.
#[derive(Debug, Serialize, Deserialize)]
pub struct ProviderInfo {
    pub address: ProviderAddress,
    pub version: String,
}

#[tracing::instrument(level = "debug", skip(root))]
pub(super) fn list_providers(root: &Path) -> Result<Vec<ProviderInfo>> {
    let mut providers = read_strata_provider_manifests(root)?
        .into_iter()
        .map(|(_, manifest)| ProviderInfo {
            address: manifest.address,
            version: manifest.version,
        })
        .collect::<Vec<_>>();

    let mut seen_executables = BTreeSet::new();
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

enum ProviderQuery {
    Name(String),
    AuthorName(String, String),
    Full(ProviderAddress),
}

impl ProviderQuery {
    fn parse(query: &str) -> Result<Self> {
        if query.is_empty() || query.contains('\\') || query.chars().any(char::is_whitespace) {
            bail!(
                "invalid provider address `{query}`; expected `name`, `namespace/name`, or `registry/namespace/name`"
            );
        }
        let segments: Vec<&str> = query.split('/').collect();
        if segments.is_empty()
            || segments.len() > 3
            || segments
                .iter()
                .any(|segment| segment.is_empty() || *segment == "." || *segment == "..")
        {
            bail!(
                "invalid provider address `{query}`; expected `name`, `namespace/name`, or `registry/namespace/name`"
            );
        }
        match segments.as_slice() {
            [name] => Ok(Self::Name((*name).to_owned())),
            [author, name] => Ok(Self::AuthorName((*author).to_owned(), (*name).to_owned())),
            [registry, author, name] => Ok(Self::Full(ProviderAddress {
                registry: (*registry).to_owned(),
                author: (*author).to_owned(),
                name: (*name).to_owned(),
            })),
            _ => unreachable!(),
        }
    }

    fn matches(&self, address: &ProviderAddress) -> bool {
        match self {
            Self::Name(name) => address.name == *name,
            Self::AuthorName(author, name) => address.author == *author && address.name == *name,
            Self::Full(requested) => address == requested,
        }
    }
}

#[tracing::instrument(level = "info", skip(root), fields(provider = query))]
pub(super) fn remove_provider(root: &Path, query: &str) -> Result<ProviderInfo> {
    let parsed_query = ProviderQuery::parse(query)?;
    let mut matches = find_matching_installations(root, &parsed_query)?;
    if matches.is_empty() {
        bail!("provider `{query}` is not installed in this project");
    }
    if matches.len() != 1 {
        bail!(
            "provider `{query}` matches multiple installations; use its full registry/namespace/name address"
        );
    }
    let (runtime_root, installation, info) = matches.remove(0);
    remove_provider_dir(&runtime_root, &installation, info)
}

fn find_matching_installations(
    root: &Path,
    parsed_query: &ProviderQuery,
) -> Result<Vec<(PathBuf, PathBuf, ProviderInfo)>> {
    let mut matches = Vec::<(PathBuf, PathBuf, ProviderInfo)>::new();
    let wasm_root = root.join(".strata/providers");
    for (directory, manifest) in read_strata_provider_manifests(root)? {
        if !parsed_query.matches(&manifest.address) {
            continue;
        }
        matches.push((
            wasm_root.clone(),
            directory,
            ProviderInfo {
                address: manifest.address,
                version: manifest.version,
            },
        ));
    }
    let terraform_root = root.join(".strata/terraform-providers");
    for installation in discover_providers(&terraform_root)? {
        if !parsed_query.matches(&installation.address) {
            continue;
        }
        if let Some(directory) = installation.executable.parent() {
            matches.push((
                terraform_root.clone(),
                directory.to_path_buf(),
                ProviderInfo {
                    address: installation.address,
                    version: installation.version,
                },
            ));
        }
    }
    matches.sort_by(|left, right| left.1.cmp(&right.1));
    matches.dedup_by(|left, right| left.1 == right.1);
    Ok(matches)
}

fn remove_provider_dir(
    runtime_root: &Path,
    installation: &Path,
    info: ProviderInfo,
) -> Result<ProviderInfo> {
    let runtime_root = fs::canonicalize(runtime_root).with_context(|| {
        format!(
            "failed to resolve provider runtime root `{}`",
            runtime_root.display()
        )
    })?;
    let installation = fs::canonicalize(installation).with_context(|| {
        format!(
            "failed to resolve provider installation `{}`",
            installation.display()
        )
    })?;
    if installation == runtime_root || !installation.starts_with(&runtime_root) {
        bail!(
            "refusing to remove provider installation outside `{}`",
            runtime_root.display()
        );
    }
    let parent = installation
        .parent()
        .context("provider installation has no parent directory")?;
    let staged = parent.join(format!(
        ".provider-delete-{}-{}",
        std::process::id(),
        info.address.name
    ));
    if staged.exists() {
        bail!(
            "temporary provider removal path already exists: `{}`",
            staged.display()
        );
    }
    tracing::debug!(
        provider = %info.address,
        version = %info.version,
        "Staging provider installation for removal"
    );
    fs::rename(&installation, &staged)
        .with_context(|| format!("failed to stage provider `{}` for removal", info.address))?;
    if let Err(error) = fs::remove_dir_all(&staged) {
        let rollback = fs::rename(&staged, &installation);
        tracing::error!(
            provider = %info.address,
            rollback_ok = rollback.is_ok(),
            error = %error,
            "Failed to remove staged provider directory"
        );
        return Err(error).with_context(|| {
            format!(
                "failed to remove provider `{}`; rollback {}",
                info.address,
                if rollback.is_ok() {
                    "restored the installation"
                } else {
                    "also failed, installation is quarantined"
                }
            )
        });
    }
    prune_empty_ancestors(parent, &runtime_root);
    tracing::info!(
        provider = %info.address,
        version = %info.version,
        "Removed provider installation"
    );
    Ok(info)
}

fn prune_empty_ancestors(mut dir: &Path, stop_at: &Path) {
    while dir != stop_at && dir.starts_with(stop_at) {
        if fs::remove_dir(dir).is_err() {
            break;
        }
        let Some(parent) = dir.parent() else {
            break;
        };
        dir = parent;
    }
}

#[tracing::instrument(level = "debug", skip(root))]
pub(super) async fn detect_providers(
    root: &Path,
) -> Result<(Option<ProviderRuntime>, BTreeMap<String, InstalledProvider>)> {
    let (provider_runtime, mut providers) = load_wasm_providers(root).await?;
    launch_terraform_providers(root, &mut providers).await?;
    Ok((provider_runtime, providers))
}

#[tracing::instrument(level = "debug", skip(root))]
async fn load_wasm_providers(
    root: &Path,
) -> Result<(Option<ProviderRuntime>, BTreeMap<String, InstalledProvider>)> {
    let mut providers = BTreeMap::new();
    let strata_providers = read_strata_provider_manifests(root)?;
    if strata_providers.is_empty() {
        return Ok((None, providers));
    }

    tracing::debug!(
        wasm_providers = strata_providers.len(),
        "Loading Strata WASM providers"
    );
    let runtime = ProviderRuntime::new().context("failed to initialize provider runtime")?;
    for (provider_dir, _) in strata_providers {
        let provider = Provider::from_dir(&provider_dir, root).with_context(|| {
            format!("failed to load provider from `{}`", provider_dir.display())
        })?;
        let provider_address = provider.manifest.address.clone();
        let provider_name = provider_address.name.clone();
        tracing::debug!(provider = %provider_address, "Instantiating Strata WASM provider");
        let mut instance = runtime
            .instantiate(provider)
            .await
            .with_context(|| format!("failed to instantiate provider `{provider_name}`"))?;
        let schema_json = instance
            .get_schema()
            .await
            .with_context(|| format!("failed to get schema from provider `{provider_name}`"))?;
        let schema = serde_json::from_str(&schema_json)
            .with_context(|| format!("provider `{provider_name}` returned an invalid schema"))?;

        if providers
            .insert(
                provider_name.clone(),
                InstalledProvider {
                    address: Some(provider_address),
                    schema,
                    instance: Some(Box::new(instance)),
                },
            )
            .is_some()
        {
            bail!("multiple installed providers have the name `{provider_name}`");
        }
    }

    Ok((Some(runtime), providers))
}

#[tracing::instrument(level = "debug", skip(root, providers))]
async fn launch_terraform_providers(
    root: &Path,
    providers: &mut BTreeMap<String, InstalledProvider>,
) -> Result<()> {
    let mut seen_executables = BTreeSet::new();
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
            let address = installation.address.clone();
            let source = address.to_string();
            let version = installation.version.clone();
            tracing::debug!(provider = %source, version = %version, "Spawning Terraform provider startup");
            terraform_launches.spawn(async move {
                let mut instance = TerraformProviderInstance::launch_unconfigured(installation)
                    .await
                    .with_context(|| format!("failed to launch Terraform provider `{source}`"))?;
                let startup_diagnostics = instance.take_diagnostics();
                Ok::<_, anyhow::Error>((address, source, version, instance, startup_diagnostics))
            });
        }
    }

    while let Some(result) = terraform_launches.join_next().await {
        let (address, source, version, instance, startup_diagnostics) =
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
        tracing::debug!(provider_key = %provider_key, "Registered Terraform provider");
        if providers
            .insert(
                provider_key.clone(),
                InstalledProvider {
                    address: Some(address),
                    schema,
                    instance: Some(Box::new(instance)),
                },
            )
            .is_some()
        {
            bail!("multiple installed providers have the identity `{provider_key}`");
        }
    }

    Ok(())
}

fn matching_providers_for_schema(
    providers: &BTreeMap<String, InstalledProvider>,
    matches_schema: impl Fn(&ProviderSchema) -> bool,
) -> Vec<String> {
    providers
        .iter()
        .filter(|(_, provider)| matches_schema(&provider.schema))
        .map(|(name, _)| name.clone())
        .collect()
}

pub(super) fn provider_for_type(
    providers: &BTreeMap<String, InstalledProvider>,
    resource_type: &ResourceType,
) -> Result<String> {
    let matches = matching_providers_for_schema(providers, |schema| {
        schema.resource_schemas.contains_key(&resource_type.0)
    });

    match preferred_provider_name(&matches) {
        Some(name) => {
            if matches.len() > 1 {
                tracing::debug!(
                    resource_type = %resource_type.0,
                    provider = name,
                    candidates = matches.len(),
                    "Resolved preferred provider for resource type"
                );
            }
            Ok(name.to_owned())
        }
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

pub(super) fn provider_for_data_source_type(
    providers: &BTreeMap<String, InstalledProvider>,
    resource_type: &ResourceType,
) -> Result<String> {
    let matches = matching_providers_for_schema(providers, |schema| {
        schema.data_source_schemas.contains_key(&resource_type.0)
    });
    match matches.as_slice() {
        [] => bail!(
            "no installed provider supports data source type `{}`",
            resource_type.0
        ),
        [provider] => Ok(provider.clone()),
        _ => bail!(
            "data source type `{}` is ambiguous across providers: {}",
            resource_type.0,
            matches.join(", ")
        ),
    }
}

pub(super) fn provider_schemas_for_configuration(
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

pub fn preferred_provider_name(provider_names: &[String]) -> Option<&str> {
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

fn read_strata_provider_manifests(root: &Path) -> Result<Vec<(PathBuf, Manifest)>> {
    let providers_dir = root.join(".strata/providers");
    if providers_dir.exists() && !providers_dir.is_dir() {
        bail!(
            "provider installation path `{}` is not a directory",
            providers_dir.display()
        );
    }

    if !providers_dir.is_dir() {
        return Ok(Vec::new());
    }

    let mut provider_dirs = Vec::new();
    collect_strata_provider_dirs(&providers_dir, &mut provider_dirs)?;
    provider_dirs.sort();

    let mut manifests = Vec::with_capacity(provider_dirs.len());
    for provider_dir in provider_dirs {
        let manifest_path = provider_dir.join("manifest.toml");
        let manifest = Manifest::from_file(&manifest_path).with_context(|| {
            format!(
                "failed to load provider manifest `{}`",
                manifest_path.display()
            )
        })?;
        manifest
            .validate()
            .with_context(|| format!("invalid provider manifest `{}`", manifest_path.display()))?;
        if !provider_dir.join("provider.wasm").is_file() {
            bail!(
                "provider component `{}` is missing `provider.wasm`",
                provider_dir.display()
            );
        }
        manifests.push((provider_dir, manifest));
    }

    Ok(manifests)
}

fn collect_strata_provider_dirs(directory: &Path, output: &mut Vec<PathBuf>) -> Result<()> {
    for entry in fs::read_dir(directory)
        .with_context(|| format!("failed to read `{}`", directory.display()))?
    {
        let path = entry
            .with_context(|| format!("failed to read an entry in `{}`", directory.display()))?
            .path();
        if path.is_dir() {
            if path.join("manifest.toml").is_file() {
                output.push(path);
            } else {
                collect_strata_provider_dirs(&path, output)?;
            }
        }
    }
    Ok(())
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
