//! Local control protocol between dl clients (CLI, native host, GUI) and the
//! dl daemon.
//!
//! Transport: TCP on 127.0.0.1, one JSON request line and one JSON response
//! line per connection. The daemon writes its port and a random token to
//! `daemon.json` in the state directory, which only the current user can
//! read; every request carries that token.

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::io::{BufRead, BufReader, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// A download to add to the queue.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct NewTask {
    pub url: String,
    /// Extra request headers (Cookie, Referer, Authorization ...)
    #[serde(default)]
    pub headers: Vec<(String, String)>,
    #[serde(default)]
    pub user_agent: Option<String>,
    /// Target directory; the daemon's default when absent.
    #[serde(default)]
    pub dir: Option<String>,
    /// Bare file name; resolved from the server when absent.
    #[serde(default)]
    pub filename: Option<String>,
    #[serde(default)]
    pub connections: Option<usize>,
    /// "auto" (default), "file", "hls", "dash" or "page" (parse a web page)
    #[serde(default)]
    pub kind: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    Queued,
    Running,
    Paused,
    Done,
    Failed,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct TaskInfo {
    pub id: u64,
    pub url: String,
    pub status: Status,
    pub file: Option<String>,
    pub total: Option<u64>,
    pub downloaded: u64,
    /// bytes per second, averaged over the last few seconds
    pub speed: u64,
    pub connections: usize,
    pub error: Option<String>,
    /// unix seconds
    pub created: u64,
    #[serde(default)]
    pub kind: Option<String>,
    /// bytes per second while actually transferring (resumed bytes excluded)
    #[serde(default)]
    pub avg_speed: u64,
    /// highest speed seen, bytes per second
    #[serde(default)]
    pub max_speed: u64,
    /// seconds spent transferring
    #[serde(default)]
    pub active_secs: u64,
}

/// Daemon settings that clients may change; absent fields stay as they are.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct Settings {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_active: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_dir: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connections: Option<usize>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(tag = "cmd", rename_all = "lowercase")]
pub enum Request {
    Ping,
    Add {
        task: NewTask,
    },
    List,
    Pause {
        id: u64,
    },
    Resume {
        id: u64,
    },
    Remove {
        id: u64,
        #[serde(default)]
        delete_file: bool,
    },
    /// Drop finished and failed tasks from the list.
    Clear,
    /// Read settings, or change some of them and read the result.
    Config {
        #[serde(default)]
        set: Option<Settings>,
    },
    Shutdown,
}

#[derive(Serialize, Deserialize, Debug, Default, Clone)]
pub struct Response {
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tasks: Option<Vec<TaskInfo>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settings: Option<Settings>,
}

impl Response {
    pub fn ok() -> Self {
        Self {
            ok: true,
            ..Default::default()
        }
    }
    pub fn err(e: impl std::fmt::Display) -> Self {
        Self {
            ok: false,
            error: Some(e.to_string()),
            ..Default::default()
        }
    }
}

#[derive(Serialize, Deserialize, Debug)]
pub struct Envelope {
    pub token: String,
    #[serde(flatten)]
    pub req: Request,
}

/// Where the daemon listens, written by the daemon at start-up.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct Endpoint {
    pub port: u16,
    pub token: String,
    pub pid: u32,
}

/// Per-user state directory. `DL_RS_HOME` overrides it (tests, portable use).
pub fn state_dir() -> PathBuf {
    if let Some(p) = std::env::var_os("DL_RS_HOME") {
        return PathBuf::from(p);
    }
    #[cfg(windows)]
    {
        if let Some(p) = std::env::var_os("LOCALAPPDATA") {
            return PathBuf::from(p).join("dl-rs");
        }
    }
    let home = PathBuf::from(std::env::var_os("HOME").unwrap_or_default());
    if cfg!(target_os = "macos") {
        return home.join("Library/Application Support/dl-rs");
    }
    std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".local/share"))
        .join("dl-rs")
}

pub fn endpoint_file(dir: &Path) -> PathBuf {
    dir.join("daemon.json")
}

pub fn read_endpoint(dir: &Path) -> Option<Endpoint> {
    serde_json::from_slice(&std::fs::read(endpoint_file(dir)).ok()?).ok()
}

/// A random token from the OS-seeded hasher; good enough for a local secret.
pub fn new_token() -> String {
    use std::collections::hash_map::RandomState;
    use std::hash::{BuildHasher, Hasher};
    let mut out = String::new();
    for i in 0..2u64 {
        let mut h = RandomState::new().build_hasher();
        h.write_u64(i);
        h.write_u128(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos(),
        );
        h.write_u32(std::process::id());
        out.push_str(&format!("{:016x}", h.finish()));
    }
    out
}

/// Send one request to the daemon whose endpoint is in `dir`.
pub fn call(dir: &Path, req: &Request) -> Result<Response> {
    let ep = read_endpoint(dir).context("daemon is not running")?;
    call_endpoint(&ep, req, Duration::from_secs(5))
}

pub fn call_endpoint(ep: &Endpoint, req: &Request, timeout: Duration) -> Result<Response> {
    let addr = SocketAddr::from(([127, 0, 0, 1], ep.port));
    let mut s = TcpStream::connect_timeout(&addr, timeout).context("daemon is not running")?;
    s.set_read_timeout(Some(timeout))?;
    s.set_write_timeout(Some(timeout))?;
    let mut v = serde_json::to_value(req)?;
    v["token"] = serde_json::Value::String(ep.token.clone());
    let mut line = serde_json::to_vec(&v)?;
    line.push(b'\n');
    s.write_all(&line)?;
    let mut buf = String::new();
    BufReader::new(s).read_line(&mut buf)?;
    if buf.is_empty() {
        bail!("daemon closed the connection");
    }
    Ok(serde_json::from_str(&buf)?)
}

pub fn ping(dir: &Path) -> bool {
    read_endpoint(dir).is_some_and(|ep| {
        call_endpoint(&ep, &Request::Ping, Duration::from_millis(800))
            .map(|r| r.ok)
            .unwrap_or(false)
    })
}

/// Make sure a daemon is running, starting `dl_exe daemon` in the
/// background when needed. Returns once it answers a ping.
pub fn ensure_daemon(dl_exe: &Path, dir: &Path) -> Result<()> {
    if ping(dir) {
        return Ok(());
    }
    std::fs::create_dir_all(dir)?;
    let log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join("daemon.log"))?;
    let mut cmd = Command::new(dl_exe);
    cmd.arg("daemon")
        .stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log);
    if std::env::var_os("DL_RS_HOME").is_none() {
        cmd.env("DL_RS_HOME", dir);
    }
    spawn_detached(cmd)?;
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(8) {
        if ping(dir) {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    bail!(
        "daemon did not start; see {}",
        dir.join("daemon.log").display()
    )
}

#[cfg(windows)]
fn spawn_detached(mut cmd: Command) -> Result<()> {
    use std::os::windows::process::CommandExt;
    const DETACHED_PROCESS: u32 = 0x0000_0008;
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;
    let base = DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW;
    // browsers run native hosts inside a job that is killed with them;
    // break away when the job allows it so the daemon outlives the host
    if cmd
        .creation_flags(base | CREATE_BREAKAWAY_FROM_JOB)
        .spawn()
        .is_ok()
    {
        return Ok(());
    }
    cmd.creation_flags(base).spawn()?;
    Ok(())
}

#[cfg(unix)]
fn spawn_detached(mut cmd: Command) -> Result<()> {
    use std::os::unix::process::CommandExt;
    cmd.process_group(0).spawn()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_layout() {
        let v = serde_json::to_value(Request::Remove {
            id: 3,
            delete_file: true,
        })
        .unwrap();
        assert_eq!(v["cmd"], "remove");
        assert_eq!(v["id"], 3);
        let mut v2 = serde_json::to_value(Request::Add {
            task: NewTask {
                url: "https://a/b".into(),
                ..Default::default()
            },
        })
        .unwrap();
        v2["token"] = "t".into();
        let env: Envelope = serde_json::from_value(v2).unwrap();
        assert_eq!(env.token, "t");
        assert!(matches!(env.req, Request::Add { .. }));
    }

    #[test]
    fn tokens_differ() {
        let a = new_token();
        assert_eq!(a.len(), 32);
        assert_ne!(a, new_token());
    }
}
