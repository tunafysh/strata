use std::{
    fs,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail};
use serde::Deserialize;
use strata_core::manifest::ProviderAddress;
use tracing::warn;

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
    version: String,
    platform: String,
    executable: String,
}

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
    let manifest_path = executable
        .parent()
        .map(|directory| directory.join("manifest.toml"));
    let manifest = match manifest_path.as_ref().filter(|path| path.is_file()) {
        Some(path) => Some(
            toml::from_str::<ProviderManifest>(&fs::read_to_string(path).with_context(|| {
                format!(
                    "failed to read Terraform provider manifest `{}`",
                    path.display()
                )
            })?)
            .with_context(|| format!("invalid Terraform provider manifest `{}`", path.display()))?,
        ),
        None => None,
    };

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
    let recognized_name = filename.starts_with("terraform-provider-");
    if manifest.is_none() && !standard_layout && !recognized_name {
        return Ok(None);
    }

    let inferred_address = if standard_layout {
        let registry = components[components.len() - 5];
        let author = components[components.len() - 4];
        let name = components[components.len() - 3];

        format!("{registry}/{author}/{name}").parse::<ProviderAddress>()?
    } else {
        let Some(name) = infer_name(filename) else {
            return Ok(None);
        };

        ProviderAddress {
            registry: "unknown".to_owned(),
            author: "unknown".to_owned(),
            name,
        }
    };
    let inferred_version = if standard_layout {
        components[components.len() - 2].to_owned()
    } else {
        infer_version(filename).unwrap_or_default()
    };
    let inferred_platform = components.last().copied().unwrap_or_default().to_owned();
    let manifest = manifest.unwrap_or_default();
    let address = if manifest.address.name.is_empty() {
        inferred_address
    } else {
        manifest.address
    };
    let version = nonempty(&manifest.version).unwrap_or(inferred_version);
    let platform = nonempty(&manifest.platform).unwrap_or(inferred_platform);
    if !manifest.executable.is_empty() {
        let declared = executable
            .parent()
            .unwrap_or_else(|| Path::new(""))
            .join(&manifest.executable);
        if declared != executable {
            warn!(
                "Ignoring executable `{}` because manifest declares `{}`",
                executable.display(),
                declared.display()
            );
            return Ok(None);
        }
    }

    Ok(Some(TerraformProviderInstallation {
        address,
        version,
        platform,
        executable: executable.to_path_buf(),
    }))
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
            r#"name = "custom"
author = "example"
registry = "test"
version = "1.2.3"
platform = "linux_amd64"
executable = "custom-provider"
"#,
        )
        .unwrap();

        let providers = discover_providers(directory.path()).unwrap();

        assert_eq!(providers.len(), 1);
        assert_eq!(providers[0].address, "test/example/custom".parse().unwrap());
        assert_eq!(providers[0].version, "1.2.3");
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
