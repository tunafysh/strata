use std::str::FromStr;

use anyhow::{Context, Result, bail};
use futures_util::StreamExt;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use strata_core::{DownloadProgress, config::StrataConfiguration, manifest::ProviderAddress};
use tokio::sync::mpsc;
use url::Url;

use crate::{
    strata::{StrataRegistry, StrataRegistryClient},
    terraform::TerraformRegistryClient,
};

pub mod strata;
pub mod terraform;

pub(crate) fn ensure_trailing_slash(mut url: Url) -> Url {
    if !url.path().ends_with('/') {
        let path = format!("{}/", url.path());
        url.set_path(&path);
    }

    url
}

pub(crate) fn select_version<'a>(
    requested: Option<&str>,
    available: impl IntoIterator<Item = &'a str> + Clone,
    missing_message: impl FnOnce(&str) -> String,
    no_valid_message: &str,
) -> Result<String> {
    match requested {
        Some(version) => {
            if !available.into_iter().any(|entry| entry == version) {
                bail!("{}", missing_message(version));
            }
            Ok(version.to_owned())
        }
        None => available
            .into_iter()
            .filter_map(|version| {
                semver::Version::parse(version)
                    .ok()
                    .map(|parsed| (parsed, version))
            })
            .max_by(|a, b| a.0.cmp(&b.0))
            .map(|(_, version)| version.to_owned())
            .ok_or_else(|| anyhow::anyhow!("{no_valid_message}")),
    }
}

pub(crate) fn verify_sha256(bytes: &[u8], expected_checksum: &str) -> bool {
    let expected = expected_checksum
        .strip_prefix("sha256:")
        .unwrap_or(expected_checksum);
    let actual = format!("{:x}", Sha256::digest(bytes));
    actual.eq_ignore_ascii_case(expected)
}

#[tracing::instrument(
    level = "debug",
    skip(client, tx),
    fields(url = %url, label = context_label)
)]
pub(crate) async fn download_bytes(
    client: &Client,
    url: Url,
    tx: &mpsc::Sender<DownloadProgress>,
    context_label: &str,
) -> Result<Vec<u8>> {
    let response = client
        .get(url.clone())
        .send()
        .await
        .with_context(|| format!("failed to request {context_label} from `{url}`"))?
        .error_for_status()
        .with_context(|| format!("registry returned an error for {context_label} at `{url}`"))?;

    let total = response.content_length();
    tracing::debug!(total_bytes = ?total, "Starting download");
    let _ = tx.send(DownloadProgress::Started { total }).await;

    let mut stream = response.bytes_stream();
    let mut bytes = Vec::new();
    let mut downloaded = 0u64;

    while let Some(chunk) = stream.next().await {
        let chunk = chunk.with_context(|| format!("failed to download {context_label}"))?;
        downloaded += chunk.len() as u64;
        bytes.extend_from_slice(&chunk);
        let _ = tx.send(DownloadProgress::Progress { downloaded }).await;
    }

    tracing::debug!(bytes = downloaded, "Completed download");
    let _ = tx.send(DownloadProgress::Finished).await;
    Ok(bytes)
}

fn is_registry_not_found(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause
            .downcast_ref::<reqwest::Error>()
            .and_then(reqwest::Error::status)
            == Some(reqwest::StatusCode::NOT_FOUND)
    })
}

// Two-part provider identity (meant for installing providers instead of typing registry.terraform.io/namespace/provider you can just type namespace/provider.)
#[derive(Debug, Default, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct RemoteProviderAddress {
    pub name: String,
    pub author: String,
    pub registry: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderRuntimeKind {
    Strata,
    Terraform,
}

impl RemoteProviderAddress {
    /// Resolves both the provider address and its runtime from registry metadata.
    #[tracing::instrument(
        level = "debug",
        skip(self, config),
        fields(
            author = %self.author,
            name = %self.name,
            registry = ?self.registry
        )
    )]
    pub async fn resolve_runtime(
        &self,
        config: &StrataConfiguration,
    ) -> Result<(ProviderAddress, ProviderRuntimeKind)> {
        if let Some(registry_name) = &self.registry {
            let strata = find_strata_registry(config, registry_name);
            let terraform = find_terraform_registry(config, registry_name);
            match (strata, terraform) {
                (Some(_), Some(_)) => bail!(
                    "registry name `{registry_name}` is ambiguous between Strata and Terraform registries"
                ),
                (Some(url), None) => {
                    let client = StrataRegistryClient::new(url)?;
                    let registry = client.fetch_registry().await?;
                    let key = format!("{}/{}", self.author, self.name);
                    if !registry.providers.contains_key(&key) {
                        bail!(
                            "provider `{key}` was not found in Strata registry `{registry_name}`"
                        );
                    }
                    return Ok((
                        ProviderAddress {
                            name: self.name.clone(),
                            author: self.author.clone(),
                            registry: url.clone(),
                        },
                        ProviderRuntimeKind::Strata,
                    ));
                }
                (None, Some(registry_host)) => {
                    return Ok((
                        self.terraform_resolve_registries(&[registry_host]).await?,
                        ProviderRuntimeKind::Terraform,
                    ));
                }
                (None, None) => bail!("unknown registry: {registry_name}"),
            }
        }

        let key = format!("{}/{}", self.author, self.name);
        let mut strata_matches = Vec::new();
        for url in config.strata_registries.values() {
            let client = StrataRegistryClient::new(url)?;
            let registry = client.fetch_registry().await?;
            if registry.providers.contains_key(&key) {
                strata_matches.push(url.clone());
            }
        }
        let terraform_match = if config.terraform_registries.is_empty() {
            None
        } else {
            match self.terraform_resolve(config).await {
                Ok(address) => Some(address),
                Err(error)
                    if format!("{error:#}")
                        .contains("was not found in configured Terraform registries") =>
                {
                    None
                }
                Err(error) => return Err(error),
            }
        };
        if strata_matches.len() > 1 || (!strata_matches.is_empty() && terraform_match.is_some()) {
            bail!(
                "provider `{key}` is available from multiple configured registries; specify a registry"
            );
        }
        if let Some(url) = strata_matches.pop() {
            return Ok((
                ProviderAddress {
                    name: self.name.clone(),
                    author: self.author.clone(),
                    registry: url,
                },
                ProviderRuntimeKind::Strata,
            ));
        }
        if let Some(address) = terraform_match {
            return Ok((address, ProviderRuntimeKind::Terraform));
        }
        bail!("provider `{key}` was not found in configured Strata or Terraform registries")
    }

    #[tracing::instrument(
        level = "debug",
        skip(self, config),
        fields(author = %self.author, name = %self.name, registry = ?self.registry)
    )]
    pub async fn terraform_resolve(&self, config: &StrataConfiguration) -> Result<ProviderAddress> {
        let registries = match &self.registry {
            Some(registry) => find_terraform_registry(config, registry)
                .into_iter()
                .collect::<Vec<_>>(),
            None => config.terraform_registries.values().collect(),
        };

        self.terraform_resolve_registries(&registries).await
    }

    async fn terraform_resolve_registries(
        &self,
        registries: &[&String],
    ) -> Result<ProviderAddress> {
        let client = TerraformRegistryClient::new();
        let mut matches = Vec::new();

        for registry in registries {
            let address = ProviderAddress {
                name: self.name.clone(),
                author: self.author.clone(),
                registry: normalize_terraform_registry(registry).to_owned(),
            };

            match client.fetch_versions(&address).await {
                Ok(_) => matches.push(address),
                Err(error) if is_registry_not_found(&error) => continue,
                Err(error) => return Err(error),
            }
        }

        if matches.is_empty() {
            bail!(
                "provider {}/{} was not found in configured Terraform registries",
                self.author,
                self.name
            );
        }

        Ok(matches.remove(0))
    }
    #[tracing::instrument(
        level = "debug",
        skip(self, config),
        fields(author = %self.author, name = %self.name, registry = ?self.registry)
    )]
    pub async fn resolve(&self, config: &StrataConfiguration) -> Result<ProviderAddress> {
        let strata_registries = config.strata_registries.clone();
        let terraform_registries = config.terraform_registries.clone();

        if let Some(registry) = &self.registry {
            if !strata_registries.contains_key(registry)
                && !terraform_registries.contains_key(registry)
            {
                bail!("unknown registry: {registry}");
            }

            let registry = strata_registries
                .get(registry)
                .or_else(|| terraform_registries.get(registry))
                .context("registry not found")?
                .clone();

            Ok(ProviderAddress {
                name: self.name.clone(),
                author: self.author.clone(),
                registry,
            })
        } else {
            let strata_registries = futures_util::future::try_join_all(
                strata_registries
                    .values()
                    .map(|e| async { StrataRegistry::new(e).await }),
            )
            .await?;

            let mut matches = Vec::new();

            for strata_registry in strata_registries {
                let provider_key = format!("{}/{}", self.author, self.name);

                if strata_registry.providers.contains_key(&provider_key) {
                    matches.push(strata_registry.base_url_to_string());
                } else {
                    return self.terraform_resolve(config).await;
                }
            }

            let registry = match matches.len() {
                0 => bail!("provider {}/{} not found", self.author, self.name),
                1 => matches.remove(0),
                _ => bail!(
                    "provider {}/{} found in multiple registries. Please specify",
                    self.author,
                    self.name
                ),
            };

            Ok(ProviderAddress {
                name: self.name.clone(),
                author: self.author.clone(),
                registry,
            })
        }
    }
}

impl FromStr for RemoteProviderAddress {
    type Err = anyhow::Error;

    fn from_str(value: &str) -> Result<Self> {
        if value.is_empty() || value.contains('\\') || value.chars().any(char::is_whitespace) {
            bail!(
                "invalid provider address '{value}': expected author/name or registry/author/name"
            );
        }

        let parts: Vec<&str> = value.split('/').collect();
        if parts
            .iter()
            .any(|part| part.is_empty() || *part == "." || *part == "..")
        {
            bail!(
                "invalid provider address '{value}': expected author/name or registry/author/name"
            );
        }

        match parts.as_slice() {
            [author, name] => Ok(Self {
                author: author.to_string(),
                name: name.to_string(),
                registry: None,
            }),

            [registry, author, name] => Ok(Self {
                registry: Some(registry.to_string()),
                author: author.to_string(),
                name: name.to_string(),
            }),

            _ => bail!(
                "invalid provider address '{value}': expected author/name or registry/author/name"
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sha2::{Digest, Sha256};
    use std::{
        collections::BTreeMap,
        io::{Cursor, Write},
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
    };
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
    };
    use zip::{ZipWriter, write::SimpleFileOptions};

    static NEXT_TEMP: AtomicUsize = AtomicUsize::new(0);

    struct TempDir(std::path::PathBuf);

    impl TempDir {
        fn new() -> Self {
            let id = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir()
                .join(format!("strata-registry-test-{}-{id}", std::process::id()));
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    async fn spawn_http_mock(
        routes: Arc<BTreeMap<String, (u16, String, Vec<u8>)>>,
    ) -> (String, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let routes = Arc::clone(&routes);
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let Ok(n) = stream.read(&mut buf).await else {
                        return;
                    };
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let path = req
                        .lines()
                        .next()
                        .and_then(|line| line.split_whitespace().nth(1))
                        .unwrap_or("/");
                    let (status, content_type, body) = routes
                        .get(path)
                        .cloned()
                        .unwrap_or_else(|| (404, "text/plain".to_owned(), b"not found".to_vec()));
                    let reason = if status == 200 { "OK" } else { "Not Found" };
                    let header = format!(
                        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = stream.write_all(header.as_bytes()).await;
                    let _ = stream.write_all(&body).await;
                });
            }
        });
        (format!("http://{addr}"), handle)
    }

    #[test]
    fn remote_provider_address_rejects_invalid_references() {
        for valid in ["hashicorp/local", "terraform/hashicorp/local"] {
            assert!(valid.parse::<RemoteProviderAddress>().is_ok());
        }
        for invalid in [
            "",
            "local",
            "/local",
            "hashicorp/",
            "a//b",
            "a/b/c/d",
            "../local",
            "hashicorp/..",
            "hashicorp/local name",
        ] {
            assert!(
                invalid.parse::<RemoteProviderAddress>().is_err(),
                "expected `{invalid}` to fail parsing"
            );
        }
    }

    #[tokio::test]
    async fn resolve_runtime_auto_detects_wasm_and_terraform_and_resolves_versions() {
        let wasm_v1 = b"wasm-v1".to_vec();
        let wasm_v2 = b"wasm-v2".to_vec();
        let wasm_v1_sum = format!("sha256:{:x}", Sha256::digest(&wasm_v1));
        let wasm_v2_sum = format!("sha256:{:x}", Sha256::digest(&wasm_v2));

        let mut tf_zip_buf = Cursor::new(Vec::new());
        {
            let mut zip = ZipWriter::new(&mut tf_zip_buf);
            zip.start_file(
                "terraform-provider-local_v2.5.0",
                SimpleFileOptions::default(),
            )
            .unwrap();
            zip.write_all(b"#!/bin/sh\n").unwrap();
            zip.finish().unwrap();
        }
        let tf_zip = tf_zip_buf.into_inner();
        let tf_sum = format!("{:x}", Sha256::digest(&tf_zip));

        let strata_routes = Arc::new(BTreeMap::from([
            (
                "/registry.json".to_owned(),
                (
                    200,
                    "application/json".to_owned(),
                    serde_json::json!({
                        "api_version": 1,
                        "providers": {
                            "example/file": {
                                "description": "File WASM provider",
                                "path": "providers/example/file/"
                            },
                            "shared/dual": {
                                "description": "Ambiguous provider",
                                "path": "providers/shared/dual/"
                            }
                        }
                    })
                    .to_string()
                    .into_bytes(),
                ),
            ),
            (
                "/providers/example/file/provider.json".to_owned(),
                (
                    200,
                    "application/json".to_owned(),
                    serde_json::json!({
                        "name": "file",
                        "namespace": "example",
                        "versions": {
                            "0.1.0": {
                                "binary": "0.1.0/provider.wasm",
                                "manifest": "0.1.0/manifest.toml",
                                "checksum": wasm_v1_sum
                            },
                            "0.2.0": {
                                "binary": "0.2.0/provider.wasm",
                                "manifest": "0.2.0/manifest.toml",
                                "checksum": wasm_v2_sum
                            }
                        }
                    })
                    .to_string()
                    .into_bytes(),
                ),
            ),
            (
                "/providers/example/file/0.2.0/provider.wasm".to_owned(),
                (200, "application/octet-stream".to_owned(), wasm_v2.clone()),
            ),
            (
                "/providers/example/file/0.2.0/manifest.toml".to_owned(),
                (
                    200,
                    "text/plain".to_owned(),
                    b"version = \"0.2.0\"\n".to_vec(),
                ),
            ),
        ]));
        let (strata_url, strata_server) = spawn_http_mock(strata_routes).await;

        let tf_routes = Arc::new(BTreeMap::from([
            (
                "/.well-known/terraform.json".to_owned(),
                (
                    200,
                    "application/json".to_owned(),
                    serde_json::json!({ "providers.v1": "/v1/providers/" })
                        .to_string()
                        .into_bytes(),
                ),
            ),
            (
                "/v1/providers/hashicorp/local/versions".to_owned(),
                (
                    200,
                    "application/json".to_owned(),
                    serde_json::json!({
                        "versions": [
                            { "version": "2.4.0", "protocols": ["5.0"], "platforms": [{"os": "linux", "arch": "amd64"}] },
                            { "version": "2.5.0", "protocols": ["5.0"], "platforms": [{"os": "linux", "arch": "amd64"}] }
                        ]
                    })
                    .to_string()
                    .into_bytes(),
                ),
            ),
            (
                "/v1/providers/hashicorp/local/2.5.0/download/linux/amd64".to_owned(),
                (
                    200,
                    "application/json".to_owned(),
                    serde_json::json!({
                        "protocols": ["5.0"],
                        "os": "linux",
                        "arch": "amd64",
                        "filename": "terraform-provider-local_2.5.0_linux_amd64.zip",
                        "download_url": "/downloads/local_2.5.0.zip",
                        "shasum": tf_sum
                    })
                    .to_string()
                    .into_bytes(),
                ),
            ),
            (
                "/downloads/local_2.5.0.zip".to_owned(),
                (200, "application/zip".to_owned(), tf_zip),
            ),
            (
                "/v1/providers/shared/dual/versions".to_owned(),
                (
                    200,
                    "application/json".to_owned(),
                    serde_json::json!({ "versions": [{ "version": "1.0.0" }] })
                        .to_string()
                        .into_bytes(),
                ),
            ),
        ]));
        let (tf_url, tf_server) = spawn_http_mock(tf_routes).await;

        let config = StrataConfiguration {
            strata_registries: BTreeMap::from([("strata".to_owned(), strata_url.clone())]),
            terraform_registries: BTreeMap::from([("terraform".to_owned(), tf_url.clone())]),
        };

        // Automatic WASM detection + latest version resolution
        let (wasm_addr, wasm_kind) = "example/file"
            .parse::<RemoteProviderAddress>()
            .unwrap()
            .resolve_runtime(&config)
            .await
            .unwrap();
        assert_eq!(wasm_kind, ProviderRuntimeKind::Strata);
        assert_eq!(wasm_addr.registry, strata_url);

        let client = StrataRegistryClient::new(&wasm_addr.registry).unwrap();
        let registry = client.fetch_registry().await.unwrap();
        let metadata = client
            .fetch_provider(&registry, "example/file")
            .await
            .unwrap();
        let (tx, _rx) = mpsc::channel(8);
        let downloaded = client
            .download_provider(
                &metadata,
                &registry.providers["example/file"].path,
                None,
                tx,
            )
            .await
            .unwrap();
        assert_eq!(downloaded.version, "0.2.0");
        assert_eq!(downloaded.binary, wasm_v2);

        // Automatic Terraform detection + latest version + binary installation
        let (tf_addr, tf_kind) = "hashicorp/local"
            .parse::<RemoteProviderAddress>()
            .unwrap()
            .resolve_runtime(&config)
            .await
            .unwrap();
        assert_eq!(tf_kind, ProviderRuntimeKind::Terraform);
        assert_eq!(tf_addr.registry, tf_url);

        let temp = TempDir::new();
        let (tx, _rx) = mpsc::channel(8);
        let installed = TerraformRegistryClient::new()
            .install(&tf_addr, None, "linux_amd64", &temp.0, tx)
            .await
            .unwrap();
        assert_eq!(installed.version, "2.5.0");
        assert!(
            temp.0
                .join(".strata/terraform-providers/hashicorp/local/provider")
                .is_file()
        );
        assert!(
            temp.0
                .join(".strata/terraform-providers/hashicorp/local/manifest.toml")
                .is_file()
        );

        // Ambiguous provider across WASM and Terraform requires explicit registry
        let ambiguous = "shared/dual"
            .parse::<RemoteProviderAddress>()
            .unwrap()
            .resolve_runtime(&config)
            .await
            .unwrap_err();
        assert!(format!("{ambiguous:#}").contains("multiple configured registries"));

        let (_, explicit_wasm) = "strata/shared/dual"
            .parse::<RemoteProviderAddress>()
            .unwrap()
            .resolve_runtime(&config)
            .await
            .unwrap();
        assert_eq!(explicit_wasm, ProviderRuntimeKind::Strata);

        let (_, explicit_tf) = "terraform/shared/dual"
            .parse::<RemoteProviderAddress>()
            .unwrap()
            .resolve_runtime(&config)
            .await
            .unwrap();
        assert_eq!(explicit_tf, ProviderRuntimeKind::Terraform);

        // Missing provider fails clearly
        let missing = "unknown/missing"
            .parse::<RemoteProviderAddress>()
            .unwrap()
            .resolve_runtime(&config)
            .await
            .unwrap_err();
        assert!(format!("{missing:#}").contains("was not found"));

        strata_server.abort();
        tf_server.abort();
    }
}

fn find_strata_registry<'a>(
    config: &'a StrataConfiguration,
    registry_name: &str,
) -> Option<&'a String> {
    config.strata_registries.get(registry_name).or_else(|| {
        let normalized = registry_name.trim_end_matches('/');
        config.strata_registries.values().find(|url| {
            let trimmed = url.trim_end_matches('/');
            trimmed == normalized
                || Url::parse(trimmed)
                    .ok()
                    .and_then(|parsed| parsed.host_str().map(|host| host == normalized))
                    .unwrap_or(false)
        })
    })
}

fn find_terraform_registry<'a>(
    config: &'a StrataConfiguration,
    registry_name: &str,
) -> Option<&'a String> {
    config.terraform_registries.get(registry_name).or_else(|| {
        let normalized = normalize_terraform_registry(registry_name);
        config
            .terraform_registries
            .values()
            .find(|value| normalize_terraform_registry(value) == normalized)
    })
}

fn normalize_terraform_registry(value: &str) -> &str {
    let trimmed = value.trim_end_matches('/');
    trimmed.strip_prefix("https://").unwrap_or(trimmed)
}
