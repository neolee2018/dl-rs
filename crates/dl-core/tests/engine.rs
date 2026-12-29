//! End-to-end tests against an in-process mock server that can misbehave:
//! ignore Range, drop connections, throttle, change ETag, go slow.

use axum::{
    body::Body,
    extract::{Query, State},
    http::{header, HeaderMap, StatusCode},
    response::Response,
    routing::get,
    Router,
};
use bytes::Bytes;
use dl_core::{DlError, DownloadOptions, Downloader};
use futures_util::stream;
use serde::Deserialize;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

#[derive(Deserialize, Default, Clone)]
struct Q {
    size: u64,
    #[serde(default)]
    norange: bool,
    /// drop each connection after this many bytes
    drop: Option<u64>,
    etag: Option<String>,
    /// percent of requests answered with 429
    throttle: Option<u32>,
    /// per-connection speed in bytes/s
    bps: Option<u64>,
    name: Option<String>,
    /// answer 429 when more than this many bodies are being streamed
    maxconn: Option<usize>,
    /// the first N distinct non-zero range starts fail (HTTP 500) 3 times each
    poison: Option<usize>,
}

#[derive(Clone, Default)]
struct Srv {
    active: Arc<AtomicUsize>,
    requests: Arc<AtomicUsize>,
    poisoned: Arc<std::sync::Mutex<std::collections::HashMap<u64, u32>>>,
    /// content generation; bumping it changes every byte (file replaced)
    generation: Arc<AtomicUsize>,
}

struct ConnGuard(Arc<AtomicUsize>);
impl Drop for ConnGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

fn byte_at(i: u64) -> u8 {
    (i.wrapping_mul(2654435761) >> 13) as u8 ^ (i as u8)
}

fn expected(size: u64) -> Vec<u8> {
    (0..size).map(byte_at).collect()
}

async fn file(State(srv): State<Srv>, Query(q): Query<Q>, headers: HeaderMap) -> Response {
    srv.requests.fetch_add(1, Ordering::SeqCst);
    let now = srv.active.fetch_add(1, Ordering::SeqCst) + 1;
    let guard = ConnGuard(srv.active.clone());
    if q.maxconn.is_some_and(|m| now > m) {
        return Response::builder()
            .status(StatusCode::TOO_MANY_REQUESTS)
            .body(Body::empty())
            .unwrap();
    }
    if let Some(p) = q.throttle {
        if rand::random_range(0..100) < p {
            return Response::builder()
                .status(StatusCode::TOO_MANY_REQUESTS)
                .header(header::RETRY_AFTER, "0")
                .body(Body::empty())
                .unwrap();
        }
    }
    let mut start = 0;
    let mut end = q.size; // exclusive
    let mut partial = false;
    let if_range_ok = match (headers.get(header::IF_RANGE), &q.etag) {
        (Some(v), Some(e)) => v.to_str().unwrap() == e,
        (Some(_), None) => false,
        (None, _) => true,
    };
    if !q.norange && if_range_ok {
        if let Some(r) = headers.get(header::RANGE).and_then(|v| v.to_str().ok()) {
            let r = r.trim_start_matches("bytes=");
            let (a, b) = r.split_once('-').unwrap();
            let a: u64 = a.parse().unwrap();
            if a >= q.size {
                return Response::builder()
                    .status(StatusCode::RANGE_NOT_SATISFIABLE)
                    .header(header::CONTENT_RANGE, format!("bytes */{}", q.size))
                    .body(Body::empty())
                    .unwrap();
            }
            if let Some(n) = q.poison.filter(|_| a > 0) {
                let mut m = srv.poisoned.lock().unwrap();
                let known = m.len();
                let fails = m.entry(a).or_insert(if known < n { 3 } else { 0 });
                if *fails > 0 {
                    *fails -= 1;
                    return Response::builder()
                        .status(StatusCode::INTERNAL_SERVER_ERROR)
                        .body(Body::empty())
                        .unwrap();
                }
            }
            start = a;
            if !b.is_empty() {
                end = (b.parse::<u64>().unwrap() + 1).min(q.size);
            }
            partial = true;
        }
    }

    let chunk = 16 * 1024u64;
    let drop_after = q.drop;
    let bps = q.bps;
    let guard = Arc::new(guard);
    let t0 = tokio::time::Instant::now();
    let gen = srv.generation.load(Ordering::SeqCst) as u8;
    let s = stream::unfold((start, 0u64), move |(pos, sent)| {
        let _keep = &guard; // moved into the closure: released when the body is dropped
        async move {
            if pos >= end {
                return None;
            }
            if let Some(d) = drop_after {
                if sent >= d {
                    return Some((Err(std::io::Error::other("drop")), (end, sent)));
                }
            }
            let n = chunk.min(end - pos);
            if let Some(bps) = bps {
                // pace against the response start so timer granularity
                // (15.6 ms on Windows) does not accumulate
                tokio::time::sleep_until(
                    t0 + Duration::from_secs_f64((sent + n) as f64 / bps as f64),
                )
                .await;
            }
            let data: Vec<u8> = (pos..pos + n).map(|i| byte_at(i) ^ gen).collect();
            Some((
                Ok::<_, std::io::Error>(Bytes::from(data)),
                (pos + n, sent + n),
            ))
        }
    });

    let mut b = Response::builder()
        .header(header::CONTENT_LENGTH, end - start)
        .header(
            header::ACCEPT_RANGES,
            if q.norange { "none" } else { "bytes" },
        );
    if let Some(e) = &q.etag {
        b = b.header(header::ETAG, e);
    }
    if let Some(n) = &q.name {
        b = b.header(
            header::CONTENT_DISPOSITION,
            format!(
                "attachment; filename*=UTF-8''{}",
                percent_encoding::utf8_percent_encode(n, percent_encoding::NON_ALPHANUMERIC)
            ),
        );
    }
    if partial {
        b = b.status(StatusCode::PARTIAL_CONTENT).header(
            header::CONTENT_RANGE,
            format!("bytes {}-{}/{}", start, end - 1, q.size),
        );
    }
    b.body(Body::from_stream(s)).unwrap()
}

async fn server() -> String {
    server_with_state().await.0
}

async fn server_with_state() -> (String, Srv) {
    let srv = Srv::default();
    let app = Router::new()
        .route("/file", get(file))
        .route("/dl/{name}", get(file))
        .with_state(srv.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (format!("http://{addr}"), srv)
}

fn opts(url: String, out: &Path) -> DownloadOptions {
    let mut o = DownloadOptions::new(url);
    o.output = Some(out.to_path_buf());
    o.min_split = 256 * 1024;
    o.retry_base = Duration::from_millis(20);
    o.read_timeout = Duration::from_secs(5);
    o.system_proxy = false;
    o
}

fn assert_file(path: &Path, size: u64) {
    let got = std::fs::read(path).unwrap();
    assert_eq!(got.len() as u64, size, "size");
    assert!(got == expected(size), "content mismatch");
    let (part, state) = dl_core::state::side_paths(path);
    assert!(
        !part.exists() && !state.exists(),
        "side files must be cleaned up"
    );
}

fn tmp() -> tempdir::Dir {
    tempdir::Dir::new()
}

mod tempdir {
    pub struct Dir(pub std::path::PathBuf);
    impl Dir {
        pub fn new() -> Self {
            let p = std::env::temp_dir().join(format!("dl-test-{}", rand::random::<u64>()));
            std::fs::create_dir_all(&p).unwrap();
            Dir(p)
        }
    }
    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
}

const MB: u64 = 1024 * 1024;

#[tokio::test]
async fn segmented_download_is_byte_exact() {
    let base = server().await;
    let d = tmp();
    let out = d.0.join("a.bin");
    let size = 8 * MB + 12345;
    let path = Downloader::new(opts(format!("{base}/file?size={size}&etag=v1"), &out))
        .unwrap()
        .run()
        .await
        .unwrap();
    assert_eq!(path, out);
    assert_file(&out, size);
}

#[tokio::test]
async fn sha256_is_checked() {
    let base = server().await;
    let d = tmp();
    let out = d.0.join("h.bin");
    let mut o = opts(format!("{base}/file?size=100000"), &out);
    o.sha256 = Some("00".repeat(32));
    let err = Downloader::new(o).unwrap().run().await.unwrap_err();
    assert!(matches!(err, DlError::HashMismatch { .. }), "{err}");
}

#[tokio::test]
async fn server_without_range_support() {
    let base = server().await;
    let d = tmp();
    let out = d.0.join("b.bin");
    let size = 3 * MB;
    let dl = Downloader::new(opts(format!("{base}/file?size={size}&norange=true"), &out)).unwrap();
    dl.run().await.unwrap();
    assert!(!dl.progress().resumable());
    assert_file(&out, size);
}

#[tokio::test]
async fn survives_dropped_connections() {
    let base = server().await;
    let d = tmp();
    let out = d.0.join("c.bin");
    let size = 6 * MB;
    Downloader::new(opts(
        format!("{base}/file?size={size}&drop=700000&etag=x"),
        &out,
    ))
    .unwrap()
    .run()
    .await
    .unwrap();
    assert_file(&out, size);
}

#[tokio::test]
async fn survives_throttling() {
    let base = server().await;
    let d = tmp();
    let out = d.0.join("t.bin");
    let size = 4 * MB;
    let mut o = opts(format!("{base}/file?size={size}&throttle=30&etag=x"), &out);
    o.max_retries = 30;
    Downloader::new(o).unwrap().run().await.unwrap();
    assert_file(&out, size);
}

#[tokio::test]
async fn resume_after_cancel() {
    let base = server().await;
    let d = tmp();
    let out = d.0.join("r.bin");
    let size = 8 * MB;

    // run 1: slow server, cancel part way
    let mut o = opts(format!("{base}/file?size={size}&etag=e1&bps=1000000"), &out);
    o.connections = 4;
    let dl = Downloader::new(o).unwrap();
    let cancel = dl.cancel_handle();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(1200)).await;
        cancel.cancel();
    });
    let err = dl.run().await.unwrap_err();
    assert!(matches!(err, DlError::Cancelled), "{err}");
    let (part, state) = dl_core::state::side_paths(&out);
    assert!(part.exists() && state.exists());
    let saved = dl_core::state::SavedState::load(&state).unwrap();
    let done = saved.downloaded();
    assert!(done > 0 && done < size, "partial progress saved: {done}");

    // run 2: different URL (as if the link was refreshed), same file
    let dl = Downloader::new(opts(format!("{base}/file?size={size}&etag=e1"), &out)).unwrap();
    let p = dl.progress();
    let h = tokio::spawn(async move { dl.run().await });
    // the first progress value seen must be the saved amount, not ~zero
    let first = loop {
        let v = p.downloaded();
        if v > 0 || h.is_finished() {
            break v;
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    };
    assert!(first >= done, "resumed from {first}, saved {done}");
    h.await.unwrap().unwrap();
    assert_file(&out, size);
}

#[tokio::test]
async fn changed_file_restarts_cleanly() {
    let base = server().await;
    let d = tmp();
    let out = d.0.join("x.bin");
    let size = 4 * MB;
    let dl = Downloader::new(opts(
        format!("{base}/file?size={size}&etag=old&bps=800000"),
        &out,
    ))
    .unwrap();
    let cancel = dl.cancel_handle();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(600)).await;
        cancel.cancel();
    });
    assert!(dl.run().await.is_err());
    // the server now reports a new ETag: saved progress must be discarded
    Downloader::new(opts(format!("{base}/file?size={size}&etag=new"), &out))
        .unwrap()
        .run()
        .await
        .unwrap();
    assert_file(&out, size);
}

#[tokio::test]
async fn empty_file() {
    let base = server().await;
    let d = tmp();
    let out = d.0.join("empty.bin");
    Downloader::new(opts(format!("{base}/file?size=0"), &out))
        .unwrap()
        .run()
        .await
        .unwrap();
    assert_eq!(std::fs::metadata(&out).unwrap().len(), 0);
}

#[tokio::test]
async fn name_from_server_and_no_overwrite() {
    let base = server().await;
    let d = tmp();
    let mut o = DownloadOptions::new(format!("{base}/file?size=1000&name=%E6%8A%A5%E5%91%8A.pdf"));
    o.dir = d.0.clone();
    o.system_proxy = false;
    o.retry_base = Duration::from_millis(20);
    let p1 = Downloader::new(o.clone()).unwrap().run().await.unwrap();
    assert_eq!(p1.file_name().unwrap(), "报告.pdf");
    let p2 = Downloader::new(o).unwrap().run().await.unwrap();
    assert_eq!(p2.file_name().unwrap(), "报告 (1).pdf");

    let mut o = DownloadOptions::new(format!("{base}/dl/setup%20v2.exe?size=10"));
    o.dir = d.0.clone();
    o.system_proxy = false;
    o.retry_base = Duration::from_millis(20);
    let p3 = Downloader::new(o).unwrap().run().await.unwrap();
    assert_eq!(p3.file_name().unwrap(), "setup v2.exe");
}

#[tokio::test]
async fn rate_limit_is_respected() {
    let base = server().await;
    let d = tmp();
    let out = d.0.join("l.bin");
    let size = 2 * MB;
    let mut o = opts(format!("{base}/file?size={size}&etag=x"), &out);
    o.rate_limit = Some(2 * MB);
    let t = std::time::Instant::now();
    Downloader::new(o).unwrap().run().await.unwrap();
    let secs = t.elapsed().as_secs_f64();
    assert!(secs > 0.7, "2 MB at 2 MB/s took only {secs:.2}s");
    assert_file(&out, size);
}

#[tokio::test]
async fn adapts_to_connection_limit_without_request_storm() {
    let (base, srv) = server_with_state().await;
    let d = tmp();
    let out = d.0.join("m.bin");
    let size = 16 * MB;
    let mut o = opts(
        format!("{base}/file?size={size}&etag=x&maxconn=2&bps=8000000"),
        &out,
    );
    o.connections = 8;
    let dl = Downloader::new(o).unwrap();
    let t = std::time::Instant::now();
    dl.run().await.unwrap();
    assert_file(&out, size);
    // 2 connections at 8 MB/s each: ~1 s. A stall on 429 back-off would take far longer.
    assert!(
        t.elapsed() < Duration::from_secs(4),
        "took {:?}",
        t.elapsed()
    );
    // connections roll into idle neighbours instead of re-requesting
    let reqs = srv.requests.load(Ordering::SeqCst);
    assert!(reqs < 20, "{reqs} requests");
}

#[tokio::test]
async fn one_connection_giving_up_does_not_fail_the_download() {
    let (base, _srv) = server_with_state().await;
    let d = tmp();
    let out = d.0.join("p.bin");
    let size = 8 * MB;
    let mut o = opts(
        format!("{base}/file?size={size}&poison=2&bps=4000000"),
        &out,
    );
    o.connections = 4;
    o.max_retries = 2;
    Downloader::new(o).unwrap().run().await.unwrap();
    assert_file(&out, size);
}

#[tokio::test]
async fn resume_without_validators_detects_a_replaced_file() {
    let (base, srv) = server_with_state().await;
    let d = tmp();
    let out = d.0.join("nv.bin");
    let size = 4 * MB;
    let mut o = opts(format!("{base}/file?size={size}&bps=1000000"), &out);
    o.connections = 2;
    o.save_interval = Duration::from_millis(100);
    let dl = Downloader::new(o.clone()).unwrap();
    let cancel = dl.cancel_handle();
    let p = dl.progress();
    tokio::spawn(async move {
        while p.downloaded() < 600 * 1024 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
        cancel.cancel();
    });
    assert!(dl.run().await.is_err());
    let (_, state) = dl_core::state::side_paths(&out);
    let st = dl_core::state::SavedState::load(&state).unwrap();
    assert!(
        st.etag.is_none() && st.head_sha.is_some(),
        "head sample saved"
    );

    // the server now serves different bytes of the same size
    srv.generation.store(1, Ordering::SeqCst);
    let mut o2 = o.clone();
    o2.url = format!("{base}/file?size={size}");
    Downloader::new(o2).unwrap().run().await.unwrap();
    let got = std::fs::read(&out).unwrap();
    let want: Vec<u8> = (0..size).map(|i| byte_at(i) ^ 1).collect();
    assert!(
        got == want,
        "must restart instead of mixing old and new bytes"
    );
}
