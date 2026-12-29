//! Page parsing end to end: the built-in parser, a stand-in yt-dlp, and the
//! real yt-dlp (when installed). Tests share process-wide env vars, so
//! they run one at a time.

use axum::{
    extract::{Path as AxPath, State},
    http::{header, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::get,
    Router,
};
use dl_core::{DownloadOptions, PageDownloader};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn blob(tag: u8, len: usize) -> Vec<u8> {
    (0..len).map(|i| (i as u8).wrapping_mul(13) ^ tag).collect()
}

#[derive(Clone, Default)]
struct Srv {
    seen: Arc<Mutex<Vec<(String, bool)>>>,
    real_mp4: Arc<Mutex<Option<Vec<u8>>>>,
}

async fn handler(
    State(s): State<Srv>,
    AxPath(path): AxPath<String>,
    headers: HeaderMap,
) -> Response {
    s.seen
        .lock()
        .unwrap()
        .push((path.clone(), headers.contains_key(header::COOKIE)));
    let host = headers
        .get(header::HOST)
        .and_then(|h| h.to_str().ok())
        .unwrap_or("")
        .to_string();
    let html =
        |b: String| ([(header::CONTENT_TYPE, "text/html; charset=utf-8")], b).into_response();
    match path.as_str() {
        "watch" => html(
            r#"<html><head><title>Ignored</title><meta property="og:title" content="Holiday Clip: part 1"></head>
<body><video controls><source src="/media/clip.mp4" type="video/mp4"></video></body></html>"#
                .into(),
        ),
        "xo" => {
            let other = host.replace("127.0.0.1", "localhost");
            html(format!(r#"<html><head><title>Cross</title></head><body><video src="http://{other}/media/clip.mp4"></video></body></html>"#))
        }
        "empty" => html("<html><body>nothing here</body></html>".into()),
        "real" => html(r#"<html><head><title>Real Clip</title></head><body><video src="/media/real.mp4"></video></body></html>"#.into()),
        "media/clip.mp4" => ([(header::CONTENT_TYPE, "video/mp4")], blob(1, 300_000)).into_response(),
        "media/v.mp4" => blob(2, 200_000).into_response(),
        "media/a.m4a" => blob(3, 50_000).into_response(),
        "media/real.mp4" => match s.real_mp4.lock().unwrap().clone() {
            Some(b) => ([(header::CONTENT_TYPE, "video/mp4")], b).into_response(),
            None => StatusCode::NOT_FOUND.into_response(),
        },
        _ => StatusCode::NOT_FOUND.into_response(),
    }
}

async fn server() -> (String, Srv) {
    let s = Srv::default();
    let app = Router::new()
        .route("/{*path}", get(handler))
        .with_state(s.clone());
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let a = l.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    (format!("http://{a}"), s)
}

fn tmpdir(tag: &str) -> PathBuf {
    static N: AtomicUsize = AtomicUsize::new(0);
    let p = std::env::temp_dir().join(format!(
        "dlpage-{tag}-{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::SeqCst)
    ));
    let _ = std::fs::remove_dir_all(&p);
    std::fs::create_dir_all(&p).unwrap();
    p
}

fn opts(url: String, dir: &Path) -> DownloadOptions {
    let mut o = DownloadOptions::new(url);
    o.dir = dir.to_path_buf();
    o.system_proxy = false;
    o.connections = 4;
    o.retry_base = Duration::from_millis(20);
    o
}

fn no_tools() {
    std::env::set_var("DL_YTDLP", "/nonexistent/yt-dlp");
    std::env::set_var("DL_FFMPEG", "/nonexistent/ffmpeg");
}

#[tokio::test]
async fn builtin_parser_downloads_the_embedded_video() {
    let _g = SERIAL.lock().await;
    no_tools();
    let (base, _) = server().await;
    let d = tmpdir("generic");
    let out = PageDownloader::new(opts(format!("{base}/watch"), &d))
        .unwrap()
        .run()
        .await
        .unwrap();
    assert_eq!(
        out.file_name().unwrap().to_string_lossy(),
        "Holiday Clip_ part 1.mp4"
    );
    assert_eq!(std::fs::read(&out).unwrap(), blob(1, 300_000));
    assert!(!dl_core::stream::parts_dir(&out).exists());

    let e = PageDownloader::new(opts(format!("{base}/empty"), &d))
        .unwrap()
        .run()
        .await
        .unwrap_err();
    assert!(e.to_string().contains("no media found"), "{e}");
}

#[tokio::test]
async fn page_cookies_do_not_follow_media_to_other_hosts() {
    let _g = SERIAL.lock().await;
    no_tools();
    let (base, srv) = server().await;
    let d = tmpdir("xo");
    let mut o = opts(format!("{base}/xo"), &d);
    o.headers = vec![("Cookie".into(), "session=secret".into())];
    let out = PageDownloader::new(o).unwrap().run().await.unwrap();
    assert_eq!(std::fs::read(out).unwrap(), blob(1, 300_000));
    let seen = srv.seen.lock().unwrap().clone();
    assert!(
        seen.iter().any(|(p, c)| p == "xo" && *c),
        "page itself gets the cookie"
    );
    assert!(
        seen.iter()
            .filter(|(p, _)| p == "media/clip.mp4")
            .all(|(_, c)| !c),
        "{seen:?}"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn ytdlp_bridge_with_separate_video_and_audio() {
    use std::os::unix::fs::PermissionsExt;
    let _g = SERIAL.lock().await;
    let (base, _) = server().await;
    let d = tmpdir("fake");
    // a stand-in yt-dlp that resolves to separate video and audio
    let json = serde_json::json!({
        "title": "Bridge Test", "extractor_key": "Fake",
        "formats": [],
        "requested_formats": [
            {"format_id": "v", "url": format!("{base}/media/v.mp4"), "protocol": "http", "ext": "mp4", "vcodec": "avc1", "acodec": "none", "filesize": 200000},
            {"format_id": "a", "url": format!("{base}/media/a.m4a"), "protocol": "http", "ext": "m4a", "vcodec": "none", "acodec": "mp4a", "filesize": 50000}
        ]
    });
    let script = d.join("yt-dlp");
    std::fs::write(&script, format!("#!/bin/sh\ncat <<'JSON'\n{json}\nJSON\n")).unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::env::set_var("DL_YTDLP", &script);
    std::env::set_var("DL_FFMPEG", "/nonexistent/ffmpeg");
    let dl = PageDownloader::new(opts(format!("{base}/anything"), &d)).unwrap();
    let p = dl.progress();
    let out = dl.run().await.unwrap();
    assert_eq!(out.file_name().unwrap(), "Bridge Test.video.mp4");
    assert_eq!(std::fs::read(&out).unwrap(), blob(2, 200_000));
    assert_eq!(
        std::fs::read(d.join("Bridge Test.audio.m4a")).unwrap(),
        blob(3, 50_000)
    );
    assert_eq!(p.downloaded(), 250_000, "both parts counted");
}

fn have(tool: &str) -> bool {
    std::process::Command::new(tool)
        .arg("--version")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
        || std::process::Command::new(tool)
            .arg("-version")
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
}

fn real_ytdlp() -> Option<PathBuf> {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .map(|h| h.join(".local/bin/yt-dlp"));
    if let Some(h) = home.filter(|h| h.is_file()) {
        return Some(h);
    }
    have("yt-dlp").then(|| PathBuf::from("yt-dlp"))
}

#[tokio::test]
async fn real_ytdlp_and_ffmpeg() {
    let _g = SERIAL.lock().await;
    let Some(ytdlp) = real_ytdlp() else {
        eprintln!("yt-dlp not installed; skipping");
        return;
    };
    if !have("ffmpeg") {
        eprintln!("ffmpeg not installed; skipping");
        return;
    }
    let d = tmpdir("real");
    let src = d.join("src.mp4");
    let st = std::process::Command::new("ffmpeg")
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            "testsrc=size=320x240:rate=25:duration=3",
            "-f",
            "lavfi",
            "-i",
            "sine=duration=3",
            "-c:v",
            "libx264",
            "-pix_fmt",
            "yuv420p",
            "-c:a",
            "aac",
            "-movflags",
            "+faststart",
        ])
        .arg(&src)
        .status()
        .unwrap();
    assert!(st.success());
    let (base, srv) = server().await;
    *srv.real_mp4.lock().unwrap() = Some(std::fs::read(&src).unwrap());
    let ytdlp = if ytdlp.is_absolute() {
        ytdlp
    } else {
        which(&ytdlp)
    };
    std::env::set_var("DL_YTDLP", &ytdlp);
    std::env::remove_var("DL_FFMPEG");
    let out_dir = d.join("out");
    std::fs::create_dir_all(&out_dir).unwrap();
    let out = PageDownloader::new(opts(format!("{base}/real"), &out_dir))
        .unwrap()
        .run()
        .await
        .unwrap();
    assert_eq!(
        std::fs::read(&out).unwrap(),
        std::fs::read(&src).unwrap(),
        "{}",
        out.display()
    );
    assert!(
        out.file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with("Real Clip"),
        "{}",
        out.display()
    );
}

fn which(name: &Path) -> PathBuf {
    std::env::var_os("PATH")
        .and_then(|p| {
            std::env::split_paths(&p)
                .map(|d| d.join(name))
                .find(|p| p.is_file())
        })
        .unwrap_or_else(|| name.to_path_buf())
}
