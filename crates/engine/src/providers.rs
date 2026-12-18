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
    pub(super) schema: ProviderSchema,
    pub(super) instance: Option<Box<dyn ProviderOperations + Send>>,
}

/// Summary metadata for an installed WASM or Terraform provider.
#[derive(Serialize, Deserialize)]
pub struct ProviderInfo {
    pub address: ProviderAddress,
    pub version: String,
}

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

pub(super) async fn detect_providers(
    root: &Path,
) -> Result<(Option<ProviderRuntime>, BTreeMap<String, InstalledProvider>)> {
    let mut providers = BTreeMap::new();
    let mut provider_runtime = None;
    let strata_providers = read_strata_provider_manifests(root)?;
    if !strata_providers.is_empty() {
        tracing::debug!(
            wasm_providers = strata_providers.len(),
            "Loading Strata WASM providers"
        );
        let runtime = ProviderRuntime::new().context("failed to initialize provider runtime")?;
        for (provider_dir, _) in strata_providers {
            let provider = Provider::from_dir(&provider_dir, root).with_context(|| {
                format!("failed to load provider from `{}`", provider_dir.display())
            })?;
            let provider_name = provider.manifest.address.name.clone();
            let mut instance = runtime
                .instantiate(provider)
                .await
                .with_context(|| format!("failed to instantiate provider `{provider_name}`"))?;
            let schema_json = instance
                .get_schema()
                .await
                .with_context(|| format!("failed to get schema from provider `{provider_name}`"))?;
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
            let source = installation.address.to_string();
            let version = installation.version.clone();
            terraform_launches.spawn(async move {
                let mut instance = TerraformProviderInstance::launch_unconfigured(installation)
                    .await
                    .with_context(|| format!("failed to launch Terraform provider `{source}`"))?;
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

    Ok((provider_runtime, providers))
}

pub(super) fn provider_for_type(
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

pub(super) fn provider_for_data_source_type(
    providers: &BTreeMap<String, InstalledProvider>,
    resource_type: &ResourceType,
) -> Result<String> {
    let matches = providers
        .iter()
        .filter(|(_, provider)| {
            provider
                .schema
                .data_source_schemas
                .contains_key(&resource_type.0)
        })
        .map(|(name, _)| name.clone())
        .collect::<Vec<_>>();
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
