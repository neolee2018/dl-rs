//! Page parsers: turn a web page URL into the media it plays.
//!
//! * `ytdlp`: bridge to yt-dlp (when installed) for its site extractors
//! * `generic`: built-in parser for pages that embed media directly
//!
//! Only the resolved media URLs come from the parser; the bytes are
//! fetched by our own engines (multi-connection files, HLS/DASH), and
//! separate video and audio are muxed with ffmpeg. DRM is not handled.

pub mod generic;
pub mod ytdlp;

use crate::config::DownloadOptions;
use crate::engine::{CancelHandle, Downloader, Progress};
use crate::error::{DlError, Result};
use crate::stream::{mux, same_origin, StreamDownloader, StreamKind};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering::Relaxed;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use url::Url;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Format {
    pub id: String,
    pub url: String,
    /// "file", "hls" or "dash"
    pub kind: String,
    pub ext: String,
    pub height: Option<u32>,
    /// kbit/s
    pub bitrate: Option<f64>,
    pub vcodec: Option<String>,
    pub acodec: Option<String>,
    /// headers the media server expects (User-Agent, Referer ...)
    pub headers: Vec<(String, String)>,
    pub filesize: Option<u64>,
}

impl Format {
    pub fn has_video(&self) -> bool {
        self.vcodec.as_deref() != Some("none")
    }
    pub fn has_audio(&self) -> bool {
        self.acodec.as_deref() != Some("none")
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PageInfo {
    pub title: Option<String>,
    /// every format found, best guess first
    pub formats: Vec<Format>,
    /// chosen video (or combined) format, when the parser picked one
    pub video: Option<Format>,
    /// chosen separate audio, when the video has none
    pub audio: Option<Format>,
    pub extractor: String,
}

impl PageInfo {
    /// What to download: the parser's choice, else the first format.
    pub fn choice(&self) -> Vec<Format> {
        match (&self.video, &self.audio) {
            (Some(v), Some(a)) => vec![v.clone(), a.clone()],
            (Some(v), None) => vec![v.clone()],
            _ => self.formats.first().cloned().into_iter().collect(),
        }
    }
}

/// Resolve a page: yt-dlp when available (it falls back to its own generic
/// extractor), otherwise the built-in parser.
pub async fn extract(opts: &DownloadOptions) -> Result<PageInfo> {
    if let Some(bin) = ytdlp::path() {
        match ytdlp::extract(&bin, opts).await {
            Ok(info) if !info.choice().is_empty() => return Ok(info),
            Ok(_) => {
                tracing::info!("yt-dlp found no downloadable format; trying the built-in parser")
            }
            Err(e) => tracing::info!("yt-dlp: {e:#}; trying the built-in parser"),
        }
    }
    let client = crate::engine::build_client(opts)?;
    let url = Url::parse(&opts.url).map_err(|e| anyhow::anyhow!("bad URL: {e}"))?;
    let mut rb = client.get(url);
    rb = crate::probe::apply_headers(rb, &opts.headers);
    let resp = rb.send().await?;
    if !resp.status().is_success() {
        return Err(DlError::Status(resp.status().as_u16()));
    }
    let base = resp.url().clone();
    let html = resp.text().await?;
    let info = generic::parse(&html, &base);
    if info.formats.is_empty() {
        let hint = if ytdlp::path().is_none() {
            "; install yt-dlp for site-specific support"
        } else {
            ""
        };
        return Err(anyhow::anyhow!("no media found on the page{hint}").into());
    }
    Ok(info)
}

/// Downloads the media a page plays.
pub struct PageDownloader {
    opts: DownloadOptions,
    cancel: CancelHandle,
    progress: Arc<Progress>,
    current: Arc<Mutex<Option<CancelHandle>>>,
}

fn static_ext(e: &str) -> &'static str {
    match e.to_ascii_lowercase().as_str() {
        "m4a" => "m4a",
        "webm" => "webm",
        "ts" => "ts",
        "aac" => "aac",
        "mkv" => "mkv",
        "mp3" => "mp3",
        "ogg" | "opus" => "ogg",
        _ => "mp4",
    }
}

impl PageDownloader {
    pub fn new(opts: DownloadOptions) -> Result<Self> {
        let progress = Arc::new(Progress::default());
        progress.total.store(u64::MAX, Relaxed);
        Ok(Self {
            opts,
            cancel: CancelHandle::default(),
            progress,
            current: Arc::new(Mutex::new(None)),
        })
    }

    pub fn cancel_handle(&self) -> CancelHandle {
        self.cancel.clone()
    }

    pub fn progress(&self) -> Arc<Progress> {
        self.progress.clone()
    }

    /// Options for one media URL: its own headers, plus the page's
    /// credentials only when the media is on the page's origin.
    fn part_opts(&self, f: &Format, output: PathBuf) -> DownloadOptions {
        let mut o = self.opts.clone();
        o.url = f.url.clone();
        o.output = Some(output);
        let page = Url::parse(&self.opts.url).ok();
        let media = Url::parse(&f.url).ok();
        let same = matches!((&page, &media), (Some(p), Some(m)) if same_origin(p, m));
        let mut headers: Vec<(String, String)> = self
            .opts
            .headers
            .iter()
            .filter(|(k, _)| {
                same || !["cookie", "authorization"]
                    .iter()
                    .any(|c| k.eq_ignore_ascii_case(c))
            })
            .cloned()
            .collect();
        for (k, v) in &f.headers {
            if k.eq_ignore_ascii_case("user-agent") {
                o.user_agent = v.clone();
                continue;
            }
            if k.eq_ignore_ascii_case("cookie") && !same {
                continue;
            }
            headers.retain(|(x, _)| !x.eq_ignore_ascii_case(k));
            headers.push((k.clone(), v.clone()));
        }
        if !headers
            .iter()
            .any(|(k, _)| k.eq_ignore_ascii_case("referer"))
        {
            headers.push(("Referer".into(), self.opts.url.clone()));
        }
        o.headers = headers;
        o
    }

    pub async fn run(&self) -> Result<PathBuf> {
        let info = tokio::select! {
            r = extract(&self.opts) => r?,
            _ = self.cancel.cancelled() => return Err(DlError::Cancelled),
        };
        let parts = info.choice();
        if parts.is_empty() {
            return Err(anyhow::anyhow!("no downloadable format").into());
        }
        let out = self.output_path(&info, &parts);
        let work = crate::stream::parts_dir(&out);
        std::fs::create_dir_all(&work)?;
        *self.progress.file.lock().unwrap() = Some(out.clone());
        self.progress.resumable.store(true, Relaxed);
        let known: Option<u64> = parts.iter().map(|f| f.filesize).sum();
        if let Some(t) = known {
            self.progress.total.store(t, Relaxed);
        }

        // forward cancel to whichever part is running
        let fwd = {
            let cancel = self.cancel.clone();
            let current = self.current.clone();
            tokio::spawn(async move {
                cancel.cancelled().await;
                if let Some(c) = current.lock().unwrap().as_ref() {
                    c.cancel();
                }
            })
        };
        let res = self.download_parts(&parts, &work, known.is_some()).await;
        fwd.abort();
        let files = res?;

        let ff = mux::ffmpeg_path();
        let out2 = out.clone();
        let final_path = tokio::task::spawn_blocking(move || -> Result<PathBuf> {
            let ps: Vec<mux::Part> = files
                .iter()
                .map(|p| mux::Part {
                    path: p.clone(),
                    ext: static_ext(
                        &p.extension()
                            .map(|e| e.to_string_lossy().into_owned())
                            .unwrap_or_default(),
                    ),
                })
                .collect();
            if ps.len() == 1 {
                // already a finished file: keep its container
                let target = out2.with_extension(ps[0].ext);
                std::fs::rename(&ps[0].path, &target)?;
                return Ok(target);
            }
            Ok(mux::finish(&ps, &out2, ff.as_deref())?)
        })
        .await
        .map_err(|e| anyhow::anyhow!(e))??;
        let _ = std::fs::remove_dir_all(&work);
        let size = std::fs::metadata(&final_path).map(|m| m.len()).unwrap_or(0);
        self.progress
            .downloaded
            .store(size.max(self.progress.downloaded.load(Relaxed)), Relaxed);
        self.progress
            .total
            .store(self.progress.downloaded.load(Relaxed), Relaxed);
        *self.progress.file.lock().unwrap() = Some(final_path.clone());
        Ok(final_path)
    }

    fn output_path(&self, info: &PageInfo, parts: &[Format]) -> PathBuf {
        if let Some(o) = &self.opts.output {
            return o.clone();
        }
        let stem = info
            .title
            .as_deref()
            .map(crate::filename::sanitize)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "video".into());
        // sanitize already capped the length (UTF-16 units on Windows,
        // bytes elsewhere); a char count alone let a CJK title past
        // Linux's 255-byte limit
        let ext = if parts.len() == 1 && parts[0].kind == "file" {
            static_ext(&parts[0].ext)
        } else {
            "mp4"
        };
        let name = crate::filename::fit_to_dir(&self.opts.dir, &format!("{stem}.{ext}"));
        let stem = name
            .strip_suffix(&format!(".{ext}"))
            .unwrap_or(&name)
            .to_string();
        let candidate = self.opts.dir.join(&name);
        if crate::stream::parts_dir(&candidate).exists() && self.opts.resume_existing {
            return candidate;
        }
        let mut c = candidate.clone();
        let mut i = 1;
        while c.exists() || crate::stream::parts_dir(&c).exists() {
            c = candidate.with_file_name(format!("{stem} ({i}).{ext}"));
            i += 1;
        }
        c
    }

    async fn download_parts(
        &self,
        parts: &[Format],
        work: &Path,
        known_total: bool,
    ) -> Result<Vec<PathBuf>> {
        let mut files = vec![];
        let mut done_bytes = 0u64;
        for (i, f) in parts.iter().enumerate() {
            let role = if parts.len() == 1 {
                "media"
            } else if i == 0 {
                "video"
            } else {
                "audio"
            };
            let marker = work.join(format!("{role}.done"));
            if let Ok(p) = std::fs::read_to_string(&marker) {
                let p = PathBuf::from(p.trim());
                if p.exists() {
                    done_bytes += std::fs::metadata(&p).map(|m| m.len()).unwrap_or(0);
                    self.progress.downloaded.store(done_bytes, Relaxed);
                    files.push(p);
                    continue;
                }
            }
            let ext = if f.kind == "file" {
                static_ext(&f.ext)
            } else {
                "mp4"
            };
            let target = work.join(format!("{role}.{ext}"));
            let o = self.part_opts(f, target);
            let (child_cancel, child_progress, path) = match f.kind.as_str() {
                "hls" | "dash" => {
                    let k = StreamKind::from_name(&f.kind);
                    let d = StreamDownloader::new(o, k)?;
                    let (c, p) = (d.cancel_handle(), d.progress());
                    *self.current.lock().unwrap() = Some(c.clone());
                    if self.cancel.is_cancelled() {
                        c.cancel();
                    }
                    let r = self.follow(&p, done_bytes, known_total, d.run()).await;
                    (c, p, r)
                }
                _ => {
                    let d = Downloader::new(o)?;
                    let (c, p) = (d.cancel_handle(), d.progress());
                    *self.current.lock().unwrap() = Some(c.clone());
                    if self.cancel.is_cancelled() {
                        c.cancel();
                    }
                    let r = self.follow(&p, done_bytes, known_total, d.run()).await;
                    (c, p, r)
                }
            };
            let _ = child_cancel;
            let path = match path {
                Err(DlError::Status(st)) => {
                    let u = Url::parse(&f.url).map_err(|e| anyhow::anyhow!("{e}"))?;
                    return Err(crate::stream::refused(st, &format!("the {role}"), &u));
                }
                other => other?,
            };
            done_bytes += child_progress.downloaded();
            self.progress.downloaded.store(done_bytes, Relaxed);
            std::fs::write(&marker, path.to_string_lossy().as_bytes())?;
            files.push(path);
        }
        *self.current.lock().unwrap() = None;
        Ok(files)
    }

    /// Run a part while mirroring its numbers into the page's progress.
    async fn follow(
        &self,
        child: &Arc<Progress>,
        base: u64,
        known_total: bool,
        fut: impl std::future::Future<Output = Result<PathBuf>>,
    ) -> Result<PathBuf> {
        tokio::pin!(fut);
        loop {
            tokio::select! {
                r = &mut fut => {
                    self.progress.connections.store(0, Relaxed);
                    return r;
                }
                _ = tokio::time::sleep(Duration::from_millis(200)) => {
                    self.progress.downloaded.store(base + child.downloaded(), Relaxed);
                    self.progress.connections.store(child.connections(), Relaxed);
                    if !known_total {
                        if let Some(t) = child.total() {
                            self.progress.total.store(base + t, Relaxed);
                        }
                    }
                }
            }
        }
    }
}
