use std::{
    io::{Cursor, Read},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, anyhow, bail};
use futures_util::StreamExt;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::sync::mpsc;
use url::Url;
use zip::ZipArchive;

use strata_core::{DownloadProgress, manifest::ProviderAddress};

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

#[derive(Debug, Deserialize)]
pub struct TerraformProviderVersions {
    pub versions: Vec<TerraformProviderVersion>,
}

#[derive(Debug, Deserialize)]
pub struct TerraformProviderVersion {
    pub version: String,

    #[serde(default)]
    pub protocols: Vec<String>,

    #[serde(default)]
    pub platforms: Vec<TerraformPlatform>,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct TerraformPlatform {
    pub os: String,
    pub arch: String,
}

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

pub struct TerraformRegistryClient {
    client: Client,
}

impl TerraformRegistryClient {
    pub fn new() -> Self {
        Self {
            client: Client::new(),
        }
    }

    // ---------------------------------------------------------
    // 1. SERVICE DISCOVERY
    // ---------------------------------------------------------

    pub async fn discover(&self, address: &ProviderAddress) -> Result<Url> {
        let discovery_url = Url::parse(&format!(
            "https://{}/.well-known/terraform.json",
            address.registry
        ))?;

        let response = self
            .client
            .get(discovery_url)
            .send()
            .await?
            .error_for_status()?;

        // Use the final URL in case discovery redirected.
        let final_url = response.url().clone();

        let document: DiscoveryDocument = response.json().await?;

        let service_url = document
            .providers_v1
            .context("Registry does not advertise providers.v1")?;

        let service_url = final_url.join(&service_url)?;

        Ok(ensure_trailing_slash(service_url))
    }

    // ---------------------------------------------------------
    // 2. VERSION LOOKUP
    // ---------------------------------------------------------

    pub async fn fetch_versions(
        &self,
        address: &ProviderAddress,
    ) -> Result<TerraformProviderVersions> {
        let base_url = self.discover(address).await?;

        let url = endpoint(&base_url, &[&address.author, &address.name, "versions"])?;

        let response = self.client.get(url).send().await?.error_for_status()?;

        Ok(response.json().await?)
    }

    // ---------------------------------------------------------
    // 3. PACKAGE LOOKUP
    // ---------------------------------------------------------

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

        let response = self.client.get(url).send().await?.error_for_status()?;

        let package: TerraformProviderPackage = response.json().await?;

        if package.os != os || package.arch != arch {
            bail!("Registry returned a package for the wrong platform");
        }

        Ok(package)
    }

    // ---------------------------------------------------------
    // 4. INSTALLATION
    // ---------------------------------------------------------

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
        let selected_version = match version {
            Some(version) => {
                if !versions
                    .versions
                    .iter()
                    .any(|entry| entry.version == version)
                {
                    bail!("Provider version `{version}` is unavailable");
                }

                version.to_owned()
            }

            None => versions
                .versions
                .iter()
                .filter_map(|entry| {
                    semver::Version::parse(&entry.version)
                        .ok()
                        .map(|parsed| (parsed, entry.version.clone()))
                })
                .max_by(|a, b| a.0.cmp(&b.0))
                .map(|(_, version)| version)
                .context("No valid provider versions found")?,
        };

        // Check whether the selected version advertises this platform.
        if let Some(entry) = versions
            .versions
            .iter()
            .find(|entry| entry.version == selected_version)
        {
            if !entry.platforms.is_empty()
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
        }

        // Fetch package information.
        let package = self
            .fetch_package(address, &selected_version, os, arch)
            .await?;

        // Download the archive.
        let download_url = match Url::parse(&package.download_url) {
            Ok(url) => url,
            Err(_) => self.discover(address).await?.join(&package.download_url)?,
        };

        let response = self
            .client
            .get(download_url)
            .send()
            .await?
            .error_for_status()?;

        let total = response.content_length();
        let mut stream = response.bytes_stream();

        let mut archive = Vec::new();
        let mut downloaded = 0u64;

        let _ = tx.send(DownloadProgress::Started { total }).await;

        while let Some(chunk) = stream.next().await {
            let chunk = chunk.context("Failed to download provider archive")?;

            downloaded += chunk.len() as u64;
            archive.extend_from_slice(&chunk);

            if tx
                .send(DownloadProgress::Progress { downloaded })
                .await
                .is_err()
            {
                // The receiver was dropped; continue downloading.
            }
        }

        let _ = tx.send(DownloadProgress::Finished).await;

        // Verify SHA-256.
        let actual_checksum = format!("{:x}", Sha256::digest(&archive));

        if !actual_checksum.eq_ignore_ascii_case(&package.shasum) {
            bail!(
                "Checksum verification failed for `{address}` \
                 version `{selected_version}`"
            );
        }

        // Extract only the provider executable.
        let executable_bytes = extract_executable(&archive, &address.name)?;

        let installation_dir = project_root
            .join(".strata")
            .join("terraform-providers")
            .join(&address.name);

        tokio::fs::create_dir_all(&installation_dir).await?;

        let executable = installation_dir.join("provider");

        tokio::fs::write(&executable, executable_bytes).await?;

        // Make the executable runnable on Unix.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;

            let mut permissions = tokio::fs::metadata(&executable).await?.permissions();

            permissions.set_mode(0o755);

            tokio::fs::set_permissions(&executable, permissions).await?;
        }

        let installation = TerraformProviderInstallation {
            address: address.clone(),
            version: selected_version,
            platform: platform.to_owned(),
            executable,
        };

        // Persist installation metadata.
        let manifest = toml::to_string(&installation)?;

        tokio::fs::write(installation_dir.join("manifest.toml"), manifest).await?;

        Ok(installation)
    }
}

// -------------------------------------------------------------
// HELPERS
// -------------------------------------------------------------

fn ensure_trailing_slash(mut url: Url) -> Url {
    if !url.path().ends_with('/') {
        let path = format!("{}/", url.path());
        url.set_path(&path);
    }

    url
}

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
    let mut archive = ZipArchive::new(Cursor::new(archive))?;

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

        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)?;

        return Ok(bytes);
    }

    bail!("Provider executable not found in archive")
}
