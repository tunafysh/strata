use std::{
    io::{Cursor, Read},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, anyhow, bail};
use reqwest::Client;
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;
use url::Url;
use zip::ZipArchive;

use strata_core::{DownloadProgress, manifest::ProviderAddress};

use crate::{download_bytes, ensure_trailing_slash, select_version, verify_sha256};

/// Installed Terraform provider binary metadata persisted under `.strata/terraform-providers/`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TerraformProviderInstallation {
    pub address: ProviderAddress,
    pub version: String,
    pub platform: String,
    pub executable: PathBuf,
}

#[derive(Debug, Deserialize)]
struct DiscoveryDocument {
    #[serde(rename = "providers.v1")]
    providers_v1: Option<String>,
}

/// Available versions returned by a Terraform registry's `/versions` endpoint.
#[derive(Debug, Deserialize)]
pub struct TerraformProviderVersions {
    pub versions: Vec<TerraformProviderVersion>,
}

/// Version entry and supported platforms advertised by a Terraform registry.
#[derive(Debug, Deserialize)]
pub struct TerraformProviderVersion {
    pub version: String,

    #[serde(default)]
    pub protocols: Vec<String>,

    #[serde(default)]
    pub platforms: Vec<TerraformPlatform>,
}

/// Target OS and CPU architecture pair (for example `linux` / `amd64`).
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct TerraformPlatform {
    pub os: String,
    pub arch: String,
}

/// Download location and expected SHA-256 checksum for a Terraform provider archive.
#[derive(Debug, Deserialize)]
pub struct TerraformProviderPackage {
    pub protocols: Vec<String>,
    pub os: String,
    pub arch: String,
    pub filename: String,
    pub download_url: String,
    pub shasum: String,
    // Additional fields returned by the registry are ignored for now.
}

/// HTTP client implementing the Terraform Provider Registry Protocol v1.
pub struct TerraformRegistryClient {
    client: Client,
}

impl TerraformRegistryClient {
    /// Creates a new client with default HTTP settings.
    pub fn new() -> Self {
        Self {
            client: Client::new(),
        }
    }

    // ---------------------------------------------------------
    // 1. SERVICE DISCOVERY
    // ---------------------------------------------------------

    /// Resolves the `providers.v1` service base URL from `https://<registry>/.well-known/terraform.json`.
    #[tracing::instrument(level = "debug", skip(self), fields(registry = %address.registry))]
    pub async fn discover(&self, address: &ProviderAddress) -> Result<Url> {
        let registry = address.registry.trim_end_matches('/');
        let discovery_url =
            if registry.starts_with("http://") || registry.starts_with("https://") {
                Url::parse(&format!("{registry}/.well-known/terraform.json"))
            } else {
                Url::parse(&format!("https://{registry}/.well-known/terraform.json"))
            }
            .with_context(|| format!("invalid Terraform registry host `{}`", address.registry))?;

        let response = self
            .client
            .get(discovery_url.clone())
            .send()
            .await
            .with_context(|| format!("failed to query Terraform discovery at `{discovery_url}`"))?
            .error_for_status()
            .with_context(|| {
                format!("Terraform discovery endpoint `{discovery_url}` returned an error")
            })?;

        // Use the final URL in case discovery redirected.
        let final_url = response.url().clone();

        let document: DiscoveryDocument = response
            .json()
            .await
            .with_context(|| format!("invalid discovery document from `{final_url}`"))?;

        let service_url = document
            .providers_v1
            .context("Registry does not advertise providers.v1")?;

        let service_url = final_url
            .join(&service_url)
            .with_context(|| format!("invalid providers.v1 service URL `{service_url}`"))?;

        Ok(ensure_trailing_slash(service_url))
    }

    // ---------------------------------------------------------
    // 2. VERSION LOOKUP
    // ---------------------------------------------------------

    /// Queries available versions for `address` from its Terraform registry.
    #[tracing::instrument(level = "debug", skip(self), fields(provider = %address))]
    pub async fn fetch_versions(
        &self,
        address: &ProviderAddress,
    ) -> Result<TerraformProviderVersions> {
        let base_url = self.discover(address).await?;

        let url = endpoint(&base_url, &[&address.author, &address.name, "versions"])?;

        let response = self
            .client
            .get(url.clone())
            .send()
            .await
            .with_context(|| format!("failed to fetch versions for `{address}` from `{url}`"))?
            .error_for_status()
            .with_context(|| {
                format!("registry returned an error fetching versions for `{address}`")
            })?;

        response
            .json()
            .await
            .with_context(|| format!("invalid version list returned for `{address}`"))
    }

    // ---------------------------------------------------------
    // 3. PACKAGE LOOKUP
    // ---------------------------------------------------------

    /// Fetches download metadata and checksum for a specific `version` and `os`/`arch`.
    #[tracing::instrument(
        level = "debug",
        skip(self),
        fields(provider = %address, version, os, arch)
    )]
    pub async fn fetch_package(
        &self,
        address: &ProviderAddress,
        version: &str,
        os: &str,
        arch: &str,
    ) -> Result<TerraformProviderPackage> {
        let base_url = self.discover(address).await?;

        let url = endpoint(
            &base_url,
            &[
                &address.author,
                &address.name,
                version,
                "download",
                os,
                arch,
            ],
        )?;

        let response = self
            .client
            .get(url.clone())
            .send()
            .await
            .with_context(|| {
                format!("failed to fetch package metadata for `{address}` {version} from `{url}`")
            })?
            .error_for_status()
            .with_context(|| {
                format!(
                    "registry returned an error fetching package metadata for `{address}` {version}"
                )
            })?;

        let package: TerraformProviderPackage = response.json().await.with_context(|| {
            format!("invalid package metadata returned for `{address}` {version}")
        })?;

        if package.os != os || package.arch != arch {
            bail!("Registry returned a package for the wrong platform");
        }

        Ok(package)
    }

    // ---------------------------------------------------------
    // 4. INSTALLATION
    // ---------------------------------------------------------

    /// Downloads, SHA-256 verifies, and extracts a Terraform provider binary into `.strata/terraform-providers/<name>/`.
    #[tracing::instrument(
        level = "info",
        skip(self, project_root, tx),
        fields(
            provider = %address,
            requested_version = version.unwrap_or("latest"),
            platform
        )
    )]
    pub async fn install(
        &self,
        address: &ProviderAddress,
        version: Option<&str>,
        platform: &str,
        project_root: &Path,
        tx: mpsc::Sender<DownloadProgress>,
    ) -> Result<TerraformProviderInstallation> {
        let (os, arch) = platform
            .split_once('_')
            .ok_or_else(|| anyhow!("Invalid platform `{platform}`; expected os_arch"))?;

        // Fetch available versions.
        let versions = self.fetch_versions(address).await?;

        // Select requested version or latest semantic version.
        let selected_version =
            select_supported_version(&versions, version, address, os, arch, platform)?;

        let archive = self
            .download_and_verify_package(address, &selected_version, os, arch, &tx)
            .await?;

        // Extract only the provider executable.
        let executable_bytes = extract_executable(&archive, &address.name)?;

        let installation_dir = project_root
            .join(".strata")
            .join("terraform-providers")
            .join(&address.author)
            .join(&address.name);
        let manifest_executable_path = PathBuf::from("provider");
        let installation = TerraformProviderInstallation {
            address: address.clone(),
            version: selected_version,
            platform: platform.to_owned(),
            executable: manifest_executable_path,
        };
        let manifest =
            toml::to_string(&installation).context("failed to serialize provider manifest")?;

        stage_and_activate_provider_dir(&installation_dir, address, &executable_bytes, &manifest)
            .await?;

        tracing::info!(
            provider = %installation.address,
            version = %installation.version,
            platform = %installation.platform,
            "Installed Terraform provider"
        );
        Ok(installation)
    }

    async fn download_and_verify_package(
        &self,
        address: &ProviderAddress,
        selected_version: &str,
        os: &str,
        arch: &str,
        tx: &mpsc::Sender<DownloadProgress>,
    ) -> Result<Vec<u8>> {
        // Fetch package information.
        let package = self
            .fetch_package(address, selected_version, os, arch)
            .await?;

        // Download the archive.
        let download_url = match Url::parse(&package.download_url) {
            Ok(url) => url,
            Err(_) => self
                .discover(address)
                .await?
                .join(&package.download_url)
                .with_context(|| {
                    format!("invalid package download URL `{}`", package.download_url)
                })?,
        };

        let archive = download_bytes(&self.client, download_url, tx, "provider archive").await?;

        // Verify SHA-256.
        if !verify_sha256(&archive, &package.shasum) {
            bail!(
                "Checksum verification failed for `{address}` \
                 version `{selected_version}`"
            );
        }

        Ok(archive)
    }
}

fn select_supported_version(
    versions: &TerraformProviderVersions,
    version: Option<&str>,
    address: &ProviderAddress,
    os: &str,
    arch: &str,
    platform: &str,
) -> Result<String> {
    let selected_version = select_version(
        version,
        versions.versions.iter().map(|entry| entry.version.as_str()),
        |version| format!("Provider version `{version}` is unavailable"),
        "No valid provider versions found",
    )?;

    // Check whether the selected version advertises this platform.
    if let Some(entry) = versions
        .versions
        .iter()
        .find(|entry| entry.version == selected_version)
        && !entry.platforms.is_empty()
        && !entry
            .platforms
            .iter()
            .any(|platform| platform.os == os && platform.arch == arch)
    {
        bail!(
            "Provider `{address}` version `{selected_version}` \
             does not support `{platform}`"
        );
    }

    Ok(selected_version)
}

async fn stage_and_activate_provider_dir(
    installation_dir: &Path,
    address: &ProviderAddress,
    executable_bytes: &[u8],
    manifest: &str,
) -> Result<()> {
    let parent = installation_dir
        .parent()
        .context("provider path has no parent")?;
    tokio::fs::create_dir_all(parent)
        .await
        .with_context(|| format!("failed to create provider directory `{}`", parent.display()))?;
    let staging = parent.join(format!(
        ".provider-stage-{}-{}",
        std::process::id(),
        address.name
    ));
    if staging.exists() {
        bail!(
            "provider staging path already exists: `{}`",
            staging.display()
        );
    }
    tokio::fs::create_dir(&staging).await?;

    let executable = staging.join("provider");
    tokio::fs::write(&executable, executable_bytes)
        .await
        .with_context(|| {
            format!(
                "failed to write provider executable `{}`",
                executable.display()
            )
        })?;

    // Make the executable runnable on Unix.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        let mut permissions = tokio::fs::metadata(&executable)
            .await
            .with_context(|| format!("failed to inspect `{}`", executable.display()))?
            .permissions();

        permissions.set_mode(0o755);

        tokio::fs::set_permissions(&executable, permissions)
            .await
            .with_context(|| {
                format!(
                    "failed to set executable permissions on `{}`",
                    executable.display()
                )
            })?;
    }

    // Persist installation metadata.
    let manifest_path = staging.join("manifest.toml");
    tokio::fs::write(&manifest_path, manifest)
        .await
        .with_context(|| {
            format!(
                "failed to write provider manifest `{}`",
                manifest_path.display()
            )
        })?;

    let backup = parent.join(format!(
        ".provider-backup-{}-{}",
        std::process::id(),
        address.name
    ));
    let had_existing = installation_dir.exists();
    if had_existing {
        tokio::fs::rename(installation_dir, &backup)
            .await
            .with_context(|| format!("failed to stage existing provider `{address}` for update"))?;
    }
    if let Err(error) = tokio::fs::rename(&staging, installation_dir).await {
        if had_existing {
            let _ = tokio::fs::rename(&backup, installation_dir).await;
        }
        let _ = tokio::fs::remove_dir_all(&staging).await;
        return Err(error)
            .with_context(|| format!("failed to activate Terraform provider `{address}`"));
    }
    if had_existing {
        tokio::fs::remove_dir_all(&backup).await.with_context(|| {
            format!(
                "provider `{address}` installed, but old installation cleanup failed at `{}`",
                backup.display()
            )
        })?;
    }

    Ok(())
}

impl Default for TerraformRegistryClient {
    fn default() -> Self {
        Self::new()
    }
}

// -------------------------------------------------------------
// HELPERS
// -------------------------------------------------------------

fn endpoint(base: &Url, segments: &[&str]) -> Result<Url> {
    let mut url = base.clone();

    {
        let mut path = url
            .path_segments_mut()
            .map_err(|_| anyhow!("Cannot modify registry URL"))?;

        path.pop_if_empty();

        for segment in segments {
            path.push(segment);
        }
    }

    Ok(url)
}

fn extract_executable(archive: &[u8], provider_name: &str) -> Result<Vec<u8>> {
    let mut archive =
        ZipArchive::new(Cursor::new(archive)).context("failed to open provider zip archive")?;

    let prefix = format!("terraform-provider-{provider_name}");

    for index in 0..archive.len() {
        let mut file = archive.by_index(index)?;

        if file.is_dir() {
            continue;
        }

        let filename = file.name()?;

        let filename = Path::new(filename.as_ref())
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("");

        if !filename.starts_with(&prefix) {
            continue;
        }

        // Avoid accidentally selecting documentation.
        let extension = Path::new(filename).extension().and_then(|ext| ext.to_str());

        if matches!(extension, Some("md" | "txt" | "json" | "sig")) {
            continue;
        }

        let entry_name = filename.to_owned();
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)?;
        tracing::debug!(
            entry = %entry_name,
            bytes = bytes.len(),
            "Extracted Terraform provider executable from archive"
        );

        return Ok(bytes);
    }

    bail!("Provider executable not found in archive")
}
