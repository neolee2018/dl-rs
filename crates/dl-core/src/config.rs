use std::path::PathBuf;
use std::time::Duration;

/// Everything a single download needs.
#[derive(Debug, Clone)]
pub struct DownloadOptions {
    pub url: String,
    /// Full output path. When `None`, the name comes from the server and
    /// the file is placed in `dir`.
    pub output: Option<PathBuf>,
    pub dir: PathBuf,
    /// Maximum parallel connections for this download.
    pub connections: usize,
    /// A remaining range smaller than `2 * min_split` is never split.
    pub min_split: u64,
    /// Extra request headers (Cookie, Referer, Authorization, ...).
    pub headers: Vec<(String, String)>,
    pub user_agent: String,
    /// Consecutive failures a worker tolerates before the download fails.
    pub max_retries: u32,
    pub connect_timeout: Duration,
    /// No data for this long on a connection -> reconnect.
    pub read_timeout: Duration,
    /// Global speed limit in bytes per second.
    pub rate_limit: Option<u64>,
    /// `http://`, `https://` or `socks5h://` proxy URL.
    pub proxy: Option<String>,
    /// Honour HTTP(S)_PROXY / system proxy settings when `proxy` is unset.
    pub system_proxy: bool,
    /// Expected SHA-256 (hex) of the finished file.
    pub sha256: Option<String>,
    /// How often progress is flushed to the state file.
    pub save_interval: Duration,
    /// Replace connections slower than this fraction of the average.
    pub slow_ratio: f64,
    /// First retry delay; doubles per consecutive failure, capped at 60 s.
    pub retry_base: Duration,
    /// When the server-chosen name has an unfinished `.dlstate` next to it,
    /// resume that download. A queue that tracks its own files turns this
    /// off so two different downloads never share one name.
    pub resume_existing: bool,
}

impl DownloadOptions {
    pub fn new(url: impl Into<String>) -> Self {
        Self {
            url: url.into(),
            output: None,
            dir: PathBuf::from("."),
            connections: 8,
            min_split: 2 * 1024 * 1024,
            headers: Vec::new(),
            user_agent: format!("dl-rs/{}", env!("CARGO_PKG_VERSION")),
            max_retries: 10,
            connect_timeout: Duration::from_secs(10),
            read_timeout: Duration::from_secs(30),
            rate_limit: None,
            proxy: None,
            system_proxy: true,
            sha256: None,
            save_interval: Duration::from_secs(2),
            slow_ratio: 0.3,
            retry_base: Duration::from_secs(1),
            resume_existing: true,
        }
    }
}
