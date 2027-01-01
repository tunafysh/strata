use std::{collections::BTreeMap, fs, path::Path};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use strata_core::resource::{ResourceDefinition, ResourceState, ResourceType};
use strata_planner::PlannedResourceChange;

use crate::ordering::dependency_order;

/// JSON schema for `.strata/state.json`.
#[derive(Deserialize, Serialize)]
pub struct StateFile {
    pub(crate) version: u32,
    #[serde(default)]
    pub(crate) resources: Vec<ResourceState>,
}

#[tracing::instrument(level = "debug", skip(project_root))]
pub(super) fn load_state(project_root: &Path) -> Result<Vec<ResourceState>> {
    let state_path = project_root.join(".strata/state.json");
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

pub(super) fn validate_state(
    resources: &[ResourceState],
    desired: &[ResourceDefinition],
) -> Result<()> {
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
        if let Some(current_type) = addresses.get(definition.definition.address.0.as_str())
            && *current_type != &definition.definition.resource_type
        {
            bail!(
                "resource `{}` has conflicting types in configuration and current state",
                definition.definition.address.0
            );
        }
        for dependency in &definition.definition.depends_on {
            if dependency == &definition.definition.address {
                bail!(
                    "resource `{}` cannot depend on itself",
                    definition.definition.address.0
                );
            }
            if !desired
                .iter()
                .any(|candidate| candidate.definition.address == *dependency)
            {
                bail!(
                    "resource `{}` depends on unknown resource `{}`",
                    definition.definition.address.0,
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
    dependency_order(desired.iter().map(|definition| {
        (
            &definition.definition.address,
            definition.definition.depends_on.as_slice(),
        )
    }))?;
    Ok(())
}

pub(super) fn validate_resource_address_query(address: &str) -> Result<()> {
    if address.trim().is_empty() || address.chars().any(char::is_whitespace) {
        bail!("invalid resource address `{address}`; expected `<resource_type>.<name>`");
    }
    Ok(())
}

pub(super) fn missing_state_resource_error(address: &str) -> anyhow::Error {
    if !address.contains('.') {
        anyhow::anyhow!(
            "resource `{address}` is not present in state (expected `<resource_type>.<name>`)"
        )
    } else {
        anyhow::anyhow!("resource `{address}` is not present in state")
    }
}

pub(super) fn validate_operation_state(
    state: &ResourceState,
    change: &PlannedResourceChange,
) -> Result<()> {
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
pub(super) fn persist_state(path: &Path, resources: &[ResourceState]) -> Result<()> {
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
