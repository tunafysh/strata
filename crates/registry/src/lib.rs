use std::str::FromStr;

use anyhow::{Context, Result, bail};
use futures_util::StreamExt;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use strata_core::{DownloadProgress, config::StrataConfiguration, manifest::ProviderAddress};
use tokio::sync::mpsc;
use url::Url;

use crate::{strata::StrataRegistry, terraform::TerraformRegistryClient};

pub mod strata;
pub mod terraform;

pub(crate) fn ensure_trailing_slash(mut url: Url) -> Url {
    if !url.path().ends_with('/') {
        let path = format!("{}/", url.path());
        url.set_path(&path);
    }

    url
}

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

impl RemoteProviderAddress {
    pub async fn terraform_resolve(&self, config: &StrataConfiguration) -> Result<ProviderAddress> {
        let client = TerraformRegistryClient::new();

        let registries = match &self.registry {
            Some(registry) => config
                .terraform_registries
                .get(registry)
                .into_iter()
                .collect::<Vec<_>>(),
            None => config.terraform_registries.values().collect(),
        };

        let mut matches = Vec::new();

        for registry in registries {
            let address = ProviderAddress {
                name: self.name.clone(),
                author: self.author.clone(),
                registry: registry.clone(),
            };

            match client.fetch_versions(&address).await {
                Ok(_) => matches.push(address),
                Err(error) if is_registry_not_found(&error) => continue,
                Err(error) => return Err(error),
            }
        }

        match matches.len() {
            0 => bail!(
                "provider {}/{} was not found in configured Terraform registries",
                self.author,
                self.name
            ),
            1 => Ok(matches.remove(0)),
            _ => bail!(
                "provider {}/{} exists in multiple Terraform registries; specify one explicitly",
                self.author,
                self.name
            ),
        }
    }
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
                }
                else {
                    return self.terraform_resolve(config).await;
                }
            }

            let registry = match matches.len() {
                0 => bail!("provider {}/{} not found", self.author, self.name),
                1 => matches.remove(0),
                _ => bail!("provider {}/{} found in multiple registries. Please specify", self.author, self.name),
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
        let parts: Vec<&str> = value.split('/').collect();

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