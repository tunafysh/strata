pub mod config;
pub mod manifest;
pub mod provider;
pub mod resource;
pub mod schema;

pub enum DownloadProgress {
    Started { total: Option<u64> },
    Progress { downloaded: u64 },
    Finished,
}
