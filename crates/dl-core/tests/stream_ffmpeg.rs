//! Real media: ffmpeg packages a short clip as HLS (TS and fMP4, AES-128)
//! and DASH; we download it back and check the result with ffprobe.
//! Skipped when ffmpeg is not installed.

use dl_core::{DownloadOptions, StreamDownloader};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

fn have(tool: &str) -> bool {
    Command::new(tool)
        .arg("-version")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

fn ff(args: &[&str], dir: &Path) {
    let out = Command::new("ffmpeg")
        .args(["-hide_banner", "-loglevel", "error", "-y"])
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "ffmpeg {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

const SRC: &[&str] = &[
    "-f",
    "lavfi",
    "-i",
    "testsrc=size=320x240:rate=25:duration=4",
    "-f",
    "lavfi",
    "-i",
    "sine=frequency=440:duration=4",
    "-c:v",
    "libx264",
    "-g",
    "25",
    "-pix_fmt",
    "yuv420p",
    "-c:a",
    "aac",
];

/// (streams, duration seconds)
fn probe(p: &Path) -> (Vec<String>, f64) {
    let out = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-show_entries",
            "stream=codec_type:format=duration",
            "-of",
            "default=nw=1",
        ])
        .arg(p)
        .output()
        .unwrap();
    let s = String::from_utf8_lossy(&out.stdout);
    let streams = s
        .lines()
        .filter_map(|l| l.strip_prefix("codec_type="))
        .map(String::from)
        .collect();
    let dur = s
        .lines()
        .find_map(|l| l.strip_prefix("duration="))
        .and_then(|d| d.parse().ok())
        .unwrap_or(0.0);
    (streams, dur)
}

async fn serve(dir: PathBuf) -> String {
    let app = axum::Router::new().fallback_service(tower_http::services::ServeDir::new(dir));
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let a = l.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    format!("http://{a}")
}

fn tmpdir(tag: &str) -> PathBuf {
    let p = std::env::temp_dir().join(format!("dlff-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&p);
    std::fs::create_dir_all(&p).unwrap();
    p
}

async fn fetch(url: String, out_dir: &Path) -> PathBuf {
    let mut o = DownloadOptions::new(url);
    o.dir = out_dir.to_path_buf();
    o.system_proxy = false;
    o.connections = 4;
    let dl = StreamDownloader::new(o, None).unwrap();
    tokio::time::timeout(Duration::from_secs(60), dl.run())
        .await
        .unwrap()
        .unwrap()
}

fn check(p: &Path) {
    let (streams, dur) = probe(p);
    assert!(
        streams.contains(&"video".to_string()) && streams.contains(&"audio".to_string()),
        "{}: {streams:?}",
        p.display()
    );
    assert!((dur - 4.0).abs() < 0.5, "{}: duration {dur}", p.display());
    assert_eq!(p.extension().unwrap(), "mp4");
}

#[tokio::test]
async fn real_hls_ts_aes_fmp4_and_dash() {
    if !(have("ffmpeg") && have("ffprobe")) {
        eprintln!("ffmpeg not installed; skipping");
        return;
    }
    let src = tmpdir("src");
    let out = tmpdir("out");
    // HLS TS with AES-128
    std::fs::create_dir_all(src.join("ts")).unwrap();
    std::fs::write(src.join("ts/k.bin"), b"0123456789abcdef").unwrap();
    std::fs::write(src.join("ts/k.info"), "k.bin\nk.bin\n").unwrap();
    let mut a: Vec<&str> = SRC.to_vec();
    a.extend([
        "-f",
        "hls",
        "-hls_time",
        "1",
        "-hls_playlist_type",
        "vod",
        "-hls_key_info_file",
        "k.info",
        "index.m3u8",
    ]);
    ff(&a, &src.join("ts"));
    // HLS fMP4
    std::fs::create_dir_all(src.join("fmp4")).unwrap();
    let mut a: Vec<&str> = SRC.to_vec();
    a.extend([
        "-f",
        "hls",
        "-hls_time",
        "1",
        "-hls_playlist_type",
        "vod",
        "-hls_segment_type",
        "fmp4",
        "index.m3u8",
    ]);
    ff(&a, &src.join("fmp4"));
    // DASH, separate video and audio adaptation sets
    std::fs::create_dir_all(src.join("dash")).unwrap();
    let mut a: Vec<&str> = SRC.to_vec();
    a.extend([
        "-f",
        "dash",
        "-seg_duration",
        "1",
        "-use_template",
        "1",
        "-use_timeline",
        "1",
        "manifest.mpd",
    ]);
    ff(&a, &src.join("dash"));

    let base = serve(src.clone()).await;
    let ts = fetch(format!("{base}/ts/index.m3u8"), &out).await;
    check(&ts);
    let fmp4 = fetch(format!("{base}/fmp4/index.m3u8"), &out).await;
    check(&fmp4);
    let dash = fetch(format!("{base}/dash/manifest.mpd"), &out).await;
    check(&dash);
    let _ = std::fs::remove_dir_all(&src);
    let _ = std::fs::remove_dir_all(&out);
}

fn src(size: &str, color: &str, secs: u32) -> Vec<String> {
    vec![
        "-f".into(),
        "lavfi".into(),
        "-i".into(),
        format!("color=c={color}:size={size}:rate=25:duration={secs}"),
        "-f".into(),
        "lavfi".into(),
        "-i".into(),
        format!("sine=frequency=330:duration={secs}"),
        "-c:v".into(),
        "libx264".into(),
        "-g".into(),
        "25".into(),
        "-pix_fmt".into(),
        "yuv420p".into(),
        "-c:a".into(),
        "aac".into(),
    ]
}

fn ffs(args: Vec<String>, dir: &Path) {
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    ff(&refs, dir);
}

/// Media segment URIs of an ffmpeg HLS playlist.
fn hls_segments(p: &Path) -> Vec<String> {
    std::fs::read_to_string(p)
        .unwrap()
        .lines()
        .filter(|l| !l.starts_with('#') && !l.trim().is_empty())
        .map(String::from)
        .collect()
}

#[tokio::test]
async fn real_hls_init_switch_is_joined() {
    if !(have("ffmpeg") && have("ffprobe")) {
        eprintln!("ffmpeg not installed; skipping");
        return;
    }
    let root = tmpdir("switch");
    let out = tmpdir("switch-out");
    for (dir, size, color, secs) in [("main", "320x240", "blue", 4), ("ad", "640x360", "red", 2)] {
        std::fs::create_dir_all(root.join(dir)).unwrap();
        let mut a = src(size, color, secs);
        for s in [
            "-f",
            "hls",
            "-hls_time",
            "1",
            "-hls_playlist_type",
            "vod",
            "-hls_segment_type",
            "fmp4",
            "index.m3u8",
        ] {
            a.push(s.into());
        }
        ffs(a, &root.join(dir));
    }
    let main = hls_segments(&root.join("main/index.m3u8"));
    let ad = hls_segments(&root.join("ad/index.m3u8"));
    assert!(main.len() >= 4 && ad.len() >= 2, "{main:?} {ad:?}");
    // main (first half) -> ad break with its own init -> main (second half)
    let half = main.len() / 2;
    let mut pl = String::from("#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:2\n#EXT-X-PLAYLIST-TYPE:VOD\n#EXT-X-MAP:URI=\"main/init.mp4\"\n");
    for s in &main[..half] {
        pl += &format!("#EXTINF:1.0,\nmain/{s}\n");
    }
    pl += "#EXT-X-DISCONTINUITY\n#EXT-X-MAP:URI=\"ad/init.mp4\"\n";
    for s in &ad {
        pl += &format!("#EXTINF:1.0,\nad/{s}\n");
    }
    pl += "#EXT-X-DISCONTINUITY\n#EXT-X-MAP:URI=\"main/init.mp4\"\n";
    for s in &main[half..] {
        pl += &format!("#EXTINF:1.0,\nmain/{s}\n");
    }
    pl += "#EXT-X-ENDLIST\n";
    std::fs::write(root.join("switch.m3u8"), pl).unwrap();

    let base = serve(root.clone()).await;
    let file = fetch(format!("{base}/switch.m3u8"), &out).await;
    let (streams, dur) = probe(&file);
    assert!(
        streams.contains(&"video".to_string()) && streams.contains(&"audio".to_string()),
        "{streams:?}"
    );
    assert!((dur - 6.0).abs() < 0.6, "4 s main + 2 s ad, got {dur}");
    assert!(!dl_core::stream::parts_dir(&file).exists());
    let _ = std::fs::remove_dir_all(&root);
    let _ = std::fs::remove_dir_all(&out);
}

#[tokio::test]
async fn real_multi_period_dash_is_joined() {
    if !(have("ffmpeg") && have("ffprobe")) {
        eprintln!("ffmpeg not installed; skipping");
        return;
    }
    let root = tmpdir("periods");
    let out = tmpdir("periods-out");
    let mut periods = String::new();
    let mut start = 0u32;
    for (dir, size, color, secs) in [
        ("p1", "320x240", "green", 4),
        ("p2", "640x360", "yellow", 2),
    ] {
        std::fs::create_dir_all(root.join(dir)).unwrap();
        let mut a = src(size, color, secs);
        for s in [
            "-f",
            "dash",
            "-seg_duration",
            "1",
            "-use_template",
            "1",
            "-use_timeline",
            "1",
            "manifest.mpd",
        ] {
            a.push(s.into());
        }
        ffs(a, &root.join(dir));
        // lift ffmpeg's single Period into a combined manifest
        let mpd = std::fs::read_to_string(root.join(dir).join("manifest.mpd")).unwrap();
        let open = mpd.find("<Period").unwrap();
        let open_end = open + mpd[open..].find('>').unwrap() + 1;
        let close = mpd.find("</Period>").unwrap();
        let inner = &mpd[open_end..close];
        periods += &format!("<Period id=\"{dir}\" start=\"PT{start}S\" duration=\"PT{secs}S\"><BaseURL>{dir}/</BaseURL>{inner}</Period>\n");
        start += secs;
    }
    let mpd = format!(
        "<?xml version=\"1.0\"?>\n<MPD xmlns=\"urn:mpeg:dash:schema:mpd:2011\" type=\"static\" mediaPresentationDuration=\"PT{start}S\" minBufferTime=\"PT2S\" profiles=\"urn:mpeg:dash:profile:isoff-live:2011\">\n{periods}</MPD>\n"
    );
    std::fs::write(root.join("both.mpd"), mpd).unwrap();

    let base = serve(root.clone()).await;
    let file = fetch(format!("{base}/both.mpd"), &out).await;
    let (streams, dur) = probe(&file);
    assert!(
        streams.contains(&"video".to_string()) && streams.contains(&"audio".to_string()),
        "{streams:?}"
    );
    assert!((dur - 6.0).abs() < 0.6, "4 s + 2 s periods, got {dur}");
    let _ = std::fs::remove_dir_all(&root);
    let _ = std::fs::remove_dir_all(&out);
}
