//! Bridge to yt-dlp: run `yt-dlp -J` and read the formats it resolves.
//! yt-dlp is found via `DL_YTDLP`, next to the running executable, or on PATH.

use super::{Format, PageInfo};
use crate::config::DownloadOptions;
use crate::error::Result;
use anyhow::{bail, Context};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::time::Duration;

pub fn path() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("DL_YTDLP") {
        let p = PathBuf::from(p);
        return p.is_file().then_some(p);
    }
    let names: &[&str] = if cfg!(windows) {
        &["yt-dlp.exe"]
    } else {
        &["yt-dlp"]
    };
    if let Some(dir) = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf))
    {
        for n in names {
            let p = dir.join(n);
            if p.is_file() {
                return Some(p);
            }
        }
    }
    let paths = std::env::var_os("PATH")?;
    std::env::split_paths(&paths)
        .flat_map(|d| names.iter().map(move |n| d.join(n)))
        .find(|p| p.is_file())
}

pub async fn extract(bin: &Path, opts: &DownloadOptions) -> Result<PageInfo> {
    let mut cmd = tokio::process::Command::new(bin);
    cmd.args(["-J", "--no-playlist", "--no-warnings", "--no-progress"]);
    if let Some(p) = &opts.proxy {
        cmd.args(["--proxy", p]);
    }
    for (k, v) in &opts.headers {
        if k.eq_ignore_ascii_case("referer") {
            cmd.args(["--referer", v]);
        } else {
            // yt-dlp scopes a Cookie header to the page's domain
            cmd.arg("--add-header").arg(format!("{k}:{v}"));
        }
    }
    cmd.arg("--").arg(&opts.url);
    cmd.stdin(std::process::Stdio::null()).kill_on_drop(true);
    #[cfg(windows)]
    {
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    let out = tokio::time::timeout(Duration::from_secs(120), cmd.output())
        .await
        .context("yt-dlp timed out")?
        .context("running yt-dlp")?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        let line = err
            .lines()
            .rev()
            .find(|l| l.contains("ERROR"))
            .unwrap_or(err.trim());
        return Err(anyhow::anyhow!("yt-dlp failed: {line}").into());
    }
    let v: Value = serde_json::from_slice(&out.stdout).context("yt-dlp output is not JSON")?;
    Ok(parse(&v)?)
}

fn s(v: &Value, k: &str) -> Option<String> {
    v.get(k).and_then(Value::as_str).map(String::from)
}

/// One yt-dlp format object, or None when we cannot fetch its protocol.
pub fn format(v: &Value) -> Option<Format> {
    let proto = s(v, "protocol").unwrap_or_else(|| "https".into());
    let (kind, url) = match proto.as_str() {
        "http" | "https" => ("file", s(v, "url")?),
        "m3u8" | "m3u8_native" => ("hls", s(v, "url")?),
        "http_dash_segments" | "http_dash_segments_generator" => {
            ("dash", s(v, "manifest_url").or_else(|| s(v, "url"))?)
        }
        _ => return None,
    };
    if v.get("has_drm").and_then(Value::as_bool) == Some(true) {
        return None;
    }
    let headers = v
        .get("http_headers")
        .and_then(Value::as_object)
        .map(|m| {
            m.iter()
                .filter_map(|(k, x)| Some((k.clone(), x.as_str()?.to_string())))
                .collect()
        })
        .unwrap_or_default();
    Some(Format {
        id: s(v, "format_id").unwrap_or_default(),
        url,
        kind: kind.into(),
        ext: s(v, "ext").unwrap_or_default(),
        height: v.get("height").and_then(Value::as_u64).map(|h| h as u32),
        bitrate: v.get("tbr").and_then(Value::as_f64),
        vcodec: s(v, "vcodec"),
        acodec: s(v, "acodec"),
        headers,
        filesize: v
            .get("filesize")
            .or_else(|| v.get("filesize_approx"))
            .and_then(Value::as_u64),
    })
}

pub fn parse(v: &Value) -> anyhow::Result<PageInfo> {
    if v.get("_type").and_then(Value::as_str) == Some("playlist") {
        bail!("this is a playlist; add the individual videos");
    }
    let mut formats: Vec<Format> = v
        .get("formats")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(format).collect())
        .unwrap_or_default();
    // best first: combined/video by height then bitrate
    formats.sort_by(|a, b| {
        let key = |f: &Format| {
            (
                f.has_video() as u8,
                f.height.unwrap_or(0),
                (f.bitrate.unwrap_or(0.0) * 10.0) as u64,
            )
        };
        key(b).cmp(&key(a))
    });
    let (mut video, mut audio) = (None, None);
    if let Some(req) = v.get("requested_formats").and_then(Value::as_array) {
        let picked: Vec<Format> = req.iter().filter_map(format).collect();
        if picked.len() == req.len() {
            video = picked.iter().find(|f| f.has_video()).cloned();
            audio = picked
                .iter()
                .find(|f| !f.has_video() && f.has_audio())
                .cloned();
        }
    } else if v.get("url").is_some() {
        video = format(v);
    }
    if video.is_none() {
        // fall back: best format carrying both video and audio
        video = formats
            .iter()
            .find(|f| f.has_video() && f.has_audio())
            .cloned();
        audio = None;
    }
    Ok(PageInfo {
        title: s(v, "title"),
        formats,
        video,
        audio,
        extractor: s(v, "extractor_key")
            .or_else(|| s(v, "extractor"))
            .unwrap_or_else(|| "yt-dlp".into()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picks_requested_pair_and_skips_unfetchable() {
        let v = serde_json::json!({
            "title": "Clip", "extractor_key": "Example",
            "formats": [
                {"format_id": "18", "url": "https://m/18.mp4", "protocol": "https", "ext": "mp4", "height": 360, "vcodec": "avc1", "acodec": "mp4a"},
                {"format_id": "137", "url": "https://m/137.mp4", "protocol": "https", "ext": "mp4", "height": 1080, "vcodec": "avc1", "acodec": "none", "filesize": 1000,
                 "http_headers": {"User-Agent": "UA", "Referer": "https://site/"}},
                {"format_id": "140", "url": "https://m/140.m4a", "protocol": "https", "ext": "m4a", "vcodec": "none", "acodec": "mp4a"},
                {"format_id": "hls-720", "url": "https://m/720.m3u8", "protocol": "m3u8_native", "ext": "mp4", "height": 720},
                {"format_id": "ws", "url": "wss://x", "protocol": "websocket_frag"},
                {"format_id": "drm", "url": "https://m/d.mpd", "protocol": "http_dash_segments", "has_drm": true}
            ],
            "requested_formats": [
                {"format_id": "137", "url": "https://m/137.mp4", "protocol": "https", "ext": "mp4", "height": 1080, "vcodec": "avc1", "acodec": "none"},
                {"format_id": "140", "url": "https://m/140.m4a", "protocol": "https", "ext": "m4a", "vcodec": "none", "acodec": "mp4a"}
            ]
        });
        let p = parse(&v).unwrap();
        assert_eq!(p.title.as_deref(), Some("Clip"));
        assert_eq!(p.formats.len(), 4, "websocket and DRM formats dropped");
        assert_eq!(p.formats[0].id, "137");
        assert_eq!(p.formats[0].headers.len(), 2);
        let c = p.choice();
        assert_eq!(
            c.iter().map(|f| f.id.as_str()).collect::<Vec<_>>(),
            ["137", "140"]
        );
        assert!(p.formats.iter().any(|f| f.kind == "hls"));
    }

    #[test]
    fn single_url_result_and_playlist() {
        let v = serde_json::json!({"title": "T", "url": "https://m/a.mp4", "ext": "mp4", "protocol": "https"});
        assert_eq!(parse(&v).unwrap().choice()[0].url, "https://m/a.mp4");
        assert!(parse(&serde_json::json!({"_type": "playlist", "entries": []})).is_err());
    }
}
