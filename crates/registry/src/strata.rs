use std::collections::BTreeMap;

use anyhow::{Context, Result, anyhow, bail};
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::from_str;
use sha2::{Digest, Sha256};
use strata_core::DownloadProgress;
use url::Url;

#[derive(Debug, Serialize, Deserialize)]
pub struct ProviderMetadata {
    pub name: String,
    pub namespace: String,
    pub versions: BTreeMap<String, ProviderVersion>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ProviderVersion {
    pub binary: String,
    pub manifest: String,
    pub checksum: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct RegistryProvider {
    pub description: String,
    pub path: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct StrataRegistry {
    pub api_version: u16,
    pub providers: BTreeMap<String, RegistryProvider>,
}

pub struct DownloadedProvider {
    pub version: String,
    pub binary: Vec<u8>,
    pub manifest: String,
}

pub struct StrataRegistryClient {
    client: Client,
    base_url: Url,
}

impl StrataRegistryClient {
    pub fn new(base_url: &str) -> Result<Self> {
        let mut base_url = Url::parse(base_url)?;

        if !base_url.path().ends_with('/') {
            let path = format!("{}/", base_url.path());
            base_url.set_path(&path);
        }

        Ok(Self {
            client: Client::new(),
            base_url,
        })
    }

    async fn get_text(&self, url: Url) -> Result<String> {
        Ok(self
            .client
            .get(url)
            .send()
            .await?
            .error_for_status()?
            .text()
            .await?)
    }

    async fn get_bytes(
        &self,
        url: Url,
        tx: tokio::sync::mpsc::Sender<DownloadProgress>,
    ) -> Result<Vec<u8>> {
        let response = self.client.get(url).send().await?.error_for_status()?;

        let total = response.content_length();

        let _ = tx.send(DownloadProgress::Started { total }).await;

        let mut stream = response.bytes_stream();
        let mut binary = Vec::new();
        let mut downloaded = 0u64;

        use futures_util::StreamExt;

        while let Some(chunk) = stream.next().await {
            let chunk = chunk.context("failed to download provider binary")?;

            downloaded += chunk.len() as u64;
            binary.extend_from_slice(&chunk);

            let _ = tx.send(DownloadProgress::Progress { downloaded }).await;
        }

        let _ = tx.send(DownloadProgress::Finished).await;

        Ok(binary)
    }

    pub async fn fetch_registry(&self) -> Result<StrataRegistry> {
        let url = self.base_url.join("registry.json")?;
        let content = self.get_text(url).await?;

        let registry: StrataRegistry = from_str(&content)?;

        if registry.api_version != 1 {
            bail!("Unsupported registry API version: {}", registry.api_version);
        }

        Ok(registry)
    }

    pub async fn fetch_provider(
        &self,
        registry: &StrataRegistry,
        address: &str,
    ) -> Result<ProviderMetadata> {
        let entry = registry
            .providers
            .get(address)
            .ok_or_else(|| anyhow!("Provider `{address}` not found in registry"))?;

        let provider_url = self.base_url.join(&entry.path)?;
        let metadata_url = provider_url.join("provider.json")?;

        let content = self.get_text(metadata_url).await?;
        let metadata: ProviderMetadata = from_str(&content)?;

        let (namespace, name) = address
            .split_once('/')
            .ok_or_else(|| anyhow!("Invalid provider address `{address}`"))?;

        if metadata.namespace != namespace || metadata.name != name {
            bail!("Provider metadata does not match address `{address}`");
        }

        Ok(metadata)
    }

    pub async fn download_provider(
        &self,
        provider: &ProviderMetadata,
        provider_path: &str,
        version: Option<&str>,
        tx: tokio::sync::mpsc::Sender<DownloadProgress>,
    ) -> Result<DownloadedProvider> {
        let selected_version = match version {
            Some(version) => {
                if !provider.versions.contains_key(version) {
                    bail!("Provider version `{version}` not found");
                }

                version.to_owned()
            }

            None => provider
                .versions
                .keys()
                .filter_map(|version| {
                    semver::Version::parse(version)
                        .ok()
                        .map(|parsed| (parsed, version))
                })
                .max_by(|a, b| a.0.cmp(&b.0))
                .map(|(_, version)| version.clone())
                .ok_or_else(|| anyhow!("No valid semantic versions available"))?,
        };

        let version_info = provider
            .versions
            .get(&selected_version)
            .context("Selected provider version not found")?;

        let provider_url = self.base_url.join(provider_path)?;

        let binary_url = provider_url.join(&version_info.binary)?;
        let manifest_url = provider_url.join(&version_info.manifest)?;

        let binary = self.get_bytes(binary_url, tx).await?;

        let expected_checksum = version_info
            .checksum
            .strip_prefix("sha256:")
            .unwrap_or(&version_info.checksum);

        let actual_checksum = format!("{:x}", Sha256::digest(&binary));

        if !actual_checksum.eq_ignore_ascii_case(expected_checksum) {
            bail!(
                "Checksum verification failed for provider `{}/{}` version `{}`",
                provider.namespace,
                provider.name,
                selected_version
            );
        }

        let manifest = self.get_text(manifest_url).await?;

        Ok(DownloadedProvider {
            version: selected_version,
            binary,
            manifest,
        })
    }
}

impl StrataRegistry {
    pub async fn new(url: &str) -> Result<Self> {
        let client = StrataRegistryClient::new(url)?;
        client.fetch_registry().await
    }
}
