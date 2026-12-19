use std::collections::BTreeMap;

use anyhow::{Context, Result, anyhow, bail};
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::from_str;
use sha2::{Digest, Sha256};
use strata_core::DownloadProgress;
use url::Url;

use crate::{download_bytes, ensure_trailing_slash};

/// Metadata from a Strata registry's `provider.json` listing available versions.
#[derive(Debug, Serialize, Deserialize)]
pub struct ProviderMetadata {
    pub name: String,
    pub namespace: String,
    pub versions: BTreeMap<String, ProviderVersion>,
}

/// Download paths and expected SHA-256 checksum for one Strata provider version.
#[derive(Debug, Serialize, Deserialize)]
pub struct ProviderVersion {
    pub binary: String,
    pub manifest: String,
    pub checksum: String,
}

/// Entry in a Strata registry index (`registry.json`) pointing to a provider directory.
#[derive(Debug, Serialize, Deserialize)]
pub struct RegistryProvider {
    pub description: String,
    pub path: String,
}

fn default_base_url() -> Url {
    Url::parse("https://example.com").unwrap()
}

/// Decoded `registry.json` index from a decentralized Strata provider registry.
#[derive(Debug, Serialize, Deserialize)]
pub struct StrataRegistry {
    pub api_version: u16,
    pub providers: BTreeMap<String, RegistryProvider>,
    #[serde(skip, default = "default_base_url")]
    pub base_url: Url,
}

/// Verified WASM binary and TOML manifest downloaded from a Strata registry.
pub struct DownloadedProvider {
    pub version: String,
    pub binary: Vec<u8>,
    pub manifest: String,
}

/// HTTP client for fetching and verifying WASM providers from a Strata registry.
pub struct StrataRegistryClient {
    client: Client,
    base_url: Url,
}

impl StrataRegistryClient {
    /// Creates a client rooted at `base_url`, ensuring a trailing `/` so relative `join()` paths resolve under it.
    pub fn new(base_url: &str) -> Result<Self> {
        let base_url = Url::parse(base_url)
            .with_context(|| format!("invalid Strata registry URL `{base_url}`"))?;

        Ok(Self {
            client: Client::new(),
            base_url: ensure_trailing_slash(base_url),
        })
    }

    pub fn base_url(&self) -> Url {
        self.base_url.clone()
    }

    pub fn base_url_to_string(&self) -> String {
        self.base_url.to_string()
    }

    async fn get_text(&self, url: Url) -> Result<String> {
        self.client
            .get(url.clone())
            .send()
            .await
            .with_context(|| format!("failed to fetch `{url}`"))?
            .error_for_status()
            .with_context(|| format!("registry returned an error for `{url}`"))?
            .text()
            .await
            .with_context(|| format!("failed to read response body from `{url}`"))
    }

    /// Fetches and validates `registry.json` (requires `api_version == 1`).
    #[tracing::instrument(level = "debug", skip(self))]
    pub async fn fetch_registry(&self) -> Result<StrataRegistry> {
        let url = self
            .base_url
            .join("registry.json")
            .context("failed to construct registry index URL")?;
        tracing::debug!(registry_url = %url, "Fetching Strata registry index");
        let content = self.get_text(url.clone()).await?;

        let registry: StrataRegistry = from_str(&content)
            .with_context(|| format!("failed to parse registry index from `{url}`"))?;

        if registry.api_version != 1 {
            bail!("Unsupported registry API version: {}", registry.api_version);
        }

        tracing::debug!(
            providers = registry.providers.len(),
            "Fetched Strata registry index"
        );
        Ok(registry)
    }

    /// Fetches `provider.json` for `address` (`namespace/name`) and verifies it matches `address`.
    #[tracing::instrument(level = "debug", skip(self, registry), fields(provider = address))]
    pub async fn fetch_provider(
        &self,
        registry: &StrataRegistry,
        address: &str,
    ) -> Result<ProviderMetadata> {
        let entry = registry
            .providers
            .get(address)
            .ok_or_else(|| anyhow!("Provider `{address}` not found in registry"))?;

        let provider_url = self
            .base_url
            .join(&entry.path)
            .with_context(|| format!("invalid provider path `{}` in registry", entry.path))?;
        let metadata_url = provider_url
            .join("provider.json")
            .context("failed to construct provider metadata URL")?;

        let content = self.get_text(metadata_url.clone()).await?;
        let metadata: ProviderMetadata = from_str(&content)
            .with_context(|| format!("failed to parse provider metadata from `{metadata_url}`"))?;

        let (namespace, name) = address
            .split_once('/')
            .ok_or_else(|| anyhow!("Invalid provider address `{address}`"))?;

        if metadata.namespace != namespace || metadata.name != name {
            bail!("Provider metadata does not match address `{address}`");
        }

        Ok(metadata)
    }

    /// Downloads the requested (or highest semver) provider binary, verifies its SHA-256 checksum, and fetches its manifest.
    #[tracing::instrument(
        level = "info",
        skip(self, provider, provider_path, tx),
        fields(
            provider = %format!("{}/{}", provider.namespace, provider.name),
            requested_version = version.unwrap_or("latest")
        )
    )]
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

        let provider_url = self
            .base_url
            .join(provider_path)
            .with_context(|| format!("invalid provider path `{provider_path}`"))?;

        let binary_url = provider_url
            .join(&version_info.binary)
            .with_context(|| format!("invalid provider binary path `{}`", version_info.binary))?;
        let manifest_url = provider_url.join(&version_info.manifest).with_context(|| {
            format!("invalid provider manifest path `{}`", version_info.manifest)
        })?;

        let binary = download_bytes(&self.client, binary_url, &tx, "provider binary").await?;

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
        tracing::info!(
            provider = %format!("{}/{}", provider.namespace, provider.name),
            version = %selected_version,
            bytes = binary.len(),
            "Downloaded and verified Strata provider"
        );

        Ok(DownloadedProvider {
            version: selected_version,
            binary,
            manifest,
        })
    }
}

impl StrataRegistry {
    /// Convenience helper that constructs a [`StrataRegistryClient`] and fetches `registry.json`.
    pub async fn new(url: &str) -> Result<Self> {
        let client = StrataRegistryClient::new(url)?;
        let registry = client.fetch_registry().await?;

        Ok(Self {
            base_url: client.base_url(),
            ..registry
        })
    }

    pub fn base_url(&self) -> Url {
        self.base_url.clone()
    }

    pub fn base_url_to_string(&self) -> String {
        self.base_url.to_string()
    }
}
