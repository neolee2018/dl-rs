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
}

#[derive(Debug, Clone, PartialEq)]
pub struct Track {
    pub name: &'static str,
    pub ext: &'static str,
    pub init: Option<Segment>,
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

    fn request(&self, url: &Url) -> reqwest::RequestBuilder {
        let mut r = self
            .client
            .get(url.clone())
            .header(header::ACCEPT_ENCODING, "identity");
        for (k, v) in &self.opts.headers {
            r = r.header(k, v);
        }
        r
    }

    async fn fetch_text(&self, url: &Url) -> Result<(String, Url)> {
        let resp = self.request(url).send().await?;
        let s = resp.status();
        if !s.is_success() {
            return Err(DlError::Status(s.as_u16()));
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
                let last = u
                    .path_segments()?
                    .rfind(|s| !s.is_empty())?
                    .to_string();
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
        let candidate = self.opts.dir.join(format!("{stem}.mp4"));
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
        let mut parts = vec![];
        for t in &tracks {
            let path = work.join(format!("{}.{}", t.name, t.ext));
            assemble(&work, t, &path)?;
            parts.push(mux::Part { path, ext: t.ext });
        }
        let ff = mux::ffmpeg_path();
        let work2 = work.clone();
        let out2 = out.clone();
        let final_path =
            tokio::task::spawn_blocking(move || mux::finish(&parts, &out2, ff.as_deref()))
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
            if let Some(i) = &t.init {
                jobs.push((seg_path(work, t.name, None), i.clone()));
            }
            for (n, s) in t.segments.iter().enumerate() {
                jobs.push((seg_path(work, t.name, Some(n)), s.clone()));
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
            if let (false, Some(i)) = (init_done, &p.init) {
                self.fetch_segment(i, &seg_path(work, track.name, None))
                    .await?;
                track.init = Some(i.clone());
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
                self.fetch_segment(s, &seg_path(work, track.name, Some(n)))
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
            return Err(DlError::Status(resp.status().as_u16()));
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

    async fn try_fetch(&self, s: &Segment, path: &Path) -> Result<()> {
        let mut req = self.request(&s.url);
        if let Some((off, len)) = s.range {
            req = req.header(header::RANGE, format!("bytes={}-{}", off, off + len - 1));
        }
        let resp = tokio::time::timeout(self.opts.read_timeout, req.send())
            .await
            .map_err(|_| DlError::ReadTimeout(self.opts.read_timeout))??;
        let st = resp.status();
        if !st.is_success() {
            return Err(DlError::Status(st.as_u16()));
        }
        let ranged_ok = st == reqwest::StatusCode::PARTIAL_CONTENT;
        let mut body = tokio::time::timeout(self.opts.read_timeout * 4, resp.bytes())
            .await
            .map_err(|_| DlError::ReadTimeout(self.opts.read_timeout))??
            .to_vec();
        if let Some((off, len)) = s.range {
            if !ranged_ok {
                // server sent the whole file: cut the range out ourselves
                let end = (off + len) as usize;
                if body.len() < end {
                    return Err(DlError::SizeMismatch {
                        expected: end as u64,
                        actual: body.len() as u64,
                    });
                }
                body = body[off as usize..end].to_vec();
            }
        }
        if let Some(k) = &s.key {
            let key = self.key(k).await?;
            let iv = k.iv.unwrap_or_else(|| (s.seq as u128).to_be_bytes());
            body = decrypt(&key, &iv, &body)?;
        }
        if let Some(limit) = self.opts.rate_limit {
            // simple pacing for streams: sleep for the time this segment "costs"
            tokio::time::sleep(Duration::from_secs_f64(
                body.len() as f64 / limit.max(1) as f64,
            ))
            .await;
        }
        let tmp = path.with_extension("tmp");
        tokio::fs::write(&tmp, &body).await?;
        tokio::fs::rename(&tmp, path).await?;
        self.progress
            .downloaded
            .fetch_add(body.len() as u64, Relaxed);
        Ok(())
    }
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

fn seg_path(work: &Path, track: &str, n: Option<usize>) -> PathBuf {
    match n {
        None => work.join(format!("{track}_init.seg")),
        Some(n) => work.join(format!("{track}_{n:06}.seg")),
    }
}

fn assemble(work: &Path, t: &Track, out: &Path) -> Result<()> {
    use std::io::Write;
    let mut f = std::io::BufWriter::new(std::fs::File::create(out)?);
    if t.init.is_some() {
        std::io::copy(
            &mut std::fs::File::open(seg_path(work, t.name, None))?,
            &mut f,
        )?;
    }
    for n in 0..t.segments.len() {
        let p = seg_path(work, t.name, Some(n));
        std::io::copy(
            &mut std::fs::File::open(&p).with_context(|| format!("missing {}", p.display()))?,
            &mut f,
        )?;
    }
    f.flush()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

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
