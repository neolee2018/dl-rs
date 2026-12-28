use std::time::Duration;

#[derive(Debug, thiserror::Error)]
pub enum DlError {
    #[error("download cancelled; progress saved, run again to resume")]
    Cancelled,
    #[error("the file changed on the server (ETag/Last-Modified mismatch)")]
    FileChanged,
    #[error("server ignored the Range header on a segment request")]
    RangeIgnored,
    #[error("unexpected Content-Range from server: {0}")]
    BadContentRange(String),
    #[error("HTTP status {0}")]
    Status(u16),
    #[error("server asked us to slow down (HTTP {status})")]
    Throttled {
        status: u16,
        retry_after: Option<Duration>,
    },
    #[error("no data received for {0:?}")]
    ReadTimeout(Duration),
    #[error("size mismatch: expected {expected} bytes, got {actual}")]
    SizeMismatch { expected: u64, actual: u64 },
    #[error("SHA-256 mismatch: expected {expected}, got {actual}")]
    HashMismatch { expected: String, actual: String },
    #[error("too many failures, last error: {0}")]
    TooManyFailures(String),
    #[error(transparent)]
    Http(#[from] reqwest::Error),
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Other(#[from] anyhow::Error),
}

impl DlError {
    /// Errors that retrying cannot fix.
    pub fn is_fatal(&self) -> bool {
        match self {
            DlError::Cancelled
            | DlError::FileChanged
            | DlError::RangeIgnored
            | DlError::SizeMismatch { .. }
            | DlError::HashMismatch { .. }
            | DlError::TooManyFailures(_) => true,
            // 4xx other than 408/429 will not get better by retrying
            DlError::Status(s) => (400..500).contains(s) && *s != 408 && *s != 429,
            DlError::Io(e) => e.kind() == std::io::ErrorKind::StorageFull,
            _ => false,
        }
    }
}

pub type Result<T> = std::result::Result<T, DlError>;
