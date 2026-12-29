use axum::{
    body::Body,
    extract::Query,
    http::{header, HeaderMap, StatusCode},
    response::Response,
    routing::get,
    Router,
};
use dl_daemon::{Config, Daemon};
use dl_ipc::{NewTask, Request, Status, TaskInfo};
use serde::Deserialize;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

fn byte_at(i: u64) -> u8 {
    (i.wrapping_mul(31) ^ (i >> 7)) as u8
}

#[derive(Deserialize)]
struct Q {
    size: u64,
    bps: Option<u64>,
    name: Option<String>,
}

async fn file(Query(q): Query<Q>, headers: HeaderMap) -> Response {
    let (start, end) = match headers.get(header::RANGE).and_then(|v| v.to_str().ok()) {
        Some(r) => {
            let r = r.trim_start_matches("bytes=");
            let (a, b) = r.split_once('-').unwrap();
            let a: u64 = a.parse().unwrap();
            let b: u64 = if b.is_empty() {
                q.size - 1
            } else {
                b.parse::<u64>().unwrap().min(q.size - 1)
            };
            (a, b + 1)
        }
        None => (0, q.size),
    };
    let bps = q.bps;
    let t0 = tokio::time::Instant::now();
    let s = futures_util::stream::unfold(start, move |pos| async move {
        if pos >= end {
            return None;
        }
        let n = (32 * 1024u64).min(end - pos);
        if let Some(bps) = bps {
            let done = pos - start + n;
            tokio::time::sleep_until(t0 + Duration::from_secs_f64(done as f64 / bps as f64)).await;
        }
        let data: Vec<u8> = (pos..pos + n).map(byte_at).collect();
        Some((Ok::<_, std::io::Error>(bytes::Bytes::from(data)), pos + n))
    });
    let mut b = Response::builder()
        .header(header::CONTENT_LENGTH, end - start)
        .header(header::ACCEPT_RANGES, "bytes")
        .header(header::ETAG, "\"v1\"");
    if let Some(n) = q.name {
        b = b.header(
            header::CONTENT_DISPOSITION,
            format!("attachment; filename=\"{n}\""),
        );
    }
    if headers.contains_key(header::RANGE) {
        b = b.status(StatusCode::PARTIAL_CONTENT).header(
            header::CONTENT_RANGE,
            format!("bytes {start}-{}/{}", end - 1, q.size),
        );
    }
    b.body(Body::from_stream(s)).unwrap()
}

async fn server() -> String {
    let app = Router::new().route("/f", get(file));
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let a = l.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    format!("http://{a}")
}

struct Tmp(PathBuf);
impl Drop for Tmp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
fn tmp() -> Tmp {
    let p = std::env::temp_dir().join(format!(
        "dld-{}-{}",
        std::process::id(),
        dl_ipc::new_token()
    ));
    std::fs::create_dir_all(&p).unwrap();
    Tmp(p)
}

fn tweak(o: &mut dl_core::DownloadOptions) {
    o.min_split = 64 * 1024;
    o.retry_base = Duration::from_millis(50);
    o.save_interval = Duration::from_millis(100);
}

fn cfg(t: &Tmp) -> Config {
    let mut c = Config::new(t.0.join("state"));
    c.default_dir = t.0.join("dl");
    c.system_proxy = false;
    c.max_active = 2;
    c.tweak = Some(tweak);
    c
}

fn task(url: String) -> NewTask {
    NewTask {
        url,
        connections: Some(4),
        ..Default::default()
    }
}

fn check(path: &Path, size: u64) {
    let d = std::fs::read(path).unwrap();
    assert_eq!(d.len() as u64, size, "{}", path.display());
    assert!(
        d.iter().enumerate().all(|(i, b)| *b == byte_at(i as u64)),
        "content of {}",
        path.display()
    );
}

async fn wait_for(d: &Daemon, f: impl Fn(&[TaskInfo]) -> bool, secs: u64) -> Vec<TaskInfo> {
    let t = Instant::now();
    loop {
        let l = d.list();
        if f(&l) {
            return l;
        }
        assert!(
            t.elapsed() < Duration::from_secs(secs),
            "timeout, tasks: {l:#?}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn all_done(l: &[TaskInfo]) -> bool {
    l.iter().all(|t| t.status == Status::Done)
}

#[tokio::test]
async fn queue_runs_everything_with_limit_and_unique_names() {
    let base = server().await;
    let t = tmp();
    let d = Daemon::load(cfg(&t)).unwrap();
    // same server name three times + one explicit name twice
    for i in 0..3 {
        d.add(task(format!(
            "{base}/f?size={}&name=same.bin&bps=4000000",
            300_000 + i
        )))
        .unwrap();
    }
    for i in 0..2 {
        d.add(NewTask {
            filename: Some("mine.bin".into()),
            ..task(format!("{base}/f?size={}&x={i}", 200_000))
        })
        .unwrap();
    }
    // never more than max_active at once
    let mut peak = 0;
    let start = Instant::now();
    loop {
        let l = d.list();
        peak = peak.max(l.iter().filter(|t| t.status == Status::Running).count());
        if all_done(&l) {
            break;
        }
        assert!(start.elapsed() < Duration::from_secs(20), "{l:#?}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(peak <= 2, "peak {peak}");
    let l = d.list();
    let mut files: Vec<_> = l.iter().map(|t| t.file.clone().unwrap()).collect();
    for t in &l {
        let size: u64 = t
            .url
            .split("size=")
            .nth(1)
            .unwrap()
            .split('&')
            .next()
            .unwrap()
            .parse()
            .unwrap();
        check(Path::new(t.file.as_ref().unwrap()), size);
    }
    files.sort();
    files.dedup();
    assert_eq!(files.len(), 5, "names must be unique: {files:?}");
}

#[tokio::test]
async fn duplicate_url_returns_existing_task() {
    let base = server().await;
    let t = tmp();
    let d = Daemon::load(cfg(&t)).unwrap();
    let url = format!("{base}/f?size=2000000&bps=1000000");
    let a = d.add(task(url.clone())).unwrap();
    let b = d.add(task(url)).unwrap();
    assert_eq!(a, b);
    assert!(d.add(task("file:///etc/passwd".into())).is_err());
}

#[tokio::test]
async fn pause_and_resume() {
    let base = server().await;
    let t = tmp();
    let d = Daemon::load(cfg(&t)).unwrap();
    let size = 3_000_000;
    let id = d
        .add(task(format!("{base}/f?size={size}&name=p.bin&bps=1500000")))
        .unwrap();
    wait_for(&d, |l| l[0].downloaded > 200_000, 10).await;
    d.pause(id).unwrap();
    let l = wait_for(&d, |l| l[0].status == Status::Paused, 10).await;
    let file = PathBuf::from(l[0].file.clone().unwrap());
    let (part, state) = dl_core::state::side_paths(&file);
    assert!(part.exists() && state.exists());
    let before = l[0].downloaded;
    assert!(before < size);
    d.resume(id).unwrap();
    let l = wait_for(&d, all_done, 20).await;
    check(&file, size);
    assert_eq!(l[0].file.as_deref(), Some(file.to_str().unwrap()));
}

#[tokio::test]
async fn remove_running_task_deletes_partial_files() {
    let base = server().await;
    let t = tmp();
    let d = Daemon::load(cfg(&t)).unwrap();
    let id = d
        .add(task(format!(
            "{base}/f?size=4000000&name=r.bin&bps=1000000"
        )))
        .unwrap();
    let l = wait_for(&d, |l| l[0].downloaded > 100_000 && l[0].file.is_some(), 10).await;
    let file = PathBuf::from(l[0].file.clone().unwrap());
    d.remove(id, true).unwrap();
    wait_for(&d, |l| l.is_empty(), 10).await;
    let (part, state) = dl_core::state::side_paths(&file);
    assert!(!part.exists() && !state.exists() && !file.exists());
}

#[tokio::test]
async fn shutdown_and_restart_resumes_over_tcp() {
    let base = server().await;
    let t = tmp();
    let c = cfg(&t);
    let state = c.state_dir.clone();
    let srv = tokio::spawn(Daemon::load(c.clone()).unwrap().serve());
    let st = state.clone();
    let wait_ep = tokio::task::spawn_blocking(move || {
        for _ in 0..100 {
            if dl_ipc::ping(&st) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(30));
        }
        false
    });
    assert!(wait_ep.await.unwrap(), "daemon did not come up");

    let size = 6_000_000u64;
    let url = format!("{base}/f?size={size}&name=s.bin&bps=500000");
    let st = state.clone();
    let id = tokio::task::spawn_blocking(move || {
        // a wrong token is refused
        let mut ep = dl_ipc::read_endpoint(&st).unwrap();
        let good = ep.token.clone();
        ep.token = "nope".into();
        let r = dl_ipc::call_endpoint(&ep, &Request::List, Duration::from_secs(2)).unwrap();
        assert!(!r.ok);
        ep.token = good;
        let r = dl_ipc::call(&st, &Request::Add { task: task(url) }).unwrap();
        assert!(r.ok, "{r:?}");
        r.id.unwrap()
    })
    .await
    .unwrap();

    tokio::time::sleep(Duration::from_millis(600)).await;
    let st = state.clone();
    tokio::task::spawn_blocking(move || dl_ipc::call(&st, &Request::Shutdown).unwrap())
        .await
        .unwrap();
    srv.await.unwrap().unwrap();
    assert!(!dl_ipc::endpoint_file(&state).exists());

    // queue.json keeps the task as Queued with a known file
    let q: serde_json::Value =
        serde_json::from_slice(&std::fs::read(state.join("queue.json")).unwrap()).unwrap();
    let rec = &q["tasks"][0];
    assert_eq!(rec["id"], id);
    assert_eq!(rec["status"], "queued");
    let file = PathBuf::from(rec["file"].as_str().unwrap());
    assert!(rec["downloaded"].as_u64().unwrap() > 0);

    // a new daemon picks it up and finishes the same file
    let d = Daemon::load(c).unwrap();
    let d2 = d.clone();
    let srv = tokio::spawn(d2.serve());
    wait_for(&d, all_done, 20).await;
    check(&file, size);
    d.handle(Request::Shutdown);
    srv.await.unwrap().unwrap();
}

#[tokio::test]
async fn settings_persist_and_apply() {
    let t = tmp();
    let d = Daemon::load(cfg(&t)).unwrap();
    let r = d.handle(Request::Config {
        set: Some(dl_ipc::Settings {
            max_active: Some(5),
            default_dir: Some(t.0.join("x").to_string_lossy().into()),
            connections: Some(99),
        }),
    });
    let s = r.settings.unwrap();
    assert_eq!(s.max_active, Some(5));
    assert_eq!(s.connections, Some(32), "clamped");
    // a new daemon reads settings.json
    let d2 = Daemon::load(cfg(&t)).unwrap();
    let s2 = d2.handle(Request::Config { set: None }).settings.unwrap();
    assert_eq!(s2.max_active, Some(5));
    assert!(s2.default_dir.unwrap().ends_with("x"));
}

#[tokio::test]
async fn download_folder_setting_is_checked_saved_and_used() {
    let base = server().await;
    let t = tmp();
    let d = Daemon::load(cfg(&t)).unwrap();
    let set = |dir: &str| {
        d.handle(dl_ipc::Request::Config {
            set: Some(dl_ipc::Settings {
                default_dir: Some(dir.into()),
                ..Default::default()
            }),
        })
    };
    let r = set("relative/folder");
    assert!(!r.ok && r.error.unwrap().contains("full path"));

    let target = t.0.join("my downloads");
    let r = set(target.to_str().unwrap());
    assert!(r.ok, "{:?}", r.error);
    assert_eq!(r.settings.unwrap().default_dir.as_deref(), target.to_str());
    // persisted for the next start
    let saved = std::fs::read_to_string(t.0.join("state/settings.json")).unwrap();
    assert!(saved.contains("my downloads"));

    d.add(task(format!("{base}/f?size=100000&name=here.bin")))
        .unwrap();
    let tasks = wait_for(
        &d,
        |ts| ts.iter().all(|t| t.status == dl_ipc::Status::Done),
        20,
    )
    .await;
    assert_eq!(
        Path::new(tasks[0].file.as_deref().unwrap())
            .parent()
            .unwrap(),
        target
    );
    drop(d);
    let d2 = Daemon::load(cfg(&t)).unwrap();
    let r = d2.handle(dl_ipc::Request::Config { set: None });
    assert_eq!(
        r.settings.unwrap().default_dir.as_deref(),
        target.to_str(),
        "setting survives a restart"
    );
}

#[tokio::test]
async fn finished_tasks_report_average_and_peak_speed() {
    let base = server().await;
    let t = tmp();
    let d = Daemon::load(cfg(&t)).unwrap();
    // 4 connections x 500 KB/s for 3 MB: a few seconds of transfer
    d.add(task(format!("{base}/f?size=3000000&name=s.bin&bps=500000")))
        .unwrap();
    let tasks = wait_for(
        &d,
        |ts| ts.iter().all(|t| t.status == dl_ipc::Status::Done),
        30,
    )
    .await;
    let t0 = &tasks[0];
    assert!(t0.active_secs >= 1, "{t0:?}");
    assert!(
        t0.avg_speed > 300_000 && t0.avg_speed < 4_000_000,
        "avg {}",
        t0.avg_speed
    );
    assert!(
        t0.max_speed >= t0.avg_speed && t0.max_speed < 6_000_000,
        "peak {} must not be below avg {}",
        t0.max_speed,
        t0.avg_speed
    );
}

/// A page title of ~300 characters (the popup sends `<title>.mp4`) used to
/// reach the file system unchanged: "os error 123" on Windows, ENAMETOOLONG
/// on Linux. The daemon now shortens it, keeps ".mp4", and both copies
/// finish under distinct names.
#[tokio::test]
async fn very_long_filename_from_extension_is_shortened() {
    let base = server().await;
    let t = tmp();
    let d = Daemon::load(cfg(&t)).unwrap();
    let title = "【4K】超絶かわいい新人——初めての撮影会！[限定] Vol.2 😀 ".repeat(10);
    let name = format!("{title}\t.mp4");
    assert!(name.chars().count() >= 300);
    for i in 0..2 {
        d.add(NewTask {
            filename: Some(name.clone()),
            ..task(format!("{base}/f?size=150000&long={i}"))
        })
        .unwrap();
    }
    let l = wait_for(&d, |l| l.len() == 2 && all_done(l), 20).await;
    let mut names = vec![];
    for t in &l {
        let p = PathBuf::from(t.file.as_ref().unwrap());
        check(&p, 150_000);
        let n = p.file_name().unwrap().to_string_lossy().into_owned();
        assert!(n.ends_with(".mp4"), "{n}");
        // the cap is in the file system's own unit: UTF-16 units on
        // Windows, bytes elsewhere
        if cfg!(windows) {
            assert!(n.encode_utf16().count() <= 255 - ".dlstate.tmp".len());
        } else {
            assert!(n.len() <= 255 - ".dlstate.tmp".len(), "{} bytes", n.len());
        }
        assert!(!n.contains('\t'));
        assert!(n.starts_with("【4K】超絶かわいい新人——初めての撮影会！[限定] Vol.2 😀"));
        names.push(n);
    }
    names.sort();
    names.dedup();
    assert_eq!(names.len(), 2, "{names:?}");
}
