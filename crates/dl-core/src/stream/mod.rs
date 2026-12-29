//! Segmented streams: HLS and DASH.
//!
//! 1. fetch the manifest, pick the best video (and separate audio) track
//! 2. download segments in parallel into `<output>.parts/`; a finished
//!    segment is renamed from `.tmp`, so a restart skips it (resume)
//! 3. AES-128 segments are decrypted on the fly
//! 4. each track is assembled (init + segments) and muxed with ffmpeg
//!    when available (stream copy, no re-encoding)
//!
//! Live HLS is recorded until the playlist ends or the download is
//! cancelled; cancelling a live recording finishes the file.
//! DRM (SAMPLE-AES, Widevine/PlayReady ContentProtection) is refused.

pub mod dash;
pub mod hls;
pub mod mux;

use crate::config::DownloadOptions;
use crate::engine::{build_client, CancelHandle, Progress};
use crate::error::{DlError, Result};
use anyhow::Context;
use futures_util::{stream, StreamExt};
use reqwest::{header, Client};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering::Relaxed;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use url::Url;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StreamKind {
    Hls,
    Dash,
}

impl StreamKind {
    /// Guess from the URL path (`.m3u8` / `.mpd`).
    pub fn detect(url: &str) -> Option<Self> {
        let path = Url::parse(url).ok()?.path().to_ascii_lowercase();
        if path.ends_with(".m3u8") || path.ends_with(".m3u") {
            Some(Self::Hls)
        } else if path.ends_with(".mpd") {
            Some(Self::Dash)
        } else {
            None
        }
    }

    pub fn from_name(s: &str) -> Option<Self> {
        match s.to_ascii_lowercase().as_str() {
            "hls" | "m3u8" => Some(Self::Hls),
            "dash" | "mpd" => Some(Self::Dash),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Key {
    pub url: Url,
    pub iv: Option<[u8; 16]>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Segment {
    pub url: Url,
    /// (offset, length)
    pub range: Option<(u64, u64)>,
    pub key: Option<Key>,
    /// media sequence number (HLS default IV)
    pub seq: u64,
    /// index into the track's `inits` (fMP4 init segment this one needs)
    pub init: Option<usize>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Track {
    pub name: &'static str,
    pub ext: &'static str,
    /// init segments; more than one when the stream switches (ads, periods)
    pub inits: Vec<Segment>,
    pub segments: Vec<Segment>,
}

struct Plan {
    tracks: Vec<Track>,
    /// live HLS media playlist to keep polling
    live: Option<Url>,
}

pub struct StreamDownloader {
    opts: DownloadOptions,
    kind: Option<StreamKind>,
    client: Client,
    cancel: CancelHandle,
    progress: Arc<Progress>,
    keys: Mutex<HashMap<Url, [u8; 16]>>,
    /// set when a live recording was stopped and should be finalised
    live_finish: std::sync::atomic::AtomicBool,
}

impl StreamDownloader {
    pub fn new(opts: DownloadOptions, kind: Option<StreamKind>) -> Result<Self> {
        let client = build_client(&opts)?;
        let progress = Arc::new(Progress::default());
        progress.total.store(u64::MAX, Relaxed);
        Ok(Self {
            opts,
            kind,
            client,
            cancel: CancelHandle::default(),
            progress,
            keys: Mutex::new(HashMap::new()),
            live_finish: Default::default(),
        })
    }

    pub fn cancel_handle(&self) -> CancelHandle {
        self.cancel.clone()
    }

    pub fn progress(&self) -> Arc<Progress> {
        self.progress.clone()
    }

    /// Cookies and credentials go only to the page's own origin; segment
    /// and key requests to other hosts (CDNs) get Referer/User-Agent only.
    fn request(&self, url: &Url) -> reqwest::RequestBuilder {
        let mut r = self
            .client
            .get(url.clone())
            .header(header::ACCEPT_ENCODING, "identity");
        let same_origin = Url::parse(&self.opts.url).is_ok_and(|o| same_origin(&o, url));
        for (k, v) in &self.opts.headers {
            if !same_origin && is_credential(k) {
                continue;
            }
            r = r.header(k, v);
        }
        // a web player fetches playlists and segments cross-origin with an
        // Origin header, and some CDNs refuse requests without it
        if let Some(o) = origin_header(&self.opts.headers, url) {
            r = r.header(header::ORIGIN, o);
        }
        r
    }

    async fn fetch_text(&self, url: &Url) -> Result<(String, Url)> {
        let resp = self.request(url).send().await?;
        let s = resp.status();
        if !s.is_success() {
            return Err(refused(s.as_u16(), "the playlist", url));
        }
        let final_url = resp.url().clone();
        Ok((resp.text().await?, final_url))
    }

    async fn plan(&self) -> Result<Plan> {
        let url = Url::parse(&self.opts.url).context("bad URL")?;
        let (text, base) = self.fetch_text(&url).await?;
        let kind = self
            .kind
            .or_else(|| StreamKind::detect(&self.opts.url))
            .or_else(|| {
                let t = text.trim_start_matches('\u{feff}').trim_start();
                if t.starts_with("#EXTM3U") {
                    Some(StreamKind::Hls)
                } else if t.contains("<MPD") {
                    Some(StreamKind::Dash)
                } else {
                    None
                }
            });
        match kind {
            Some(StreamKind::Dash) => Ok(Plan {
                tracks: dash::parse(&text, &base)?,
                live: None,
            }),
            Some(StreamKind::Hls) => match hls::parse(&text, &base)? {
                hls::Playlist::Media(p) => {
                    let live = (!p.ended).then(|| base.clone());
                    Ok(Plan {
                        tracks: vec![hls::to_track("main", &p)],
                        live,
                    })
                }
                hls::Playlist::Master { variants, audio } => {
                    let v = hls::best_variant(&variants).clone();
                    let (vt, vbase) = self.fetch_text(&v.url).await?;
                    let vp = hls::parse_media(&vt, &vbase)?;
                    let mut tracks = vec![hls::to_track("video", &vp)];
                    let mut live = (!vp.ended).then(|| vbase.clone());
                    if let Some(a) = hls::pick_audio(&v, &audio).filter(|a| a.url != v.url) {
                        let (at, abase) = self.fetch_text(&a.url).await?;
                        let ap = hls::parse_media(&at, &abase)?;
                        if live.is_some() || !ap.ended {
                            return Err(anyhow::anyhow!(
                                "live HLS with separate audio is not supported yet"
                            )
                            .into());
                        }
                        tracks.push(hls::to_track("audio", &ap));
                    } else {
                        tracks[0].name = "main";
                    }
                    if live.is_some() && tracks.len() > 1 {
                        live = None;
                    }
                    Ok(Plan { tracks, live })
                }
            },
            None => Err(anyhow::anyhow!("not an HLS or DASH manifest").into()),
        }
    }

    fn output_path(&self) -> PathBuf {
        if let Some(o) = &self.opts.output {
            return o.clone();
        }
        let stem = Url::parse(&self.opts.url)
            .ok()
            .and_then(|u| {
                let last = u.path_segments()?.rfind(|s| !s.is_empty())?.to_string();
                let stem = last
                    .rsplit_once('.')
                    .map(|(s, _)| s.to_string())
                    .unwrap_or(last);
                // generic names say nothing; use the parent directory instead
                if matches!(
                    stem.as_str(),
                    "index" | "master" | "playlist" | "manifest" | "stream" | "chunklist"
                ) {
                    u.path_segments()?.rev().nth(1).map(String::from)
                } else {
                    Some(stem)
                }
            })
            .map(|s| crate::filename::sanitize(&s))
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "video".into());
        let name = crate::filename::fit_to_dir(&self.opts.dir, &format!("{stem}.mp4"));
        let candidate = self.opts.dir.join(name);
        // an unfinished download of this name resumes; otherwise pick a free name
        if parts_dir(&candidate).exists() && self.opts.resume_existing {
            candidate
        } else {
            unique_stream_path(&candidate)
        }
    }

    pub async fn run(&self) -> Result<PathBuf> {
        let plan = self.plan().await?;
        let out = self.output_path();
        let work = parts_dir(&out);
        std::fs::create_dir_all(&work)?;
        *self.progress.file.lock().unwrap() = Some(out.clone());
        self.progress.resumable.store(true, Relaxed);

        let mut tracks = plan.tracks;
        if let Some(live_url) = plan.live {
            self.record_live(&live_url, &mut tracks[0], &work).await?;
        } else {
            self.download_all(&tracks, &work).await?;
        }
        if self.cancel.is_cancelled() && !self.live_finish.load(Relaxed) {
            return Err(DlError::Cancelled);
        }
        if tracks.iter().any(|t| t.segments.is_empty()) {
            return Err(anyhow::anyhow!("no segments were downloaded").into());
        }

        // assemble
        let ff = mux::ffmpeg_path();
        let mut runs = vec![];
        for t in &tracks {
            runs.push((
                assemble(&work, t)?,
                work.join(format!("{}.{}", t.name, t.ext)),
                t.ext,
            ));
        }
        let work2 = work.clone();
        let out2 = out.clone();
        let final_path = tokio::task::spawn_blocking(move || -> Result<PathBuf> {
            let mut parts = vec![];
            for (files, path, ext) in runs {
                if files.len() == 1 {
                    std::fs::rename(&files[0], &path)?;
                } else {
                    mux::concat(&files, &path, ff.as_deref())?;
                }
                parts.push(mux::Part { path, ext });
            }
            Ok(mux::finish(&parts, &out2, ff.as_deref())?)
        })
        .await
        .map_err(|e| anyhow::anyhow!(e))??;
        let _ = std::fs::remove_dir_all(&work2);
        let size = std::fs::metadata(&final_path).map(|m| m.len()).unwrap_or(0);
        self.progress
            .total
            .store(self.progress.downloaded.load(Relaxed), Relaxed);
        *self.progress.file.lock().unwrap() = Some(final_path.clone());
        tracing::info!(file = %final_path.display(), size, "stream saved");
        Ok(final_path)
    }

    async fn download_all(&self, tracks: &[Track], work: &Path) -> Result<()> {
        let mut jobs = vec![];
        for t in tracks {
            for (k, i) in t.inits.iter().enumerate() {
                jobs.push((init_path(work, t.name, k), i.clone()));
            }
            for (n, s) in t.segments.iter().enumerate() {
                jobs.push((seg_path(work, t.name, n), s.clone()));
            }
        }
        let total_jobs = jobs.len() as u64;
        let mut done_jobs = 0u64;
        let mut pending = vec![];
        for (p, s) in jobs {
            if let Ok(m) = std::fs::metadata(&p) {
                self.progress.downloaded.fetch_add(m.len(), Relaxed);
                done_jobs += 1;
            } else {
                // a partial segment from an earlier run is resumed, count it
                if let Ok(m) = std::fs::metadata(p.with_extension("tmp")) {
                    if s.key.is_none() {
                        self.progress.downloaded.fetch_add(m.len(), Relaxed);
                    }
                }
                pending.push((p, s));
            }
        }
        let done = Arc::new(std::sync::atomic::AtomicU64::new(done_jobs));
        let conns = self.opts.connections.max(1);
        let mut results = stream::iter(pending.into_iter().map(|(p, s)| {
            let done = done.clone();
            async move {
                self.progress.connections.fetch_add(1, Relaxed);
                let r = self.fetch_segment(&s, &p).await;
                self.progress.connections.fetch_sub(1, Relaxed);
                if r.is_ok() {
                    let d = done.fetch_add(1, Relaxed) + 1;
                    let got = self.progress.downloaded.load(Relaxed);
                    // estimate the total from the average segment so far
                    self.progress
                        .total
                        .store(got / d.max(1) * total_jobs, Relaxed);
                }
                r
            }
        }))
        .buffer_unordered(conns);
        loop {
            tokio::select! {
                r = results.next() => match r {
                    Some(Ok(())) => {}
                    Some(Err(e)) => return Err(e),
                    None => break,
                },
                _ = self.cancel.cancelled() => return Err(DlError::Cancelled),
            }
        }
        Ok(())
    }

    async fn record_live(&self, url: &Url, track: &mut Track, work: &Path) -> Result<()> {
        let mut seen_seq: Option<u64> = None;
        let mut n = 0usize;
        track.segments.clear();
        let mut init_done = false;
        loop {
            let (text, base) = self.fetch_text(url).await?;
            let p = hls::parse_media(&text, &base)?;
            if let (false, Some(i)) = (init_done, p.inits.first()) {
                if p.inits.len() > 1 {
                    return Err(anyhow::anyhow!(
                        "live HLS that switches init segments is not supported"
                    )
                    .into());
                }
                self.fetch_segment(i, &init_path(work, track.name, 0))
                    .await?;
                track.inits = vec![i.clone()];
                init_done = true;
            }
            let fresh: Vec<Segment> = p
                .segments
                .iter()
                .filter(|s| seen_seq.is_none_or(|q| s.seq > q))
                .cloned()
                .collect();
            for s in &fresh {
                if self.cancel.is_cancelled() {
                    break;
                }
                self.fetch_segment(s, &seg_path(work, track.name, n))
                    .await?;
                track.segments.push(s.clone());
                seen_seq = Some(s.seq);
                n += 1;
            }
            if p.ended || self.cancel.is_cancelled() {
                // a recording stopped by the user is finished, not paused
                self.live_finish.store(true, Relaxed);
                return Ok(());
            }
            let wait = Duration::from_secs_f64((p.target_duration / 2.0).clamp(1.0, 10.0));
            tokio::select! {
                _ = tokio::time::sleep(wait) => {}
                _ = self.cancel.cancelled() => {}
            }
        }
    }

    async fn key(&self, k: &Key) -> Result<[u8; 16]> {
        if let Some(v) = self.keys.lock().unwrap().get(&k.url) {
            return Ok(*v);
        }
        let resp = self.request(&k.url).send().await?;
        if !resp.status().is_success() {
            return Err(refused(
                resp.status().as_u16(),
                "the decryption key",
                &k.url,
            ));
        }
        let b = resp.bytes().await?;
        let key: [u8; 16] = b
            .as_ref()
            .try_into()
            .map_err(|_| anyhow::anyhow!("AES key must be 16 bytes, got {}", b.len()))?;
        self.keys.lock().unwrap().insert(k.url.clone(), key);
        Ok(key)
    }

    async fn fetch_segment(&self, s: &Segment, path: &Path) -> Result<()> {
        let mut attempt = 0u32;
        loop {
            match self.try_fetch(s, path).await {
                Ok(()) => return Ok(()),
                Err(DlError::Status(st))
                    if st != 416
                        && (attempt >= self.opts.max_retries || (400..500).contains(&st)) =>
                {
                    return Err(refused(st, "a media segment", &s.url));
                }
                Err(e) if e.is_fatal() || attempt >= self.opts.max_retries => return Err(e),
                Err(e) => {
                    attempt += 1;
                    let wait = (self.opts.retry_base * 2u32.saturating_pow(attempt - 1))
                        .min(Duration::from_secs(30));
                    tracing::debug!(
                        "segment {} failed ({e}); retry {attempt} in {wait:?}",
                        s.url
                    );
                    tokio::select! {
                        _ = tokio::time::sleep(wait) => {}
                        _ = self.cancel.cancelled() => return Err(DlError::Cancelled),
                    }
                }
            }
        }
    }

    /// Stream one segment to `<seg>.tmp` (resuming a partial one when the
    /// server allows), then rename it. Timeouts count idle time only, so a
    /// large single-file representation never times out while data flows.
    async fn try_fetch(&self, s: &Segment, path: &Path) -> Result<()> {
        use tokio::io::AsyncWriteExt;
        let tmp = path.with_extension("tmp");
        let encrypted = s.key.is_some();
        // encrypted segments are small and decrypted as a whole: no partials
        let have = if encrypted {
            let _ = tokio::fs::remove_file(&tmp).await;
            0
        } else {
            tokio::fs::metadata(&tmp)
                .await
                .map(|m| m.len())
                .unwrap_or(0)
        };
        let (off, end) = match s.range {
            Some((o, l)) => (o, Some(o + l)),
            None => (0, None),
        };
        let start = off + have;
        if end.is_some_and(|e| start >= e) {
            tokio::fs::rename(&tmp, path).await?;
            return Ok(());
        }
        let mut req = self.request(&s.url);
        if s.range.is_some() || have > 0 {
            let r = match end {
                Some(e) => format!("bytes={start}-{}", e - 1),
                None => format!("bytes={start}-"),
            };
            req = req.header(header::RANGE, r);
        }
        let idle = self.opts.read_timeout;
        let resp = tokio::time::timeout(idle, req.send())
            .await
            .map_err(|_| DlError::ReadTimeout(idle))??;
        let st = resp.status();
        if st == reqwest::StatusCode::RANGE_NOT_SATISFIABLE && have > 0 {
            let _ = tokio::fs::remove_file(&tmp).await;
            return Err(DlError::Status(416));
        }
        if !st.is_success() {
            return Err(DlError::Status(st.as_u16()));
        }
        let partial = st == reqwest::StatusCode::PARTIAL_CONTENT;
        if partial {
            if let Some((a, _, _)) = resp
                .headers()
                .get(header::CONTENT_RANGE)
                .and_then(|v| v.to_str().ok())
                .and_then(crate::probe::parse_content_range)
            {
                if a != start {
                    return Err(DlError::BadContentRange(format!("asked {start}, got {a}")));
                }
            }
        }
        // a 200 is the whole resource: skip to our range and start over
        let (mut skip, mut remaining, resumed) = if partial {
            (0u64, end.map(|e| e - start), have)
        } else {
            (off, end.map(|e| e - off), 0)
        };
        if !partial && have > 0 {
            self.progress
                .downloaded
                .fetch_sub(have.min(self.progress.downloaded.load(Relaxed)), Relaxed);
        }
        let mut file = if resumed > 0 {
            tokio::fs::OpenOptions::new()
                .append(true)
                .open(&tmp)
                .await?
        } else {
            tokio::fs::File::create(&tmp).await?
        };
        let mut buf = Vec::new();
        let mut body = resp.bytes_stream();
        loop {
            if remaining == Some(0) {
                break;
            }
            let next = tokio::select! {
                n = tokio::time::timeout(idle, body.next()) => n.map_err(|_| DlError::ReadTimeout(idle))?,
                _ = self.cancel.cancelled() => return Err(DlError::Cancelled),
            };
            let Some(chunk) = next else { break };
            let mut chunk = &chunk?[..];
            if skip > 0 {
                let k = skip.min(chunk.len() as u64) as usize;
                chunk = &chunk[k..];
                skip -= k as u64;
            }
            if let Some(r) = remaining.as_mut() {
                let k = (*r).min(chunk.len() as u64) as usize;
                chunk = &chunk[..k];
                *r -= k as u64;
            }
            if chunk.is_empty() {
                continue;
            }
            if encrypted {
                buf.extend_from_slice(chunk);
            } else {
                file.write_all(chunk).await?;
                self.progress
                    .downloaded
                    .fetch_add(chunk.len() as u64, Relaxed);
            }
            if let Some(limit) = self.opts.rate_limit {
                tokio::time::sleep(Duration::from_secs_f64(
                    chunk.len() as f64 / limit.max(1) as f64,
                ))
                .await;
            }
        }
        if let Some(r) = remaining.filter(|r| *r > 0) {
            file.flush().await?;
            return Err(DlError::SizeMismatch {
                expected: end.unwrap_or(0) - off,
                actual: end.unwrap_or(0) - off - r,
            });
        }
        if let Some(k) = &s.key {
            let key = self.key(k).await?;
            let iv = k.iv.unwrap_or_else(|| (s.seq as u128).to_be_bytes());
            let plain = decrypt(&key, &iv, &buf)?;
            file.write_all(&plain).await?;
            self.progress
                .downloaded
                .fetch_add(plain.len() as u64, Relaxed);
        }
        file.flush().await?;
        drop(file);
        tokio::fs::rename(&tmp, path).await?;
        Ok(())
    }
}

/// The Origin a browser would send for `url` from the page in Referer,
/// unless the caller already set one or the request is same-origin.
pub fn origin_header(headers: &[(String, String)], url: &Url) -> Option<String> {
    if headers
        .iter()
        .any(|(k, _)| k.eq_ignore_ascii_case("origin"))
    {
        return None;
    }
    let page = headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("referer"))
        .and_then(|(_, v)| Url::parse(v).ok())?;
    (!same_origin(&page, url) && matches!(page.scheme(), "http" | "https"))
        .then(|| page.origin().ascii_serialization())
}

/// An HTTP refusal with what was being fetched and from where.
pub fn refused(status: u16, what: &str, url: &Url) -> DlError {
    let host = url.host_str().unwrap_or("?");
    let hint = match status {
        401 | 403 => ": the server refused (the link may have expired or need the page's headers; play the video again and resend, or use \"Download this page's video\")",
        404 | 410 => ": not found (the link has probably expired; play the video again and resend)",
        _ => "",
    };
    DlError::Other(anyhow::anyhow!("HTTP {status} for {what} at {host}{hint}"))
}

pub fn same_origin(a: &Url, b: &Url) -> bool {
    a.scheme() == b.scheme()
        && a.host_str() == b.host_str()
        && a.port_or_known_default() == b.port_or_known_default()
}

fn is_credential(header: &str) -> bool {
    ["cookie", "authorization", "proxy-authorization"]
        .iter()
        .any(|h| header.eq_ignore_ascii_case(h))
}

pub fn decrypt(key: &[u8; 16], iv: &[u8; 16], data: &[u8]) -> Result<Vec<u8>> {
    use aes::cipher::{block_padding::Pkcs7, BlockDecryptMut, KeyIvInit};
    cbc::Decryptor::<aes::Aes128>::new(key.into(), iv.into())
        .decrypt_padded_vec_mut::<Pkcs7>(data)
        .map_err(|_| anyhow::anyhow!("AES-128 decryption failed (wrong key or IV)").into())
}

pub fn parts_dir(out: &Path) -> PathBuf {
    let mut s = out.as_os_str().to_owned();
    s.push(".parts");
    PathBuf::from(s)
}

fn unique_stream_path(p: &Path) -> PathBuf {
    let stem = p
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let taken = |c: &Path| {
        c.exists()
            || parts_dir(c).exists()
            || ["ts", "webm", "mkv", "aac"]
                .iter()
                .any(|e| c.with_extension(e).exists())
    };
    if !taken(p) {
        return p.to_path_buf();
    }
    (1..)
        .map(|i| p.with_file_name(format!("{stem} ({i}).mp4")))
        .find(|c| !taken(c))
        .unwrap()
}

fn seg_path(work: &Path, track: &str, n: usize) -> PathBuf {
    work.join(format!("{track}_{n:06}.seg"))
}

fn init_path(work: &Path, track: &str, k: usize) -> PathBuf {
    work.join(format!("{track}_init{k}.seg"))
}

/// Concatenate segments into one file per run of segments sharing an init
/// segment. Usually that is a single file; a stream that switches init
/// segments (ad breaks, DASH periods) yields several.
fn assemble(work: &Path, t: &Track) -> Result<Vec<PathBuf>> {
    use std::io::Write;
    let mut runs: Vec<PathBuf> = vec![];
    let mut cur: Option<(Option<usize>, std::io::BufWriter<std::fs::File>)> = None;
    for (n, s) in t.segments.iter().enumerate() {
        if cur.as_ref().is_none_or(|(init, _)| *init != s.init) {
            if let Some((_, mut f)) = cur.take() {
                f.flush()?;
            }
            let path = work.join(format!("{}.run{}.{}", t.name, runs.len(), t.ext));
            let mut f = std::io::BufWriter::new(std::fs::File::create(&path)?);
            if let Some(k) = s.init {
                std::io::copy(
                    &mut std::fs::File::open(init_path(work, t.name, k))?,
                    &mut f,
                )?;
            }
            runs.push(path);
            cur = Some((s.init, f));
        }
        let p = seg_path(work, t.name, n);
        let f = &mut cur.as_mut().unwrap().1;
        std::io::copy(
            &mut std::fs::File::open(&p).with_context(|| format!("missing {}", p.display()))?,
            f,
        )?;
    }
    if let Some((_, mut f)) = cur.take() {
        f.flush()?;
    }
    Ok(runs)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn origin_from_referer_only_cross_origin() {
        let h = vec![(
            "Referer".to_string(),
            "https://site.com/watch/1".to_string(),
        )];
        let cdn = Url::parse("https://cdn.net/a.m3u8").unwrap();
        assert_eq!(origin_header(&h, &cdn).as_deref(), Some("https://site.com"));
        assert_eq!(
            origin_header(&h, &Url::parse("https://site.com/a.m3u8").unwrap()),
            None
        );
        let mut h2 = h.clone();
        h2.push(("Origin".into(), "https://player.site.com".into()));
        assert_eq!(origin_header(&h2, &cdn), None, "captured Origin wins");
    }

    #[test]
    fn detect_kind() {
        assert_eq!(
            StreamKind::detect("https://a/b/index.m3u8?token=1"),
            Some(StreamKind::Hls)
        );
        assert_eq!(
            StreamKind::detect("https://a/b/manifest.mpd"),
            Some(StreamKind::Dash)
        );
        assert_eq!(StreamKind::detect("https://a/b/file.mp4"), None);
    }

    #[test]
    fn aes_roundtrip() {
        use aes::cipher::{block_padding::Pkcs7, BlockEncryptMut, KeyIvInit};
        let key = [7u8; 16];
        let iv = 5u128.to_be_bytes();
        let plain = b"hello segment data, more than one block long".to_vec();
        let enc = cbc::Encryptor::<aes::Aes128>::new((&key).into(), (&iv).into())
            .encrypt_padded_vec_mut::<Pkcs7>(&plain);
        assert_eq!(decrypt(&key, &iv, &enc).unwrap(), plain);
        assert!(
            decrypt(&[0u8; 16], &iv, &enc).is_err()
                || decrypt(&[0u8; 16], &iv, &enc).unwrap() != plain
        );
    }
}
