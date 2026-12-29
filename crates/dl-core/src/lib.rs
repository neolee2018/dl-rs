//! dl-core: a lightweight multi-connection download engine.
//!
//! Design (inspired by how IDM works internally):
//! * probe with `Range: bytes=0-` and keep that connection as worker #0
//! * dynamic segmentation: an idle worker takes the largest remaining
//!   range and splits it in half (never below `min_split`)
//! * the output file is pre-allocated and every worker writes at its own
//!   offset, so there is no "assemble parts" step at the end
//! * progress is persisted to a side-car `.dlstate` file
//!   (snapshot -> fsync data -> atomic rename of the state file)
//! * resume is validated with ETag / Last-Modified (`If-Range`)

pub mod config;
pub mod engine;
pub mod error;
pub mod extract;
pub mod fileio;
pub mod filename;
pub mod job;
pub mod probe;
pub mod ratelimit;
pub mod segments;
pub mod state;
pub mod stream;

pub use config::DownloadOptions;
pub use engine::{CancelHandle, Downloader, Progress};
pub use error::DlError;
pub use extract::{PageDownloader, PageInfo};
pub use job::Job;
pub use stream::{StreamDownloader, StreamKind};
