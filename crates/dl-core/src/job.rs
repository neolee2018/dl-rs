use crate::engine::{CancelHandle, Downloader, Progress};
use crate::error::Result;
use crate::stream::{StreamDownloader, StreamKind};
use crate::DownloadOptions;
use std::path::PathBuf;
use std::sync::Arc;

/// A plain file or a segmented stream; both expose the same handles.
pub enum Job {
    File(Downloader),
    Stream(StreamDownloader),
}

impl Job {
    /// `kind`: "file", "hls", "dash" or None to guess from the URL.
    pub fn new(o: DownloadOptions, kind: Option<&str>) -> Result<Self> {
        let stream = match kind {
            Some("file") => None,
            Some("auto") | Some("") => StreamKind::detect(&o.url),
            Some(k) => StreamKind::from_name(k).or_else(|| StreamKind::detect(&o.url)),
            None => StreamKind::detect(&o.url),
        };
        Ok(match stream {
            Some(k) => Job::Stream(StreamDownloader::new(o, Some(k))?),
            None => Job::File(Downloader::new(o)?),
        })
    }
    pub fn cancel_handle(&self) -> CancelHandle {
        match self {
            Job::File(d) => d.cancel_handle(),
            Job::Stream(d) => d.cancel_handle(),
        }
    }
    pub fn progress(&self) -> Arc<Progress> {
        match self {
            Job::File(d) => d.progress(),
            Job::Stream(d) => d.progress(),
        }
    }
    pub async fn run(&self) -> Result<PathBuf> {
        match self {
            Job::File(d) => d.run().await,
            Job::Stream(d) => d.run().await,
        }
    }
}

impl Job {
    pub fn is_stream(&self) -> bool {
        matches!(self, Job::Stream(_))
    }
}
