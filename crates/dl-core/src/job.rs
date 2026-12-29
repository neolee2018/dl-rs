use crate::engine::{CancelHandle, Downloader, Progress};
use crate::error::Result;
use crate::extract::PageDownloader;
use crate::stream::{StreamDownloader, StreamKind};
use crate::DownloadOptions;
use std::path::PathBuf;
use std::sync::Arc;

/// A plain file, a segmented stream, or a web page to parse; all expose
/// the same handles.
pub enum Job {
    File(Downloader),
    Stream(StreamDownloader),
    Page(PageDownloader),
}

impl Job {
    /// `kind`: "file", "hls", "dash", "page", or None/"auto" to guess
    /// streams from the URL.
    pub fn new(o: DownloadOptions, kind: Option<&str>) -> Result<Self> {
        if kind == Some("page") {
            return Ok(Job::Page(PageDownloader::new(o)?));
        }
        let stream = match kind {
            Some("file") => None,
            Some("auto") | Some("") | None => StreamKind::detect(&o.url),
            Some(k) => StreamKind::from_name(k).or_else(|| StreamKind::detect(&o.url)),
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
            Job::Page(d) => d.cancel_handle(),
        }
    }
    pub fn progress(&self) -> Arc<Progress> {
        match self {
            Job::File(d) => d.progress(),
            Job::Stream(d) => d.progress(),
            Job::Page(d) => d.progress(),
        }
    }
    pub async fn run(&self) -> Result<PathBuf> {
        match self {
            Job::File(d) => d.run().await,
            Job::Stream(d) => d.run().await,
            Job::Page(d) => d.run().await,
        }
    }
    pub fn is_stream(&self) -> bool {
        matches!(self, Job::Stream(_))
    }
}
