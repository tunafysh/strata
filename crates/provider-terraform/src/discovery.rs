use std::{
    fs,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail};
use serde::Deserialize;
use strata_core::manifest::ProviderAddress;
use tracing::{debug, info, warn};

/// Discovered Terraform provider binary and its resolved metadata.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TerraformProviderInstallation {
    pub address: ProviderAddress,
    pub version: String,
    pub platform: String,
    pub executable: PathBuf,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct ProviderManifest {
    address: ProviderAddress,
    name: String,
    author: String,
    registry: String,
    version: String,
    platform: String,
    executable: String,
}

/// Walks `root` recursively for executable provider binaries, inferring metadata from
/// standard Terraform plugin layouts, binary filenames, or sidecar `manifest.toml` files.
#[tracing::instrument(level = "debug", skip(root), fields(root = %root.as_ref().display()))]
pub fn discover_providers(root: impl AsRef<Path>) -> Result<Vec<TerraformProviderInstallation>> {
    let root = root.as_ref();
    if !root.exists() {
        return Ok(Vec::new());
    }
    if !root.is_dir() {
        bail!(
            "Terraform provider installation path `{}` is not a directory",
            root.display()
        );
    }

    let mut executables = Vec::new();
    collect_executables(root, &mut executables)?;
    executables.sort();

    let mut installations = Vec::new();
    for executable in executables {
        if let Some(installation) = identify_installation(root, &executable)? {
            installations.push(installation);
        }
    }
    installations.sort_by(|left, right| {
        (
            &left.address.author,
            &left.version,
            &left.platform,
            &left.executable,
        )
            .cmp(&(
                &right.address.author,
                &right.version,
                &right.platform,
                &right.executable,
            ))
    });
    installations.dedup_by(|left, right| left.executable == right.executable);
    Ok(installations)
}

fn collect_executables(directory: &Path, output: &mut Vec<PathBuf>) -> Result<()> {
    let entries = fs::read_dir(directory).with_context(|| {
        format!(
            "failed to read Terraform provider directory `{}`",
            directory.display()
        )
    })?;
    for entry in entries {
        let entry = entry
            .with_context(|| format!("failed to read an entry in `{}`", directory.display()))?;
        let path = entry.path();
        let file_type = entry
            .file_type()
            .with_context(|| format!("failed to inspect `{}`", path.display()))?;
        if file_type.is_dir() {
            collect_executables(&path, output)?;
        } else if file_type.is_file() && is_executable(&path)? {
            output.push(path);
        }
    }
    Ok(())
}

fn identify_installation(
    root: &Path,
    executable: &Path,
) -> Result<Option<TerraformProviderInstallation>> {
    let directory = executable.parent().unwrap_or_else(|| Path::new(""));
    let manifest_path = directory.join("manifest.toml");

    debug!(
        executable = %executable.display(),
        "Inspecting potential Terraform provider"
    );

    let manifest = load_sidecar_manifest(&manifest_path)?;
    let (inferred_address, inferred_version, inferred_platform) =
        infer_layout_metadata(root, executable)?;
    let (address, version, platform) = resolve_manifest_metadata(
        manifest,
        &manifest_path,
        directory,
        executable,
        inferred_address,
        inferred_version,
        inferred_platform,
    )?;

    let (Some(address), Some(version), Some(platform)) = (address, version, platform) else {
        debug!(
            executable = %executable.display(),
            "Skipping executable: insufficient provider metadata"
        );
        return Ok(None);
    };

    let installation = TerraformProviderInstallation {
        address,
        version,
        platform,
        executable: executable.to_path_buf(),
    };

    info!(
        address = %installation.address,
        version = %installation.version,
        platform = %installation.platform,
        executable = %installation.executable.display(),
        "Discovered Terraform provider"
    );

    Ok(Some(installation))
}

fn load_sidecar_manifest(manifest_path: &Path) -> Result<Option<ProviderManifest>> {
    if !manifest_path.is_file() {
        debug!(
            path = %manifest_path.display(),
            "No provider manifest found"
        );
        return Ok(None);
    }

    debug!(path = %manifest_path.display(), "Found provider manifest");
    let contents = fs::read_to_string(manifest_path).with_context(|| {
        format!(
            "failed to read Terraform provider manifest `{}`",
            manifest_path.display()
        )
    })?;
    let manifest = toml::from_str::<ProviderManifest>(&contents).with_context(|| {
        format!(
            "invalid Terraform provider manifest `{}`",
            manifest_path.display()
        )
    })?;
    Ok(Some(manifest))
}

fn infer_layout_metadata(
    root: &Path,
    executable: &Path,
) -> Result<(Option<ProviderAddress>, Option<String>, Option<String>)> {
    let relative = executable.strip_prefix(root).unwrap_or(executable);
    let components = relative
        .parent()
        .unwrap_or_else(|| Path::new(""))
        .components()
        .filter_map(|component| component.as_os_str().to_str())
        .collect::<Vec<_>>();

    let filename = executable
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default();

    let standard_layout = components.len() >= 5;

    debug!(
        filename,
        standard_layout,
        component_count = components.len(),
        "Analyzing provider installation layout"
    );

    let inferred_address = if standard_layout {
        let registry = components[components.len() - 5];
        let author = components[components.len() - 4];
        let name = components[components.len() - 3];

        let address = format!("{registry}/{author}/{name}").parse::<ProviderAddress>()?;

        debug!(%address, "Identified Terraform provider from directory layout");

        Some(address)
    } else {
        infer_name(filename).map(|name| {
            debug!(%name, "Inferred provider name from executable filename");

            ProviderAddress {
                registry: "unknown".to_owned(),
                author: "unknown".to_owned(),
                name,
            }
        })
    };

    let inferred_version = if standard_layout {
        Some(components[components.len() - 2].to_owned())
    } else {
        infer_version(filename)
    };

    let inferred_platform = if standard_layout {
        components.last().map(|value| (*value).to_owned())
    } else {
        None
    };

    Ok((inferred_address, inferred_version, inferred_platform))
}

fn resolve_manifest_metadata(
    manifest: Option<ProviderManifest>,
    manifest_path: &Path,
    directory: &Path,
    executable: &Path,
    inferred_address: Option<ProviderAddress>,
    inferred_version: Option<String>,
    inferred_platform: Option<String>,
) -> Result<(Option<ProviderAddress>, Option<String>, Option<String>)> {
    let Some(manifest) = manifest else {
        return Ok((inferred_address, inferred_version, inferred_platform));
    };

    let address = if !manifest.address.name.is_empty() {
        debug!(
            %manifest.address,
            "Using provider address from manifest"
        );
        Some(manifest.address)
    } else if !manifest.name.is_empty() {
        let legacy_address = ProviderAddress {
            name: manifest.name,
            author: manifest.author,
            registry: manifest.registry,
        };
        debug!(
            %legacy_address,
            "Using legacy top-level provider address from manifest"
        );
        Some(legacy_address)
    } else {
        inferred_address
    };

    let version = nonempty(&manifest.version).or(inferred_version);
    let platform = nonempty(&manifest.platform).or(inferred_platform);

    if !manifest.executable.is_empty() {
        let declared = directory.join(&manifest.executable);

        if declared != executable {
            warn!(
                discovered = %executable.display(),
                declared = %declared.display(),
                "Provider executable does not match manifest declaration"
            );

            bail!(
                "provider manifest `{}` declares executable `{}`, but discovered `{}`",
                manifest_path.display(),
                declared.display(),
                executable.display()
            );
        }
    }

    Ok((address, version, platform))
}

fn infer_name(filename: &str) -> Option<String> {
    let filename = filename.strip_prefix("terraform-provider-")?;
    let name = filename
        .split("_v")
        .next()
        .unwrap_or(filename)
        .split('_')
        .next()?;
    (!name.is_empty()).then(|| name.to_owned())
}

fn infer_version(filename: &str) -> Option<String> {
    let (_, version_and_suffix) = filename.split_once("_v")?;
    let version = version_and_suffix.split('_').next()?;
    (!version.is_empty()).then(|| version.to_owned())
}

fn nonempty(value: &str) -> Option<String> {
    (!value.trim().is_empty()).then(|| value.to_owned())
}

#[cfg(unix)]
fn is_executable(path: &Path) -> Result<bool> {
    use std::os::unix::fs::PermissionsExt;
    Ok(fs::metadata(path)
        .with_context(|| format!("failed to inspect executable `{}`", path.display()))?
        .permissions()
        .mode()
        & 0o111
        != 0)
}

#[cfg(windows)]
fn is_executable(path: &Path) -> Result<bool> {
    Ok(path
        .extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("exe")))
}

#[cfg(not(any(unix, windows)))]
fn is_executable(_path: &Path) -> Result<bool> {
    Ok(false)
}

#[cfg(all(test, unix))]
mod tests {
    use std::{fs, os::unix::fs::PermissionsExt, str::FromStr};

    use super::*;

    #[test]
    fn discovers_standard_layout_without_relying_on_executable_name() {
        let directory = tempfile::tempdir().unwrap();
        let executable = directory
            .path()
            .join("registry.terraform.io/hashicorp/local/2.5.0/linux_amd64/provider-binary");
        fs::create_dir_all(executable.parent().unwrap()).unwrap();
        fs::write(&executable, b"").unwrap();
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o755)).unwrap();

        let providers = discover_providers(directory.path()).unwrap();

        assert_eq!(providers.len(), 1);
        assert_eq!(
            providers[0].address,
            ProviderAddress::from_str("registry.terraform.io/hashicorp/local").unwrap()
        );
        assert_eq!(providers[0].version, "2.5.0");
    }

    #[test]
    fn uses_sidecar_manifest_for_flat_installations() {
        let directory = tempfile::tempdir().unwrap();
        let executable = directory.path().join("custom-provider");
        fs::write(&executable, b"").unwrap();
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(
            directory.path().join("manifest.toml"),
            r#"version = "1.2.3"
platform = "linux_amd64"
executable = "custom-provider"

[address]
name = "custom"
author = "example"
registry = "test"
"#,
        )
        .unwrap();

        let providers = discover_providers(directory.path()).unwrap();

        assert_eq!(providers.len(), 1);
        assert_eq!(providers[0].address, "test/example/custom".parse().unwrap());
        assert_eq!(providers[0].version, "1.2.3");
    }

    #[test]
    fn uses_legacy_flat_manifest_fields() {
        let directory = tempfile::tempdir().unwrap();
        let executable = directory.path().join("provider");
        fs::write(&executable, b"").unwrap();
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(
            directory.path().join("manifest.toml"),
            r#"version = "2.9.1"
platform = "linux_amd64"
executable = "provider"
name = "local"
author = "hashicorp"
registry = "registry.terraform.io"
"#,
        )
        .unwrap();

        let providers = discover_providers(directory.path()).unwrap();

        assert_eq!(providers.len(), 1);
        assert_eq!(
            providers[0].address,
            "registry.terraform.io/hashicorp/local".parse().unwrap()
        );
        assert_eq!(providers[0].version, "2.9.1");
    }

    #[test]
    fn ignores_non_provider_executables_and_missing_roots() {
        let directory = tempfile::tempdir().unwrap();
        let unrelated = directory.path().join("build-tool");
        fs::write(&unrelated, b"").unwrap();
        fs::set_permissions(&unrelated, fs::Permissions::from_mode(0o755)).unwrap();

        assert!(discover_providers(directory.path()).unwrap().is_empty());
        assert!(
            discover_providers(directory.path().join("missing"))
                .unwrap()
                .is_empty()
        );
    }
}
