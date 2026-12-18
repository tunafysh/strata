use anyhow::{Context, Result};
use futures_util::StreamExt;
use reqwest::Client;
use strata_core::DownloadProgress;
use tokio::sync::mpsc;
use url::Url;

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
