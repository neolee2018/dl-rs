//! HLS/DASH with synthetic segments; ffmpeg is disabled here so the
//! assembled bytes can be compared exactly (see stream_ffmpeg.rs for real media).

use aes::cipher::{block_padding::Pkcs7, BlockEncryptMut, KeyIvInit};
use axum::{
    extract::{Path as AxPath, State},
    http::{header, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::get,
    Router,
};
use dl_core::{DlError, DownloadOptions, StreamDownloader, StreamKind};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

const KEY: [u8; 16] = *b"0123456789abcdef";
const BIG: u64 = 2_500_000;

fn big_byte(i: u64) -> u8 {
    (i.wrapping_mul(131) >> 3) as u8
}
const SEGS: usize = 8;

fn seg_bytes(track: &str, n: usize) -> Vec<u8> {
    let len = 40_000 + n * 1000 + track.len();
    (0..len)
        .map(|i| (i as u8).wrapping_mul(7) ^ (n as u8) ^ track.as_bytes()[0])
        .collect()
}

fn encrypt(data: &[u8], seq: u64) -> Vec<u8> {
    let iv = (seq as u128).to_be_bytes();
    cbc::Encryptor::<aes::Aes128>::new((&KEY).into(), (&iv).into())
        .encrypt_padded_vec_mut::<Pkcs7>(data)
}

/// one blob with init + 8 segments for the byte-range playlist
fn blob() -> (Vec<u8>, Vec<(usize, usize)>) {
    let mut b = vec![0xAAu8; 300]; // "init"
    let mut ranges = vec![];
    for n in 0..SEGS {
        let s = seg_bytes("r", n);
        ranges.push((b.len(), s.len()));
        b.extend(s);
    }
    (b, ranges)
}

#[derive(Clone, Default)]
struct Srv {
    /// (path, had a Cookie header)
    cookies: Arc<std::sync::Mutex<Vec<(String, bool)>>>,
    /// Range headers seen for the big single-file representation
    big_ranges: Arc<std::sync::Mutex<Vec<String>>>,
    seg_requests: Arc<AtomicUsize>,
    delay_ms: Arc<AtomicUsize>,
    started: Arc<std::sync::Mutex<Option<Instant>>>,
}

async fn handler(
    State(s): State<Srv>,
    AxPath(path): AxPath<String>,
    headers: HeaderMap,
) -> Response {
    let text = |t: String, ct: &'static str| ([(header::CONTENT_TYPE, ct)], t).into_response();
    let m3u8 = "application/vnd.apple.mpegurl";
    if path.starts_with("xo/") {
        s.cookies
            .lock()
            .unwrap()
            .push((path.clone(), headers.contains_key(header::COOKIE)));
    }
    match path.as_str() {
        "og/index.m3u8" => text("#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:2,\nseg0.ts\n#EXTINF:2,\nseg1.ts\n#EXT-X-ENDLIST\n".into(), m3u8),
        p if p.starts_with("og/seg") => {
            // like a CDN that only serves the site's own player
            if headers.get(header::ORIGIN).and_then(|v| v.to_str().ok()) != Some("https://site.example") {
                return StatusCode::FORBIDDEN.into_response();
            }
            let n: usize = p.trim_start_matches("og/seg").trim_end_matches(".ts").parse().unwrap();
            seg_bytes("o", n).into_response()
        }
        "nope/index.m3u8" => StatusCode::FORBIDDEN.into_response(),
        "xo/index.m3u8" => {
            // segments live on "another host": same server reached as localhost
            let host = headers.get(header::HOST).unwrap().to_str().unwrap().replace("127.0.0.1", "localhost");
            let mut t = "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-KEY:METHOD=AES-128,URI=\"/xo/key.bin\"\n".to_string();
            t += &format!("#EXTINF:2,\nhttp://{host}/xo/seg0.ts\n#EXTINF:2,\nseg1.ts\n#EXT-X-ENDLIST\n");
            text(t, m3u8)
        }
        "xo/key.bin" => KEY.to_vec().into_response(),
        p if p.starts_with("xo/seg") => {
            let n: u64 = p.trim_start_matches("xo/seg").trim_end_matches(".ts").parse().unwrap();
            encrypt(&seg_bytes("x", n as usize), n).into_response()
        }
        "big/manifest.mpd" => text(
            r#"<MPD type="static" mediaPresentationDuration="PT60S"><Period><AdaptationSet mimeType="video/mp4">
<Representation id="v" bandwidth="1"><BaseURL>video.mp4</BaseURL><SegmentBase indexRange="0-99"/></Representation>
</AdaptationSet></Period></MPD>"#
                .into(),
            "application/dash+xml",
        ),
        "big/video.mp4" => {
            let r = headers.get(header::RANGE).and_then(|v| v.to_str().ok()).map(String::from);
            s.big_ranges.lock().unwrap().push(r.clone().unwrap_or_default());
            let start: u64 = r.as_deref().map(|r| r.trim_start_matches("bytes=").split('-').next().unwrap().parse().unwrap()).unwrap_or(0);
            let t0 = tokio::time::Instant::now();
            let body = futures_util::stream::unfold(start, move |pos| async move {
                if pos >= BIG {
                    return None;
                }
                let n = (32 * 1024).min(BIG - pos);
                tokio::time::sleep_until(t0 + Duration::from_secs_f64((pos - start + n) as f64 / 1_000_000.0)).await;
                let data: Vec<u8> = (pos..pos + n).map(big_byte).collect();
                Some((Ok::<_, std::io::Error>(bytes::Bytes::from(data)), pos + n))
            });
            let mut b = Response::builder().header(header::CONTENT_LENGTH, BIG - start).header(header::ACCEPT_RANGES, "bytes");
            if r.is_some() {
                b = b.status(StatusCode::PARTIAL_CONTENT).header(header::CONTENT_RANGE, format!("bytes {start}-{}/{BIG}", BIG - 1));
            }
            b.body(axum::body::Body::from_stream(body)).unwrap()
        }
        "hls/master.m3u8" => text(
            "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=300000,RESOLUTION=320x180\nlow/index.m3u8\n\
             #EXT-X-STREAM-INF:BANDWIDTH=900000,RESOLUTION=1280x720\nhi/index.m3u8\n"
                .into(),
            m3u8,
        ),
        "hls/hi/index.m3u8" => {
            let mut t = "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:0\n#EXT-X-KEY:METHOD=AES-128,URI=\"../key.bin\"\n".to_string();
            for n in 0..SEGS {
                t += &format!("#EXTINF:2.0,\nseg{n}.ts\n");
            }
            text(t + "#EXT-X-ENDLIST\n", m3u8)
        }
        "hls/low/index.m3u8" => text(
            "#EXTM3U\n#EXTINF:2,\nnope.ts\n#EXT-X-ENDLIST\n".into(),
            m3u8,
        ),
        "hls/key.bin" => KEY.to_vec().into_response(),
        p if p.starts_with("hls/hi/seg") => {
            s.seg_requests.fetch_add(1, Ordering::SeqCst);
            let d = s.delay_ms.load(Ordering::SeqCst);
            if d > 0 {
                tokio::time::sleep(Duration::from_millis(d as u64)).await;
            }
            let n: usize = p
                .trim_start_matches("hls/hi/seg")
                .trim_end_matches(".ts")
                .parse()
                .unwrap();
            encrypt(&seg_bytes("v", n), n as u64).into_response()
        }
        "range/index.m3u8" => {
            let (_, ranges) = blob();
            let mut t = "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MAP:URI=\"all.bin\",BYTERANGE=\"300@0\"\n".to_string();
            for (off, len) in ranges {
                t += &format!("#EXTINF:2.0,\n#EXT-X-BYTERANGE:{len}@{off}\nall.bin\n");
            }
            text(t + "#EXT-X-ENDLIST\n", m3u8)
        }
        "range/all.bin" => {
            let (b, _) = blob();
            let r = headers
                .get(header::RANGE)
                .and_then(|v| v.to_str().ok())
                .unwrap()
                .trim_start_matches("bytes=")
                .to_string();
            let (a, z) = r.split_once('-').unwrap();
            let (a, z): (usize, usize) = (a.parse().unwrap(), z.parse().unwrap());
            (
                StatusCode::PARTIAL_CONTENT,
                [(header::CONTENT_RANGE, format!("bytes {a}-{z}/{}", b.len()))],
                b[a..=z].to_vec(),
            )
                .into_response()
        }
        "dash/manifest.mpd" => text(
            format!(
                r#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT{}S">
<Period><AdaptationSet mimeType="video/mp4"><SegmentTemplate timescale="1" duration="2" startNumber="1" initialization="$RepresentationID$/init.mp4" media="$RepresentationID$/$Number$.m4s"/>
<Representation id="v1" bandwidth="100"/><Representation id="v2" bandwidth="900"/></AdaptationSet>
<AdaptationSet mimeType="audio/mp4"><Representation id="a" bandwidth="64"><SegmentTemplate timescale="1" duration="2" initialization="a/init.mp4" media="a/$Number$.m4s"/></Representation></AdaptationSet>
</Period></MPD>"#,
                SEGS * 2
            ),
            "application/dash+xml",
        ),
        p if p.starts_with("dash/") => {
            let rest = p.trim_start_matches("dash/");
            let (rep, file) = rest.split_once('/').unwrap();
            if file == "init.mp4" {
                return format!("INIT-{rep}").into_bytes().into_response();
            }
            let n: usize = file.trim_end_matches(".m4s").parse().unwrap();
            seg_bytes(rep, n - 1).into_response()
        }
        "live/index.m3u8" => {
            // a new segment every 500 ms, window of 3, ends after 6
            let start = *s.started.lock().unwrap().get_or_insert_with(Instant::now);
            let avail = ((start.elapsed().as_millis() / 500) as usize + 1).min(6);
            let first = avail.saturating_sub(3);
            let mut t =
                format!("#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXT-X-MEDIA-SEQUENCE:{first}\n");
            for n in first..avail {
                t += &format!("#EXTINF:0.3,\nl{n}.ts\n");
            }
            if avail == 6 {
                t += "#EXT-X-ENDLIST\n";
            }
            text(t, m3u8)
        }
        p if p.starts_with("live/l") => {
            let n: usize = p
                .trim_start_matches("live/l")
                .trim_end_matches(".ts")
                .parse()
                .unwrap();
            seg_bytes("l", n).into_response()
        }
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

struct Tmp(PathBuf);
impl Drop for Tmp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
fn tmp() -> Tmp {
    static N: AtomicUsize = AtomicUsize::new(0);
    let p = std::env::temp_dir().join(format!(
        "dlst-{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::SeqCst)
    ));
    std::fs::create_dir_all(&p).unwrap();
    Tmp(p)
}

fn opts(url: String, dir: &Path) -> DownloadOptions {
    // exact byte comparison needs the raw assembled tracks
    std::env::set_var("DL_FFMPEG", "/nonexistent/ffmpeg");
    let mut o = DownloadOptions::new(url);
    o.dir = dir.to_path_buf();
    o.connections = 4;
    o.system_proxy = false;
    o.retry_base = Duration::from_millis(20);
    o
}

fn concat(track: &str) -> Vec<u8> {
    (0..SEGS).flat_map(|n| seg_bytes(track, n)).collect()
}

#[tokio::test]
async fn hls_master_aes128_best_variant() {
    let (base, _) = server().await;
    let d = tmp();
    let dl = StreamDownloader::new(opts(format!("{base}/hls/master.m3u8"), &d.0), None).unwrap();
    let out = dl.run().await.unwrap();
    assert_eq!(out.extension().unwrap(), "ts", "no ffmpeg: TS stays TS");
    assert_eq!(
        out.file_name().unwrap(),
        "hls.ts",
        "generic 'master' name replaced by its folder"
    );
    assert_eq!(std::fs::read(&out).unwrap(), concat("v"));
    assert!(
        !dl_core::stream::parts_dir(&out.with_extension("mp4")).exists(),
        "work dir removed"
    );
}

#[tokio::test]
async fn hls_byte_ranges_with_init_map() {
    let (base, _) = server().await;
    let d = tmp();
    let dl = StreamDownloader::new(
        opts(format!("{base}/range/index.m3u8"), &d.0),
        Some(StreamKind::Hls),
    )
    .unwrap();
    let out = dl.run().await.unwrap();
    assert_eq!(out.extension().unwrap(), "mp4");
    let (b, _) = blob();
    assert_eq!(std::fs::read(&out).unwrap(), b);
}

#[tokio::test]
async fn dash_video_and_audio_without_ffmpeg() {
    let (base, _) = server().await;
    let d = tmp();
    let dl = StreamDownloader::new(opts(format!("{base}/dash/manifest.mpd"), &d.0), None).unwrap();
    let out = dl.run().await.unwrap();
    assert!(
        out.to_string_lossy().ends_with("manifest.video.mp4")
            || out.to_string_lossy().ends_with("dash.video.mp4"),
        "{}",
        out.display()
    );
    let mut v = b"INIT-v2".to_vec();
    v.extend(concat("v2"));
    assert_eq!(std::fs::read(&out).unwrap(), v, "best video representation");
    let audio = out.with_file_name(
        out.file_name()
            .unwrap()
            .to_string_lossy()
            .replace(".video.mp4", ".audio.m4a"),
    );
    let mut a = b"INIT-a".to_vec();
    a.extend(concat("a"));
    assert_eq!(std::fs::read(audio).unwrap(), a);
}

#[tokio::test]
async fn hls_cancel_then_resume_skips_finished_segments() {
    let (base, srv) = server().await;
    let d = tmp();
    srv.delay_ms.store(400, Ordering::SeqCst);
    let mut o = opts(format!("{base}/hls/hi/index.m3u8"), &d.0);
    o.connections = 2;
    o.output = Some(d.0.join("movie.mp4"));
    let dl = StreamDownloader::new(o.clone(), None).unwrap();
    let cancel = dl.cancel_handle();
    let counter = srv.seg_requests.clone();
    tokio::spawn(async move {
        // cancel once the first segments are in flight
        while counter.load(Ordering::SeqCst) < 3 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
        cancel.cancel();
    });
    assert!(matches!(dl.run().await, Err(DlError::Cancelled)));
    let first = srv.seg_requests.load(Ordering::SeqCst);
    assert!(first < SEGS, "cancelled early ({first})");
    srv.delay_ms.store(0, Ordering::SeqCst);
    let dl = StreamDownloader::new(o, None).unwrap();
    let out = dl.run().await.unwrap();
    assert_eq!(std::fs::read(&out).unwrap(), concat("v"));
    let total = srv.seg_requests.load(Ordering::SeqCst);
    assert!(
        total <= SEGS + 2,
        "finished segments were fetched again: {total}"
    );
}

#[tokio::test]
async fn live_hls_is_recorded_until_endlist() {
    let (base, _) = server().await;
    let d = tmp();
    let dl = StreamDownloader::new(opts(format!("{base}/live/index.m3u8"), &d.0), None).unwrap();
    let out = tokio::time::timeout(Duration::from_secs(20), dl.run())
        .await
        .unwrap()
        .unwrap();
    let want: Vec<u8> = (0..6).flat_map(|n| seg_bytes("l", n)).collect();
    assert_eq!(std::fs::read(out).unwrap(), want);
}

#[tokio::test]
async fn cookies_stay_on_the_page_origin() {
    let (base, srv) = server().await;
    let d = tmp();
    let mut o = opts(format!("{base}/xo/index.m3u8"), &d.0);
    o.headers = vec![
        ("Cookie".into(), "session=secret".into()),
        ("Referer".into(), "https://site/page".into()),
    ];
    let out = StreamDownloader::new(o, None).unwrap().run().await.unwrap();
    let want: Vec<u8> = (0..2).flat_map(|n| seg_bytes("x", n)).collect();
    assert_eq!(std::fs::read(out).unwrap(), want);
    let seen = srv.cookies.lock().unwrap().clone();
    let had = |p: &str| seen.iter().find(|(x, _)| x == p).map(|(_, c)| *c).unwrap();
    assert!(had("xo/index.m3u8"), "same origin gets the cookie");
    assert!(had("xo/key.bin"), "same-origin key gets the cookie");
    assert!(had("xo/seg1.ts"), "relative segment is same origin");
    assert!(
        !had("xo/seg0.ts"),
        "cross-origin segment must not get the cookie"
    );
}

#[tokio::test]
async fn large_single_file_streams_and_resumes() {
    let (base, srv) = server().await;
    let d = tmp();
    let mut o = opts(format!("{base}/big/manifest.mpd"), &d.0);
    // total transfer takes ~2.5 s; only idle time may count toward this
    o.read_timeout = Duration::from_millis(400);
    o.max_retries = 0;
    o.output = Some(d.0.join("big.mp4"));
    let dl = StreamDownloader::new(o.clone(), None).unwrap();
    let cancel = dl.cancel_handle();
    let p = dl.progress();
    tokio::spawn(async move {
        while p.downloaded() < 800_000 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        cancel.cancel();
    });
    assert!(matches!(dl.run().await, Err(DlError::Cancelled)));
    let out = StreamDownloader::new(o, None).unwrap().run().await.unwrap();
    let got = std::fs::read(&out).unwrap();
    assert_eq!(got.len() as u64, BIG);
    assert!(got
        .iter()
        .enumerate()
        .all(|(i, b)| *b == big_byte(i as u64)));
    let ranges = srv.big_ranges.lock().unwrap().clone();
    assert_eq!(ranges.len(), 2, "{ranges:?}");
    let resumed_at: u64 = ranges[1]
        .trim_start_matches("bytes=")
        .split('-')
        .next()
        .unwrap()
        .parse()
        .unwrap();
    assert!(
        resumed_at >= 800_000,
        "second request continues the partial segment: {ranges:?}"
    );
}

#[tokio::test]
async fn origin_is_sent_like_a_web_player_and_refusals_say_what_failed() {
    let (base, _) = server().await;
    let d = tmp();
    let mut o = opts(format!("{base}/og/index.m3u8"), &d.0);
    o.headers = vec![("Referer".into(), "https://site.example/watch/1".into())];
    let out = StreamDownloader::new(o, None).unwrap().run().await.unwrap();
    let want: Vec<u8> = (0..2).flat_map(|n| seg_bytes("o", n)).collect();
    assert_eq!(std::fs::read(out).unwrap(), want);

    let o = opts(format!("{base}/nope/index.m3u8"), &d.0);
    let e = StreamDownloader::new(o, None)
        .unwrap()
        .run()
        .await
        .unwrap_err()
        .to_string();
    assert!(e.contains("HTTP 403 for the playlist at 127.0.0.1"), "{e}");
}
