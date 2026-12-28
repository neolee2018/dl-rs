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
