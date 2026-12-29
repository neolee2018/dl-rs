//! Side-car progress file: `<name>.dlstate`.

use serde::{Deserialize, Serialize};
use std::io::Write;
use std::path::{Path, PathBuf};

pub const STATE_VERSION: u32 = 1;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SavedState {
    pub v: u32,
    pub url: String,
    pub final_url: String,
    pub total: u64,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    /// `[start, end, written]`, end exclusive, written is an absolute offset.
    pub segments: Vec<[u64; 3]>,
    /// SHA-256 of the first `HEAD_SAMPLE` bytes, kept when the server sends
    /// neither ETag nor Last-Modified so a resume can still tell whether
    /// the remote file changed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head_sha: Option<String>,
}

pub const HEAD_SAMPLE: u64 = 64 * 1024;

impl SavedState {
    pub fn load(path: &Path) -> Option<Self> {
        let data = std::fs::read(path).ok()?;
        let s: SavedState = serde_json::from_slice(&data).ok()?;
        (s.v == STATE_VERSION).then_some(s)
    }

    /// Write to `<path>.tmp`, fsync, then rename over the old file so a
    /// crash never leaves a half-written state file behind.
    pub fn save_atomic(&self, path: &Path) -> std::io::Result<()> {
        let tmp = tmp_path(path);
        {
            let mut f = std::fs::File::create(&tmp)?;
            f.write_all(&serde_json::to_vec(self).expect("serialize state"))?;
            f.sync_all()?;
        }
        std::fs::rename(&tmp, path)
    }

    pub fn downloaded(&self) -> u64 {
        self.segments.iter().map(|s| s[2] - s[0]).sum()
    }
}

fn tmp_path(path: &Path) -> PathBuf {
    let mut s = path.as_os_str().to_owned();
    s.push(".tmp");
    PathBuf::from(s)
}

/// `<final>.dlpart` and `<final>.dlstate`
pub fn side_paths(final_path: &Path) -> (PathBuf, PathBuf) {
    let add = |ext: &str| {
        let mut s = final_path.as_os_str().to_owned();
        s.push(ext);
        PathBuf::from(s)
    };
    (add(".dlpart"), add(".dlstate"))
}
