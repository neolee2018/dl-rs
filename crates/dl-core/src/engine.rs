//! The download engine: probe, plan, workers, persistence, finish.

use crate::config::DownloadOptions;
use crate::error::{DlError, Result};
use crate::fileio::{preallocate, read_exact_at, write_all_at};
use crate::filename;
use crate::probe::{self, apply_headers, check_throttle, parse_content_range, ProbeResult};
use crate::ratelimit::RateLimiter;
use crate::segments::{Plan, WorkerId};
use crate::state::{side_paths, SavedState, HEAD_SAMPLE, STATE_VERSION};

use futures_util::StreamExt;
use reqwest::{header, Client, Response, StatusCode};
use sha2::Digest;
use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering::*};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::AsyncWriteExt;
use tokio::sync::Notify;
use tokio::task::JoinSet;
use tracing::{debug, info, warn};

/// Bytes buffered per connection before a positional write.
const FLUSH_BYTES: usize = 256 * 1024;
const SLOW_CHECK: Duration = Duration::from_secs(5);
const GROW_CHECK: Duration = Duration::from_secs(30);

// ---------------------------------------------------------------- handles

#[derive(Clone, Default)]
pub struct CancelHandle {
    flag: Arc<AtomicBool>,
    notify: Arc<Notify>,
}

impl CancelHandle {
    pub fn cancel(&self) {
        self.flag.store(true, SeqCst);
        self.notify.notify_waiters();
    }
    pub fn is_cancelled(&self) -> bool {
        self.flag.load(SeqCst)
    }
    pub(crate) async fn cancelled(&self) {
        loop {
            let n = self.notify.notified();
            if self.is_cancelled() {
                return;
            }
            n.await;
        }
    }
}

/// Live numbers for a progress bar; poll it from the UI.
#[derive(Default)]
pub struct Progress {
    pub(crate) total: AtomicU64,      // u64::MAX = unknown
    pub(crate) downloaded: AtomicU64, // bytes on disk
    pub(crate) connections: AtomicUsize,
    pub(crate) resumable: AtomicBool,
    pub(crate) file: Mutex<Option<PathBuf>>,
}

impl Progress {
    pub fn total(&self) -> Option<u64> {
        match self.total.load(Relaxed) {
            u64::MAX => None,
            t => Some(t),
        }
    }
    pub fn downloaded(&self) -> u64 {
        self.downloaded.load(Relaxed)
    }
    pub fn connections(&self) -> usize {
        self.connections.load(Relaxed)
    }
    pub fn resumable(&self) -> bool {
        self.resumable.load(Relaxed)
    }
    pub fn file(&self) -> Option<PathBuf> {
        self.file.lock().unwrap().clone()
    }
}

// ---------------------------------------------------------------- downloader

pub struct Downloader {
    opts: DownloadOptions,
    client: Client,
    cancel: CancelHandle,
    progress: Arc<Progress>,
}

impl Downloader {
    pub fn new(opts: DownloadOptions) -> Result<Self> {
        let client = build_client(&opts)?;
        let progress = Arc::new(Progress::default());
        progress.total.store(u64::MAX, Relaxed);
        Ok(Self {
            opts,
            client,
            cancel: CancelHandle::default(),
            progress,
        })
    }
}

pub(crate) fn build_client(opts: &DownloadOptions) -> Result<Client> {
    {
        let mut b = Client::builder()
            .http1_only() // separate TCP connections are what make segmenting fast
            .connect_timeout(opts.connect_timeout)
            .redirect(reqwest::redirect::Policy::limited(10))
            .user_agent(opts.user_agent.clone())
            .pool_max_idle_per_host(opts.connections.max(1))
            .tcp_nodelay(true);
        if let Some(p) = &opts.proxy {
            b = b.proxy(reqwest::Proxy::all(p)?);
        } else if !opts.system_proxy {
            b = b.no_proxy();
        }
        Ok(b.build()?)
    }
}

impl Downloader {
    pub fn cancel_handle(&self) -> CancelHandle {
        self.cancel.clone()
    }

    pub fn progress(&self) -> Arc<Progress> {
        self.progress.clone()
    }

    /// Download to completion. Returns the final path.
    pub async fn run(&self) -> Result<PathBuf> {
        let probe = self.probe_with_retry().await?;
        let target = self.resolve_target(&probe)?;
        *self.progress.file.lock().unwrap() = Some(target.final_path.clone());
        self.progress
            .total
            .store(probe.total.unwrap_or(u64::MAX), Relaxed);
        self.progress.resumable.store(probe.ranges, Relaxed);

        if let Some(dir) = target.final_path.parent() {
            if !dir.as_os_str().is_empty() {
                std::fs::create_dir_all(dir)?;
            }
        }

        match (probe.ranges, probe.total) {
            (_, Some(0)) => {
                File::create(&target.part)?;
            }
            (true, Some(total)) => self.run_segmented(probe, &target, total).await?,
            _ => self.run_single(probe, &target).await?,
        }
        self.finish(&target).await
    }

    async fn probe_with_retry(&self) -> Result<ProbeResult> {
        let mut attempt = 0u32;
        loop {
            match probe::probe(&self.client, &self.opts.url, &self.opts.headers).await {
                Ok(p) => return Ok(p),
                Err(e) if e.is_fatal() || attempt >= self.opts.max_retries => return Err(e),
                Err(e) => {
                    attempt += 1;
                    let wait = match &e {
                        DlError::Throttled {
                            retry_after: Some(d),
                            ..
                        } => *d,
                        _ => backoff_with(self.opts.retry_base, attempt),
                    };
                    warn!("probe failed ({e}); retry {attempt} in {wait:?}");
                    self.sleep_or_cancel(wait).await?;
                }
            }
        }
    }

    async fn sleep_or_cancel(&self, d: Duration) -> Result<()> {
        tokio::select! {
            _ = tokio::time::sleep(d) => Ok(()),
            _ = self.cancel.cancelled() => Err(DlError::Cancelled),
        }
    }

    // ------------------------------------------------------------ naming

    fn resolve_target(&self, p: &ProbeResult) -> Result<Target> {
        let explicit = self.opts.output.clone();
        let candidate = explicit.clone().unwrap_or_else(|| {
            let orig = url::Url::parse(&self.opts.url).ok();
            let name = p
                .disposition_name
                .clone()
                .or_else(|| filename::from_url(&p.final_url))
                .or_else(|| orig.as_ref().and_then(filename::from_url))
                .unwrap_or_else(|| "download.bin".into());
            let name = filename::fit_to_dir(&self.opts.dir, &name);
            self.opts.dir.join(name)
        });

        // say "file name too long" instead of Windows' bare os error 123
        filename::check_path(&candidate).map_err(|e| DlError::Other(anyhow::anyhow!(e)))?;
        // an unfinished download of the same name wins: resume it
        let (part, state) = side_paths(&candidate);
        if (state.exists() && self.opts.resume_existing) || explicit.is_some() {
            return Ok(Target {
                final_path: candidate,
                part,
                state,
            });
        }
        let final_path = filename::unique_path(&candidate);
        let (part, state) = side_paths(&final_path);
        Ok(Target {
            final_path,
            part,
            state,
        })
    }

    // ------------------------------------------------------------ single stream

    /// No range support (or unknown size): one connection, restart from 0
    /// on failure.
    async fn run_single(&self, probe: ProbeResult, t: &Target) -> Result<()> {
        let _ = std::fs::remove_file(&t.state);
        let limiter = self.opts.rate_limit.map(RateLimiter::new);
        let mut resp = probe.response;
        let mut attempt = 0u32;
        loop {
            let r = match resp.take() {
                Some(r) => Ok(r),
                None => {
                    let rb = self
                        .client
                        .get(probe.final_url.clone())
                        .header(header::ACCEPT_ENCODING, "identity");
                    apply_headers(rb, &self.opts.headers)
                        .send()
                        .await
                        .map_err(DlError::from)
                }
            };
            let res = match r {
                Ok(r) => {
                    self.stream_single(r, t, probe.total, limiter.as_ref())
                        .await
                }
                Err(e) => Err(e),
            };
            match res {
                Ok(()) => return Ok(()),
                Err(e) if e.is_fatal() || attempt >= self.opts.max_retries => return Err(e),
                Err(e) => {
                    attempt += 1;
                    warn!("single-stream download failed ({e}); restarting ({attempt})");
                    self.progress.downloaded.store(0, Relaxed);
                    self.sleep_or_cancel(backoff_with(self.opts.retry_base, attempt))
                        .await?;
                }
            }
        }
    }

    async fn stream_single(
        &self,
        resp: Response,
        t: &Target,
        total: Option<u64>,
        limiter: Option<&RateLimiter>,
    ) -> Result<()> {
        check_throttle(&resp)?;
        if !resp.status().is_success() {
            return Err(DlError::Status(resp.status().as_u16()));
        }
        self.progress.connections.store(1, Relaxed);
        let mut f = tokio::io::BufWriter::with_capacity(
            FLUSH_BYTES,
            tokio::fs::File::create(&t.part).await?,
        );
        let mut stream = resp.bytes_stream();
        let mut got = 0u64;
        let res: Result<()> = async {
            loop {
                if self.cancel.is_cancelled() {
                    return Err(DlError::Cancelled);
                }
                let next = tokio::time::timeout(self.opts.read_timeout, stream.next())
                    .await
                    .map_err(|_| DlError::ReadTimeout(self.opts.read_timeout))?;
                match next {
                    None => break,
                    Some(chunk) => {
                        let chunk = chunk?;
                        if let Some(l) = limiter {
                            l.acquire(chunk.len()).await;
                        }
                        f.write_all(&chunk).await?;
                        got += chunk.len() as u64;
                        self.progress.downloaded.store(got, Relaxed);
                    }
                }
            }
            f.flush().await?;
            f.get_ref().sync_all().await?;
            if let Some(total) = total {
                if got != total {
                    return Err(DlError::Other(anyhow::anyhow!(
                        "connection closed at {got}/{total} bytes"
                    )));
                }
            }
            Ok(())
        }
        .await;
        self.progress.connections.store(0, Relaxed);
        res
    }

    // ------------------------------------------------------------ segmented

    /// For servers without validators: fetch the first bytes again and
    /// compare with the hash saved at download time.
    async fn head_matches(&self, probe: &ProbeResult, s: &SavedState) -> bool {
        let Some(want) = &s.head_sha else {
            info!("no validator and no saved sample; starting over");
            return false;
        };
        let mut rb = self
            .client
            .get(probe.final_url.clone())
            .header(header::RANGE, format!("bytes=0-{}", HEAD_SAMPLE - 1))
            .header(header::ACCEPT_ENCODING, "identity");
        rb = apply_headers(rb, &self.opts.headers);
        let got = async {
            let r = rb.send().await.ok()?;
            if r.status() != StatusCode::PARTIAL_CONTENT {
                return None;
            }
            let b = r.bytes().await.ok()?;
            (b.len() as u64 == HEAD_SAMPLE).then(|| hex::encode(sha2::Sha256::digest(&b)))
        }
        .await;
        let ok = got.as_deref() == Some(want.as_str());
        if !ok {
            warn!("remote file start differs from the saved download; starting over");
        }
        ok
    }

    async fn run_segmented(&self, probe: ProbeResult, t: &Target, total: u64) -> Result<()> {
        let validator = probe
            .etag
            .clone()
            .filter(|e| !e.starts_with("W/"))
            .or_else(|| probe.last_modified.clone());

        // resume if the side-car matches what the server says now
        let saved = SavedState::load(&t.state).filter(|s| {
            let part_ok = std::fs::metadata(&t.part)
                .map(|m| m.len() == total)
                .unwrap_or(false);
            // a validator that appeared or vanished counts as a change
            let same = |a: &Option<String>, b: &Option<String>| a == b;
            part_ok
                && s.total == total
                && same(&s.etag, &probe.etag)
                && same(&s.last_modified, &probe.last_modified)
        });

        // without ETag/Last-Modified, compare a hash of the first bytes
        let saved = match saved {
            Some(s) if s.etag.is_none() && s.last_modified.is_none() => {
                if self.head_matches(&probe, &s).await {
                    Some(s)
                } else {
                    None
                }
            }
            other => other,
        };

        let saved_head = saved.as_ref().and_then(|s| s.head_sha.clone());
        let (file, plan, first_resp) = match saved {
            Some(s) => {
                info!(
                    "resuming: {} of {} bytes already on disk",
                    s.downloaded(),
                    total
                );
                let file = OpenOptions::new().read(true).write(true).open(&t.part)?;
                (
                    file,
                    Plan::from_saved(total, self.opts.min_split, &s.segments),
                    None,
                )
            }
            None => {
                if t.state.exists() {
                    warn!("saved progress does not match the server file; starting over");
                }
                let file = OpenOptions::new()
                    .read(true)
                    .write(true)
                    .create(true)
                    .truncate(true)
                    .open(&t.part)?;
                preallocate(&file, total)?;
                (
                    file,
                    Plan::fresh(total, self.opts.min_split, 0),
                    probe.response,
                )
            }
        };
        self.progress
            .downloaded
            .store(plan.written_total(), Relaxed);

        let sh = Arc::new(Shared {
            plan: Mutex::new(plan),
            file: Arc::new(file),
            client: self.client.clone(),
            url: probe.final_url.to_string(),
            validator,
            limiter: self.opts.rate_limit.map(RateLimiter::new),
            cancel: self.cancel.clone(),
            target: AtomicUsize::new(self.opts.connections.max(1)),
            active: AtomicUsize::new(0),
            progress: self.progress.clone(),
            stats: Mutex::new(HashMap::new()),
            head_sha: Arc::new(Mutex::new(saved_head)),
            opts: self.opts.clone(),
        });
        let state_meta = SavedState {
            v: STATE_VERSION,
            url: self.opts.url.clone(),
            final_url: probe.final_url.to_string(),
            total,
            etag: probe.etag.clone(),
            last_modified: probe.last_modified.clone(),
            segments: vec![],
            head_sha: None,
        };
        // write a state file right away so even an early crash can resume
        save_state(&sh, &state_meta, &t.state).await?;

        let result = coordinate(&sh, first_resp, &state_meta, &t.state).await;

        // whatever happened, persist the latest progress
        save_state(&sh, &state_meta, &t.state).await?;
        result?;
        let complete = sh.plan.lock().unwrap().is_complete();
        if !complete {
            return Err(DlError::Other(anyhow::anyhow!(
                "workers stopped before the file was complete"
            )));
        }
        Ok(())
    }

    // ------------------------------------------------------------ finish

    async fn finish(&self, t: &Target) -> Result<PathBuf> {
        let part = t.part.clone();
        let expected_total = self.progress.total();
        let expected_hash = self.opts.sha256.clone();
        tokio::task::spawn_blocking(move || -> Result<()> {
            let len = std::fs::metadata(&part)?.len();
            if let Some(t) = expected_total {
                if len != t {
                    return Err(DlError::SizeMismatch {
                        expected: t,
                        actual: len,
                    });
                }
            }
            if let Some(exp) = expected_hash {
                let actual = sha256_file(&part)?;
                if !actual.eq_ignore_ascii_case(exp.trim()) {
                    return Err(DlError::HashMismatch {
                        expected: exp,
                        actual,
                    });
                }
            }
            Ok(())
        })
        .await
        .map_err(|e| DlError::Other(e.into()))??;

        if t.final_path.exists() {
            std::fs::remove_file(&t.final_path)?;
        }
        std::fs::rename(&t.part, &t.final_path)?;
        let _ = std::fs::remove_file(&t.state);
        Ok(t.final_path.clone())
    }
}

struct Target {
    final_path: PathBuf,
    part: PathBuf,
    state: PathBuf,
}

pub fn sha256_file(path: &Path) -> std::io::Result<String> {
    use sha2::{Digest, Sha256};
    use std::io::Read;
    let mut f = File::open(path)?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(hex::encode(h.finalize()))
}

fn backoff_with(base: Duration, attempt: u32) -> Duration {
    (base * (1u32 << attempt.saturating_sub(1).min(6))).min(Duration::from_secs(60))
}

// ---------------------------------------------------------------- shared state

struct Shared {
    plan: Mutex<Plan>,
    file: Arc<File>,
    client: Client,
    url: String,
    validator: Option<String>,
    limiter: Option<RateLimiter>,
    cancel: CancelHandle,
    /// Desired number of connections (lowered on 429/503).
    target: AtomicUsize,
    active: AtomicUsize,
    progress: Arc<Progress>,
    stats: Mutex<HashMap<WorkerId, Arc<WorkerStat>>>,
    /// cached hash of the first bytes (servers without validators)
    head_sha: Arc<Mutex<Option<String>>>,
    opts: DownloadOptions,
}

struct WorkerStat {
    started: Instant,
    window: AtomicU64,
    total: AtomicU64,
    slow_ticks: AtomicU32,
    restart: AtomicBool,
}

async fn save_state(sh: &Arc<Shared>, meta: &SavedState, path: &Path) -> Result<()> {
    // order matters: snapshot first, then fsync data, then write state
    let mut st = meta.clone();
    st.segments = sh.plan.lock().unwrap().snapshot();
    let file = sh.file.clone();
    let path = path.to_path_buf();
    let need_head = st.etag.is_none() && st.last_modified.is_none() && st.total >= HEAD_SAMPLE;
    let head_done = st.segments.iter().any(|s| s[0] == 0 && s[2] >= HEAD_SAMPLE);
    let cached = sh.head_sha.lock().unwrap().clone();
    let head_cache = sh.head_sha.clone();
    tokio::task::spawn_blocking(move || -> std::io::Result<()> {
        file.sync_data()?;
        if need_head && head_done {
            st.head_sha = match cached {
                Some(h) => Some(h),
                None => {
                    let mut buf = vec![0u8; HEAD_SAMPLE as usize];
                    read_exact_at(&file, &mut buf, 0)?;
                    let h = hex::encode(sha2::Sha256::digest(&buf));
                    *head_cache.lock().unwrap() = Some(h.clone());
                    Some(h)
                }
            };
        }
        st.save_atomic(&path)
    })
    .await
    .map_err(|e| DlError::Other(e.into()))??;
    Ok(())
}

// ---------------------------------------------------------------- coordinator

async fn coordinate(
    sh: &Arc<Shared>,
    first: Option<Response>,
    meta: &SavedState,
    state_path: &Path,
) -> Result<()> {
    let max = sh.opts.connections.max(1);
    let mut set: JoinSet<Result<()>> = JoinSet::new();
    let mut next_id: WorkerId = 0;

    let spawn = |set: &mut JoinSet<Result<()>>, next_id: &mut WorkerId, resp: Option<Response>| {
        let id = *next_id;
        *next_id += 1;
        let stat = Arc::new(WorkerStat {
            started: Instant::now(),
            window: AtomicU64::new(0),
            total: AtomicU64::new(0),
            slow_ticks: AtomicU32::new(0),
            restart: AtomicBool::new(false),
        });
        sh.stats.lock().unwrap().insert(id, stat.clone());
        sh.active.fetch_add(1, SeqCst);
        sh.progress
            .connections
            .store(sh.active.load(SeqCst), Relaxed);
        let sh2 = sh.clone();
        set.spawn(async move {
            let r = worker(sh2.clone(), id, stat, resp).await;
            sh2.stats.lock().unwrap().remove(&id);
            r
        });
    };

    // worker 0 keeps the probe connection; it already owns segment 0
    if first.is_some() {
        spawn(&mut set, &mut next_id, first);
    } else {
        next_id = 1; // resumed: nobody owns anything yet
    }
    while sh.active.load(SeqCst) < max && sh.plan.lock().unwrap().has_work() {
        spawn(&mut set, &mut next_id, None);
    }

    let mut save_tick = tokio::time::interval(sh.opts.save_interval);
    let mut slow_tick = tokio::time::interval(SLOW_CHECK);
    let mut grow_tick = tokio::time::interval(GROW_CHECK);
    save_tick.tick().await;
    slow_tick.tick().await;
    grow_tick.tick().await;

    let mut first_err: Option<DlError> = None;
    let mut worker_failures = 0u32;
    loop {
        tokio::select! {
            joined = set.join_next() => {
                let Some(joined) = joined else {
                    // nobody left: finished, or work remains (e.g. target was lowered)
                    let has_work = sh.plan.lock().unwrap().has_work();
                    if has_work && !sh.cancel.is_cancelled() {
                        spawn(&mut set, &mut next_id, None);
                        continue;
                    }
                    break;
                };
                sh.progress.connections.store(sh.active.load(SeqCst), Relaxed);
                match joined {
                    Ok(Ok(())) => {}
                    // one connection gave up but others are still working:
                    // its range is back in the pool for them to take over
                    Ok(Err(DlError::TooManyFailures(msg)))
                        if sh.active.load(SeqCst) > 0 && worker_failures < 2 * max as u32 =>
                    {
                        worker_failures += 1;
                        warn!("a connection gave up ({msg}); others continue");
                        continue;
                    }
                    Ok(Err(e)) => { first_err = Some(e); break; }
                    Err(join_err) => { first_err = Some(DlError::Other(join_err.into())); break; }
                }
                let target = sh.target.load(SeqCst);
                while sh.active.load(SeqCst) < target && sh.plan.lock().unwrap().has_work() {
                    spawn(&mut set, &mut next_id, None);
                }
            }
            _ = save_tick.tick() => {
                if let Err(e) = save_state(sh, meta, state_path).await {
                    first_err = Some(e);
                    break;
                }
            }
            _ = slow_tick.tick() => detect_slow(sh),
            _ = grow_tick.tick() => {
                // recover concurrency slowly after throttling
                let t = sh.target.load(SeqCst);
                if t < max {
                    sh.target.store(t + 1, SeqCst);
                    if sh.active.load(SeqCst) < t + 1 && sh.plan.lock().unwrap().has_work() {
                        spawn(&mut set, &mut next_id, None);
                    }
                }
            }
            _ = sh.cancel.cancelled() => {
                first_err = Some(DlError::Cancelled);
                break;
            }
        }
    }

    if first_err.is_some() {
        sh.cancel.flag.store(true, SeqCst); // stop the others promptly
        set.abort_all();
    }
    while set.join_next().await.is_some() {}
    sh.progress.connections.store(0, Relaxed);
    match first_err {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

/// Mark connections far below the average for a reconnect (IDM keeps
/// re-trying slow connections too; a new TCP connection often lands on a
/// faster path or a different CDN node).
fn detect_slow(sh: &Arc<Shared>) {
    let stats: Vec<Arc<WorkerStat>> = sh.stats.lock().unwrap().values().cloned().collect();
    let samples: Vec<(Arc<WorkerStat>, u64)> = stats
        .into_iter()
        .map(|s| {
            let b = s.window.swap(0, Relaxed);
            (s, b)
        })
        .filter(|(s, _)| s.started.elapsed() > SLOW_CHECK * 2)
        .collect();
    if samples.len() < 3 {
        return;
    }
    let avg = samples.iter().map(|(_, b)| *b).sum::<u64>() as f64 / samples.len() as f64;
    for (s, b) in samples {
        if (b as f64) < avg * sh.opts.slow_ratio {
            if s.slow_ticks.fetch_add(1, Relaxed) + 1 >= 2 {
                s.slow_ticks.store(0, Relaxed);
                s.restart.store(true, Relaxed);
                debug!("restarting a slow connection ({b} B vs avg {avg:.0} B)");
            }
        } else {
            s.slow_ticks.store(0, Relaxed);
        }
    }
}

// ---------------------------------------------------------------- worker

struct ActiveGuard<'a> {
    sh: &'a Shared,
    armed: bool,
}
impl Drop for ActiveGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            self.sh.active.fetch_sub(1, SeqCst);
        }
    }
}

#[allow(deprecated)] // `fetch_update` -> `try_update` is too new for our MSRV
async fn worker(
    sh: Arc<Shared>,
    id: WorkerId,
    stat: Arc<WorkerStat>,
    mut initial: Option<Response>,
) -> Result<()> {
    let mut guard = ActiveGuard {
        sh: &sh,
        armed: true,
    };
    let mut failures = 0u32;
    loop {
        if sh.cancel.is_cancelled() {
            return Err(DlError::Cancelled);
        }
        // over the target after throttling: leave quietly
        if initial.is_none()
            && sh
                .active
                .fetch_update(SeqCst, SeqCst, |a| {
                    (a > sh.target.load(SeqCst)).then(|| a - 1)
                })
                .is_ok()
        {
            guard.armed = false;
            return Ok(());
        }

        let work = {
            let mut p = sh.plan.lock().unwrap();
            p.owned_by(id).or_else(|| p.take_work(id))
        };
        let Some(work) = work else { return Ok(()) };
        debug!(
            "worker {id}: segment {} bytes {}..{}",
            work.idx, work.from, work.to
        );

        let before = stat.total.load(Relaxed);
        let mut cur = work.idx;
        let res = match initial.take() {
            Some(resp) => stream_segment(&sh, id, &stat, &mut cur, resp).await,
            None => fetch_segment(&sh, id, &stat, &mut cur, work.from).await,
        };
        sh.plan.lock().unwrap().release(cur, id);
        // only consecutive failures *without progress* count toward the limit
        if stat.total.load(Relaxed) > before {
            failures = 0;
        }

        match res {
            Ok(()) => failures = 0,
            Err(e) if e.is_fatal() => return Err(e),
            Err(DlError::Throttled {
                status,
                retry_after,
            }) => {
                // The server limits connections per client. While others are
                // still working, this connection simply leaves: the target
                // shrinks to what the server tolerates and its range goes
                // back to the pool for the healthy connections.
                if let Ok(prev) = sh
                    .active
                    .fetch_update(SeqCst, SeqCst, |a| (a > 1).then(|| a - 1))
                {
                    guard.armed = false;
                    let now = prev - 1;
                    if sh.target.fetch_min(now, SeqCst) > now {
                        info!("HTTP {status}: server limits connections, using {now}");
                    }
                    return Ok(());
                }
                // last connection standing: wait as told, then retry
                failures += 1;
                if failures > sh.opts.max_retries {
                    return Err(DlError::TooManyFailures(format!("HTTP {status}")));
                }
                sleep_cancel(
                    &sh,
                    retry_after.unwrap_or(backoff_with(sh.opts.retry_base, failures)),
                )
                .await?;
            }
            Err(e) => {
                failures += 1;
                if failures > sh.opts.max_retries {
                    return Err(DlError::TooManyFailures(e.to_string()));
                }
                debug!("worker {id}: {e}; retry {failures}");
                sleep_cancel(&sh, backoff_with(sh.opts.retry_base, failures)).await?;
            }
        }
    }
}

async fn sleep_cancel(sh: &Shared, d: Duration) -> Result<()> {
    tokio::select! {
        _ = tokio::time::sleep(d) => Ok(()),
        _ = sh.cancel.cancelled() => Err(DlError::Cancelled),
    }
}

async fn fetch_segment(
    sh: &Shared,
    id: WorkerId,
    stat: &WorkerStat,
    cur: &mut usize,
    from: u64,
) -> Result<()> {
    // Open-ended range on purpose: when this segment is done the same
    // connection can roll straight into an idle neighbour, which saves a
    // request (servers often rate-limit new requests, not bytes).
    let mut rb = sh
        .client
        .get(&sh.url)
        .header(header::RANGE, format!("bytes={from}-"))
        .header(header::ACCEPT_ENCODING, "identity");
    if let Some(v) = &sh.validator {
        rb = rb.header(header::IF_RANGE, v.as_str());
    }
    let resp = apply_headers(rb, &sh.opts.headers).send().await?;
    check_throttle(&resp)?;
    match resp.status() {
        StatusCode::PARTIAL_CONTENT => {
            let cr = probe::header_str(resp.headers(), header::CONTENT_RANGE).unwrap_or_default();
            match parse_content_range(&cr) {
                Some((start, _, _)) if start == from => {}
                _ => return Err(DlError::BadContentRange(cr)),
            }
        }
        StatusCode::OK => {
            // 200 to a ranged request: with If-Range this means the file changed
            return Err(if sh.validator.is_some() {
                DlError::FileChanged
            } else {
                DlError::RangeIgnored
            });
        }
        s => return Err(DlError::Status(s.as_u16())),
    }
    stream_segment(sh, id, stat, cur, resp).await
}

/// Pump a response into the file at the segment's cursor until there is
/// no more work for this connection, it is replaced, or an error occurs.
async fn stream_segment(
    sh: &Shared,
    id: WorkerId,
    stat: &WorkerStat,
    cur: &mut usize,
    resp: Response,
) -> Result<()> {
    let mut stream = resp.bytes_stream();
    let mut buf: Vec<u8> = Vec::with_capacity(FLUSH_BYTES * 2);

    loop {
        if sh.cancel.is_cancelled() {
            flush(sh, id, stat, cur, &mut buf).await?;
            return Err(DlError::Cancelled);
        }
        if stat.restart.swap(false, Relaxed) {
            flush(sh, id, stat, cur, &mut buf).await?;
            return Ok(()); // released by the caller, picked up on a fresh connection
        }
        let next = tokio::time::timeout(sh.opts.read_timeout, stream.next()).await;
        let next = match next {
            Ok(n) => n,
            Err(_) => {
                flush(sh, id, stat, cur, &mut buf).await?;
                return Err(DlError::ReadTimeout(sh.opts.read_timeout));
            }
        };
        match next {
            None => {
                flush(sh, id, stat, cur, &mut buf).await?;
                return if sh.plan.lock().unwrap().segment_done(*cur) {
                    Ok(())
                } else {
                    Err(DlError::Other(anyhow::anyhow!("connection closed early")))
                };
            }
            Some(Err(e)) => {
                flush(sh, id, stat, cur, &mut buf).await?;
                return Err(e.into());
            }
            Some(Ok(chunk)) => {
                if let Some(l) = &sh.limiter {
                    l.acquire(chunk.len()).await;
                }
                buf.extend_from_slice(&chunk);
                if buf.len() >= FLUSH_BYTES && !flush(sh, id, stat, cur, &mut buf).await? {
                    return Ok(()); // nothing left for this connection
                }
            }
        }
    }
}

/// Reserve -> write -> commit, rolling into the next idle segment when the
/// current one fills up. Returns `false` when this connection has no more
/// room to write into, so the caller should stop reading.
async fn flush(
    sh: &Shared,
    id: WorkerId,
    stat: &WorkerStat,
    cur: &mut usize,
    buf: &mut Vec<u8>,
) -> Result<bool> {
    let total = buf.len();
    let mut consumed = 0usize;
    while consumed < total {
        let (off, allowed) = sh
            .plan
            .lock()
            .unwrap()
            .reserve(*cur, id, (total - consumed) as u64);
        if allowed > 0 {
            let data = std::mem::take(buf);
            let file = sh.file.clone();
            let (a, b) = (consumed, consumed + allowed as usize);
            *buf = tokio::task::spawn_blocking(move || {
                write_all_at(&file, &data[a..b], off).map(|_| data)
            })
            .await
            .map_err(|e| DlError::Other(e.into()))??;
            sh.plan.lock().unwrap().commit(*cur, off + allowed);
            sh.progress.downloaded.fetch_add(allowed, Relaxed);
            stat.window.fetch_add(allowed, Relaxed);
            stat.total.fetch_add(allowed, Relaxed);
            consumed = b;
        }
        if consumed < total {
            // current segment is full: continue into the neighbour if idle
            let next = sh.plan.lock().unwrap().continue_into_next(*cur, id);
            match next {
                Some(j) => *cur = j,
                None => {
                    buf.clear();
                    return Ok(false);
                }
            }
        }
    }
    buf.clear();
    let mut p = sh.plan.lock().unwrap();
    if p.segment_done(*cur) {
        match p.continue_into_next(*cur, id) {
            Some(j) => *cur = j,
            None => return Ok(false),
        }
    }
    Ok(true)
}
