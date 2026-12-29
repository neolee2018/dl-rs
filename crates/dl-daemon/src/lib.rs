//! dl daemon: a persistent download queue.
//!
//! * listens on 127.0.0.1 (random port) and writes port + token to
//!   `daemon.json` in the state directory
//! * keeps the queue in `queue.json`; unfinished tasks resume after a restart
//! * runs at most `max_active` downloads at once, oldest first
//! * pause = cancel with progress saved; resume = back to the queue

use anyhow::{Context, Result};
use dl_core::{CancelHandle, DlError, DownloadOptions, Job, Progress};

use dl_ipc::{Endpoint, Envelope, NewTask, Request, Response, Settings, Status, TaskInfo};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Notify;

#[derive(Clone, Debug)]
pub struct Config {
    /// state directory (queue.json, daemon.json, daemon.log)
    pub state_dir: PathBuf,
    pub max_active: usize,
    pub default_dir: PathBuf,
    pub default_connections: usize,
    pub system_proxy: bool,
    /// override for tests: retry delays etc.
    pub tweak: Option<fn(&mut DownloadOptions)>,
}

impl Config {
    pub fn new(state_dir: PathBuf) -> Self {
        Self {
            state_dir,
            max_active: 3,
            default_dir: default_download_dir(),
            default_connections: 8,
            system_proxy: true,
            tweak: None,
        }
    }
}

/// The system's Downloads folder (on Windows the "Downloads" known folder,
/// which follows the user if they moved it, e.g. to D:\Downloads).
pub fn default_download_dir() -> PathBuf {
    dirs::download_dir()
        .or_else(|| {
            std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
                .map(|h| PathBuf::from(h).join("Downloads"))
        })
        .unwrap_or_else(|| PathBuf::from("."))
}

/// A download folder must be absolute, exist (or be creatable) and writable.
pub fn check_dir(d: &str) -> Result<PathBuf> {
    let p = PathBuf::from(d.trim());
    if !p.is_absolute() {
        anyhow::bail!("download folder must be a full path, like D:\\Downloads");
    }
    std::fs::create_dir_all(&p).with_context(|| format!("cannot create {}", p.display()))?;
    let probe = p.join(format!(".dl-write-test-{}", std::process::id()));
    std::fs::write(&probe, b"").with_context(|| format!("cannot write to {}", p.display()))?;
    let _ = std::fs::remove_file(&probe);
    Ok(p)
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// What is stored in queue.json for each task.
#[derive(Serialize, Deserialize, Clone, Debug)]
struct Record {
    id: u64,
    spec: NewTask,
    status: Status,
    /// resolved output path once known
    file: Option<String>,
    total: Option<u64>,
    downloaded: u64,
    error: Option<String>,
    created: u64,
    /// transfer statistics across all runs of this task
    #[serde(default)]
    max_speed: u64,
    #[serde(default)]
    active_secs: f64,
    #[serde(default)]
    moved_bytes: u64,
}

impl Record {
    fn avg_speed(&self) -> u64 {
        if self.active_secs > 0.0 {
            (self.moved_bytes as f64 / self.active_secs) as u64
        } else {
            0
        }
    }
}

#[derive(Serialize, Deserialize, Default)]
struct Saved {
    next_id: u64,
    tasks: Vec<Record>,
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Intent {
    Pause,
    Remove { delete_file: bool },
    Requeue,
}

struct Running {
    cancel: CancelHandle,
    progress: Arc<Progress>,
    intent: Option<Intent>,
    speed: f64,
    last: (u64, Instant),
}

struct Task {
    rec: Record,
    run: Option<Running>,
}

struct Inner {
    cfg: Config,
    tasks: BTreeMap<u64, Task>,
    next_id: u64,
    dirty: bool,
    /// set during shutdown: nothing new starts
    stopping: bool,
}

#[derive(Clone)]
pub struct Daemon {
    inner: Arc<Mutex<Inner>>,
    /// serialises name resolution so two new tasks never pick the same file
    naming: Arc<tokio::sync::Mutex<()>>,
    shutdown: Arc<Notify>,
}

impl Daemon {
    /// Load the queue (unfinished tasks go back to Queued).
    pub fn load(mut cfg: Config) -> Result<Self> {
        std::fs::create_dir_all(&cfg.state_dir)?;
        if let Some(s) = std::fs::read(cfg.state_dir.join("settings.json"))
            .ok()
            .and_then(|b| serde_json::from_slice::<Settings>(&b).ok())
        {
            apply(&mut cfg, &s);
        }
        let saved: Saved = std::fs::read(cfg.state_dir.join("queue.json"))
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        let mut tasks = BTreeMap::new();
        for mut rec in saved.tasks {
            if rec.status == Status::Running {
                rec.status = Status::Queued;
            }
            tasks.insert(rec.id, Task { rec, run: None });
        }
        let next_id = saved.next_id.max(tasks.keys().last().map_or(1, |k| k + 1));
        Ok(Self {
            inner: Arc::new(Mutex::new(Inner {
                cfg,
                tasks,
                next_id,
                dirty: false,
                stopping: false,
            })),
            naming: Arc::new(tokio::sync::Mutex::new(())),
            shutdown: Arc::new(Notify::new()),
        })
    }

    fn cfg(&self) -> Config {
        self.inner.lock().unwrap().cfg.clone()
    }

    /// Bind, publish the endpoint and serve until a Shutdown request.
    pub async fn serve(self) -> Result<()> {
        let cfg = self.cfg();
        let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
        let ep = Endpoint {
            port: listener.local_addr()?.port(),
            token: dl_ipc::new_token(),
            pid: std::process::id(),
        };
        write_private(
            &dl_ipc::endpoint_file(&cfg.state_dir),
            &serde_json::to_vec_pretty(&ep)?,
        )?;
        tracing::info!(port = ep.port, "dl daemon listening");

        self.schedule();
        let ticker = tokio::spawn(self.clone().tick());
        let token = Arc::new(ep.token.clone());
        loop {
            tokio::select! {
                acc = listener.accept() => {
                    let Ok((sock, _)) = acc else { continue };
                    let d = self.clone();
                    let token = token.clone();
                    tokio::spawn(async move {
                        if let Err(e) = d.handle_conn(sock, &token).await {
                            tracing::debug!("connection: {e:#}");
                        }
                    });
                }
                _ = self.shutdown.notified() => break,
            }
        }
        ticker.abort();
        self.stop_all().await;
        let _ = std::fs::remove_file(dl_ipc::endpoint_file(&cfg.state_dir));
        tracing::info!("dl daemon stopped");
        Ok(())
    }

    async fn handle_conn(&self, sock: TcpStream, token: &str) -> Result<()> {
        let (r, mut w) = sock.into_split();
        let mut line = String::new();
        let mut r = BufReader::new(r.take(1024 * 1024));
        tokio::time::timeout(Duration::from_secs(10), r.read_line(&mut line)).await??;
        let resp = match serde_json::from_str::<Envelope>(&line) {
            Ok(env) if ct_eq(env.token.as_bytes(), token.as_bytes()) => self.handle(env.req),
            Ok(_) => Response::err("bad token"),
            Err(e) => Response::err(format!("bad request: {e}")),
        };
        let mut out = serde_json::to_vec(&resp)?;
        out.push(b'\n');
        w.write_all(&out).await?;
        Ok(())
    }

    /// Execute one request. Public for in-process clients (the GUI).
    pub fn handle(&self, req: Request) -> Response {
        let r = match req {
            Request::Ping => Ok(Response {
                version: Some(dl_ipc::VERSION.into()),
                ..Response::ok()
            }),
            Request::Add { task } => self.add(task).map(|id| Response {
                id: Some(id),
                ..Response::ok()
            }),
            Request::List => Ok(Response {
                tasks: Some(self.list()),
                ..Response::ok()
            }),
            Request::Pause { id } => self.pause(id).map(|_| Response::ok()),
            Request::Resume { id } => self.resume(id).map(|_| Response::ok()),
            Request::Remove { id, delete_file } => {
                self.remove(id, delete_file).map(|_| Response::ok())
            }
            Request::Clear => {
                let mut g = self.inner.lock().unwrap();
                g.tasks
                    .retain(|_, t| !matches!(t.rec.status, Status::Done | Status::Failed));
                g.dirty = true;
                Ok(Response::ok())
            }
            Request::Config { set } => {
                if let Some(mut s) = set {
                    if let Some(d) = s.default_dir.as_deref().filter(|d| !d.trim().is_empty()) {
                        match check_dir(d) {
                            Ok(p) => s.default_dir = Some(p.to_string_lossy().into_owned()),
                            Err(e) => return Response::err(format!("{e:#}")),
                        }
                    }
                    let mut g = self.inner.lock().unwrap();
                    apply(&mut g.cfg, &s);
                    let path = g.cfg.state_dir.join("settings.json");
                    let saved = settings_of(&g.cfg);
                    drop(g);
                    if let Ok(b) = serde_json::to_vec_pretty(&saved) {
                        let _ = write_private(&path, &b);
                    }
                    self.schedule();
                }
                let s = settings_of(&self.inner.lock().unwrap().cfg);
                Ok(Response {
                    settings: Some(s),
                    ..Response::ok()
                })
            }
            Request::Shutdown => {
                self.shutdown.notify_one();
                Ok(Response::ok())
            }
        };
        let resp = r.unwrap_or_else(Response::err);
        self.persist_if_dirty();
        resp
    }

    pub fn add(&self, spec: NewTask) -> Result<u64> {
        if !(spec.url.starts_with("http://") || spec.url.starts_with("https://")) {
            anyhow::bail!("only http(s) URLs are supported");
        }
        let id = {
            let mut g = self.inner.lock().unwrap();
            // the same URL already waiting or running: return that task
            if let Some(t) = g.tasks.values().find(|t| {
                t.rec.spec.url == spec.url
                    && matches!(
                        t.rec.status,
                        Status::Queued | Status::Running | Status::Paused
                    )
            }) {
                return Ok(t.rec.id);
            }
            let id = g.next_id;
            g.next_id += 1;
            let rec = Record {
                id,
                spec,
                status: Status::Queued,
                file: None,
                total: None,
                downloaded: 0,
                error: None,
                created: now(),
                max_speed: 0,
                active_secs: 0.0,
                moved_bytes: 0,
            };
            g.tasks.insert(id, Task { rec, run: None });
            g.dirty = true;
            id
        };
        self.schedule();
        Ok(id)
    }

    pub fn list(&self) -> Vec<TaskInfo> {
        let g = self.inner.lock().unwrap();
        g.tasks
            .values()
            .map(|t| {
                let r = &t.rec;
                let (downloaded, total, conns, speed, file) = match &t.run {
                    Some(run) => (
                        run.progress.downloaded(),
                        run.progress.total().or(r.total),
                        run.progress.connections(),
                        run.speed as u64,
                        run.progress
                            .file()
                            .map(|p| p.to_string_lossy().into_owned())
                            .or(r.file.clone()),
                    ),
                    None => (r.downloaded, r.total, 0, 0, r.file.clone()),
                };
                TaskInfo {
                    id: r.id,
                    url: r.spec.url.clone(),
                    status: r.status,
                    file,
                    total,
                    downloaded,
                    speed,
                    connections: conns,
                    error: r.error.clone(),
                    created: r.created,
                    kind: r.spec.kind.clone(),
                    avg_speed: r.avg_speed(),
                    // the peak is a smoothed per-second sample; a download
                    // shorter than one sample only has its average
                    max_speed: r.max_speed.max(r.avg_speed()),
                    active_secs: r.active_secs as u64,
                }
            })
            .collect()
    }

    pub fn pause(&self, id: u64) -> Result<()> {
        let mut g = self.inner.lock().unwrap();
        let t = g.tasks.get_mut(&id).context("no such task")?;
        match (&mut t.run, t.rec.status) {
            (Some(run), _) => {
                run.intent = Some(Intent::Pause);
                run.cancel.cancel();
            }
            (None, Status::Queued) => t.rec.status = Status::Paused,
            _ => {}
        }
        g.dirty = true;
        Ok(())
    }

    pub fn resume(&self, id: u64) -> Result<()> {
        {
            let mut g = self.inner.lock().unwrap();
            let t = g.tasks.get_mut(&id).context("no such task")?;
            if t.run.is_none() && matches!(t.rec.status, Status::Paused | Status::Failed) {
                t.rec.status = Status::Queued;
                t.rec.error = None;
                g.dirty = true;
            }
        }
        self.schedule();
        Ok(())
    }

    pub fn remove(&self, id: u64, delete_file: bool) -> Result<()> {
        let mut g = self.inner.lock().unwrap();
        let t = g.tasks.get_mut(&id).context("no such task")?;
        if let Some(run) = &mut t.run {
            run.intent = Some(Intent::Remove { delete_file });
            run.cancel.cancel();
        } else {
            let t = g.tasks.remove(&id).unwrap();
            if delete_file {
                delete_files(&t.rec);
            }
            g.dirty = true;
        }
        Ok(())
    }

    /// Start queued tasks while there is room.
    fn schedule(&self) {
        let mut starts = vec![];
        {
            let mut g = self.inner.lock().unwrap();
            if g.stopping {
                return;
            }
            let active = g.tasks.values().filter(|t| t.run.is_some()).count();
            let room = g.cfg.max_active.saturating_sub(active);
            let ids: Vec<u64> = g
                .tasks
                .values()
                .filter(|t| t.run.is_none() && t.rec.status == Status::Queued)
                .map(|t| t.rec.id)
                .take(room)
                .collect();
            let cfg = g.cfg.clone();
            // files claimed by other unfinished tasks
            let mut taken: std::collections::HashSet<PathBuf> = g
                .tasks
                .values()
                .filter(|t| t.rec.status != Status::Done)
                .filter_map(|t| t.rec.file.as_ref().map(PathBuf::from))
                .collect();
            for id in ids {
                let t = g.tasks.get_mut(&id).unwrap();
                let built = build(&cfg, &t.rec).map(|mut o| {
                    if t.rec.file.is_none() {
                        if let Some(out) = o.output.clone() {
                            let mut p = out.clone();
                            let mut i = 1;
                            while taken.contains(&p) {
                                p = dl_core::filename::unique_path(&numbered(&out, i));
                                i += 1;
                            }
                            taken.insert(p.clone());
                            t.rec.file = Some(p.to_string_lossy().into_owned());
                            o.output = Some(p);
                        }
                    }
                    o
                });
                match built
                    .and_then(|o| Job::new(o, t.rec.spec.kind.as_deref()).map_err(Into::into))
                {
                    Ok(dl) => {
                        t.run = Some(Running {
                            cancel: dl.cancel_handle(),
                            progress: dl.progress(),
                            intent: None,
                            speed: 0.0,
                            last: (t.rec.downloaded, Instant::now()),
                        });
                        t.rec.status = Status::Running;
                        t.rec.error = None;
                        // page parsing can take a while (yt-dlp); it picks its own
                        // unique name, so it does not hold up other tasks
                        let page = t.rec.spec.kind.as_deref() == Some("page");
                        starts.push((id, dl, t.rec.file.is_none() && !page));
                    }
                    Err(e) => {
                        t.rec.status = Status::Failed;
                        t.rec.error = Some(format!("{e:#}"));
                    }
                }
            }
            g.dirty = true;
        }
        self.persist_if_dirty();
        for (id, dl, needs_name) in starts {
            let d = self.clone();
            tokio::spawn(async move { d.run_task(id, dl, needs_name).await });
        }
    }

    async fn run_task(self, id: u64, dl: Job, needs_name: bool) {
        let progress = dl.progress();
        let fut = dl.run();
        tokio::pin!(fut);
        let res = if needs_name {
            // hold the naming lock until this download has claimed its file
            let guard = self.naming.lock().await;
            let early = loop {
                tokio::select! {
                    r = &mut fut => break Some(r),
                    _ = tokio::time::sleep(Duration::from_millis(30)) => {
                        if progress.file().is_some() { break None; }
                    }
                }
            };
            drop(guard);
            match early {
                Some(r) => r,
                None => fut.await,
            }
        } else {
            fut.await
        };
        self.finish(id, res);
        self.schedule();
    }

    fn finish(&self, id: u64, res: dl_core::error::Result<PathBuf>) {
        let mut g = self.inner.lock().unwrap();
        let Some(t) = g.tasks.get_mut(&id) else {
            return;
        };
        let run = t.run.take();
        let intent = run.as_ref().and_then(|r| r.intent);
        if let Some(run) = &run {
            // the stretch since the last tick
            let now_b = run.progress.downloaded();
            if now_b > run.last.0 && t.rec.downloaded <= run.last.0 {
                let dt = run.last.1.elapsed().as_secs_f64().max(0.001);
                let moved = now_b - run.last.0;
                t.rec.moved_bytes += moved;
                t.rec.active_secs += dt;
                if t.rec.max_speed == 0 {
                    t.rec.max_speed = (moved as f64 / dt) as u64;
                }
            }
            t.rec.downloaded = run.progress.downloaded();
            t.rec.total = run.progress.total().or(t.rec.total);
            if let Some(f) = run.progress.file() {
                t.rec.file = Some(f.to_string_lossy().into_owned());
            }
        }
        match res {
            Ok(path) => {
                t.rec.status = Status::Done;
                t.rec.file = Some(path.to_string_lossy().into_owned());
                t.rec.downloaded = t.rec.total.unwrap_or(t.rec.downloaded);
            }
            Err(DlError::Cancelled) => match intent {
                Some(Intent::Remove { delete_file }) => {
                    let t = g.tasks.remove(&id).unwrap();
                    if delete_file {
                        delete_files(&t.rec);
                    }
                }
                Some(Intent::Requeue) => t.rec.status = Status::Queued,
                _ => t.rec.status = Status::Paused,
            },
            Err(e) => {
                t.rec.status = Status::Failed;
                t.rec.error = Some(e.to_string());
            }
        }
        g.dirty = true;
        drop(g);
        self.persist_if_dirty();
    }

    /// Speed estimates and periodic saves.
    async fn tick(self) {
        let mut n = 0u32;
        loop {
            tokio::time::sleep(Duration::from_secs(1)).await;
            n += 1;
            let mut g = self.inner.lock().unwrap();
            let mut named = false;
            for t in g.tasks.values_mut() {
                if let Some(run) = &mut t.run {
                    let now_b = run.progress.downloaded();
                    let dt = run.last.1.elapsed().as_secs_f64().max(0.001);
                    // only while connections are open: during setup a resume
                    // reports what is already on disk in one jump
                    if run.progress.connections() > 0 && now_b >= run.last.0 {
                        let moved = now_b - run.last.0;
                        let inst = moved as f64 / dt;
                        run.speed = if run.speed == 0.0 {
                            inst
                        } else {
                            run.speed * 0.6 + inst * 0.4
                        };
                        t.rec.moved_bytes += moved;
                        t.rec.active_secs += dt;
                        t.rec.max_speed = t.rec.max_speed.max(run.speed as u64);
                    } else {
                        run.speed = 0.0;
                    }
                    run.last = (now_b, Instant::now());
                    t.rec.downloaded = now_b;
                    t.rec.total = run.progress.total().or(t.rec.total);
                    if t.rec.file.is_none() {
                        t.rec.file = run
                            .progress
                            .file()
                            .map(|p| p.to_string_lossy().into_owned());
                        named |= t.rec.file.is_some();
                    }
                }
            }
            if named || n % 5 == 0 {
                g.dirty = true;
            }
            drop(g);
            self.persist_if_dirty();
        }
    }

    /// Pause everything for shutdown; such tasks are queued again next start.
    async fn stop_all(&self) {
        {
            let mut g = self.inner.lock().unwrap();
            g.stopping = true;
            for t in g.tasks.values_mut() {
                if let Some(run) = &mut t.run {
                    run.intent = Some(Intent::Requeue);
                    run.cancel.cancel();
                }
            }
        }
        for _ in 0..100 {
            if self
                .inner
                .lock()
                .unwrap()
                .tasks
                .values()
                .all(|t| t.run.is_none())
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        self.inner.lock().unwrap().dirty = true;
        self.persist_if_dirty();
    }

    fn persist_if_dirty(&self) {
        let mut g = self.inner.lock().unwrap();
        if !g.dirty {
            return;
        }
        g.dirty = false;
        let saved = Saved {
            next_id: g.next_id,
            tasks: g.tasks.values().map(|t| t.rec.clone()).collect(),
        };
        let path = g.cfg.state_dir.join("queue.json");
        drop(g);
        if let Ok(data) = serde_json::to_vec_pretty(&saved) {
            if let Err(e) = write_private(&path, &data) {
                tracing::warn!("saving queue: {e}");
            }
        }
    }
}

fn apply(cfg: &mut Config, s: &Settings) {
    if let Some(m) = s.max_active {
        cfg.max_active = m.clamp(1, 16);
    }
    if let Some(c) = s.connections {
        cfg.default_connections = c.clamp(1, 32);
    }
    if let Some(d) = s.default_dir.as_deref().filter(|d| !d.is_empty()) {
        cfg.default_dir = PathBuf::from(d);
    }
}

fn settings_of(cfg: &Config) -> Settings {
    Settings {
        max_active: Some(cfg.max_active),
        default_dir: Some(cfg.default_dir.to_string_lossy().into_owned()),
        connections: Some(cfg.default_connections),
    }
}

fn build(cfg: &Config, rec: &Record) -> Result<DownloadOptions> {
    let s = &rec.spec;
    let mut o = DownloadOptions::new(s.url.clone());
    o.dir = s
        .dir
        .clone()
        .map(PathBuf::from)
        .unwrap_or_else(|| cfg.default_dir.clone());
    std::fs::create_dir_all(&o.dir).with_context(|| format!("creating {}", o.dir.display()))?;
    if let Some(f) = &rec.file {
        // known file from an earlier run: resume exactly that one
        o.output = Some(PathBuf::from(f));
    } else if let Some(name) = s.filename.as_deref().filter(|n| !n.is_empty()) {
        // Every name a client supplies (extension, GUI, `dl add -o`) is
        // made safe here, the one place they all pass: no path parts,
        // no characters Windows refuses, and short enough that the
        // engine's ".dlstate.tmp" / ".parts" suffixes still fit (a long
        // page title used to fail with "os error 123" on Windows).
        let name = dl_core::filename::sanitize(name);
        let name = dl_core::filename::fit_to_dir(&o.dir, &name);
        anyhow::ensure!(!name.is_empty(), "bad file name");
        o.output = Some(dl_core::filename::unique_path(&o.dir.join(name)));
    }
    o.connections = s
        .connections
        .unwrap_or(cfg.default_connections)
        .clamp(1, 32);
    o.headers = s.headers.clone();
    if let Some(ua) = s.user_agent.clone().filter(|u| !u.is_empty()) {
        o.user_agent = ua;
    }
    o.system_proxy = cfg.system_proxy;
    o.resume_existing = false;
    if let Some(f) = cfg.tweak {
        f(&mut o);
    }
    Ok(o)
}

fn numbered(path: &Path, i: u32) -> PathBuf {
    let stem = path
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let ext = path
        .extension()
        .map(|e| format!(".{}", e.to_string_lossy()))
        .unwrap_or_default();
    path.with_file_name(format!("{stem} ({i}){ext}"))
}

fn delete_files(rec: &Record) {
    if let Some(f) = &rec.file {
        let p = PathBuf::from(f);
        let (part, state) = dl_core::state::side_paths(&p);
        let _ = std::fs::remove_file(part);
        let _ = std::fs::remove_file(state);
        // "--delete" removes the download itself too, finished or not
        let _ = std::fs::remove_file(&p);
        let _ = std::fs::remove_dir_all(dl_core::stream::parts_dir(&p));
    }
}

fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// Write via temp + rename; on Unix the file is readable by the owner only.
fn write_private(path: &Path, data: &[u8]) -> std::io::Result<()> {
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = PathBuf::from(tmp);
    {
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        use std::io::Write;
        let mut f = opts.open(&tmp)?;
        f.write_all(data)?;
        f.sync_all()?;
    }
    std::fs::rename(tmp, path)
}

/// Entry point used by `dl daemon`.
pub async fn run(cfg: Config) -> Result<()> {
    if dl_ipc::ping(&cfg.state_dir) {
        anyhow::bail!("a dl daemon is already running");
    }
    Daemon::load(cfg)?.serve().await
}
