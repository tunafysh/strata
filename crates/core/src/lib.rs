pub mod config;
pub mod manifest;
pub mod provider;
pub mod resource;
pub mod schema;

/// Progress events emitted while downloading a provider archive or binary.
pub enum DownloadProgress {
    /// Download started; `total` is populated when the server provides `Content-Length`.
    Started { total: Option<u64> },
    /// Cumulative number of bytes received so far.
    Progress { downloaded: u64 },
    /// Transfer completed and the full payload has been buffered.
    Finished,
}
