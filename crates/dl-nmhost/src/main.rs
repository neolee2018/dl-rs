//! dl-nmhost: Chrome/Edge Native Messaging host.
//!
//! The browser starts this program and talks to it over stdin/stdout
//! (4-byte little-endian length + UTF-8 JSON). For every `download`
//! message it launches `dl` (next to this executable) in its own window.
//!
//! `dl-nmhost install`   register the host for Chrome, Edge, Chromium and Brave
//! (the extension is MV3 with a service worker, which Firefox does not run;
//! `uninstall` still removes Firefox entries left by older versions)
//! `dl-nmhost uninstall` remove the registration

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command;

pub const HOST_NAME: &str = "com.neolee.dl";
/// Fixed by the `key` in extension/manifest.json.
pub const EXTENSION_ID: &str = "cpjmbifobahnekhkmfejokhombhnljbp";
pub const FIREFOX_ID: &str = "dl-rs@neolee2018.github.io";

#[derive(Deserialize, Debug)]
#[serde(tag = "action", rename_all = "lowercase")]
enum Request {
    Ping,
    Download(DownloadReq),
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
        delete: bool,
    },
    Clear,
    /// Show a finished download in the file manager.
    Reveal {
        id: u64,
    },
}

#[derive(Deserialize, Debug)]
struct DownloadReq {
    url: String,
    #[serde(default)]
    referrer: Option<String>,
    #[serde(default)]
    cookies: Option<String>,
    #[serde(default, rename = "userAgent")]
    user_agent: Option<String>,
    #[serde(default)]
    filename: Option<String>,
    #[serde(default)]
    dir: Option<String>,
    #[serde(default)]
    connections: Option<usize>,
    /// "auto", "file", "hls", "dash" or "page"
    #[serde(default)]
    kind: Option<String>,
    /// request headers captured from the player, as [name, value] pairs
    #[serde(default)]
    headers: Option<Vec<(String, String)>>,
}

#[derive(Serialize, Default)]
struct Reply {
    ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    version: Option<&'static str>,
    /// version of the running daemon, when one is running; an older daemon
    /// keeps serving after an upgrade until it is stopped
    #[serde(skip_serializing_if = "Option::is_none")]
    daemon: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    id: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tasks: Option<Vec<dl_ipc::TaskInfo>>,
}

impl From<dl_ipc::Response> for Reply {
    fn from(r: dl_ipc::Response) -> Self {
        Reply {
            ok: r.ok,
            error: r.error,
            id: r.id,
            tasks: r.tasks,
            ..Default::default()
        }
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let res = match args.get(1).map(String::as_str) {
        Some("install") => install().map(|m| println!("{m}")),
        Some("uninstall") => uninstall().map(|m| println!("{m}")),
        // browsers pass the caller origin (chrome-extension://...) or a manifest path
        _ => serve(),
    };
    if let Err(e) = res {
        eprintln!("dl-nmhost: {e:#}");
        std::process::exit(1);
    }
}

// ---------------------------------------------------------------- protocol

fn read_msg(r: &mut impl Read) -> io::Result<Option<Vec<u8>>> {
    let mut len = [0u8; 4];
    match r.read_exact(&mut len) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    let n = u32::from_le_bytes(len) as usize;
    if n > 4 * 1024 * 1024 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "message too large",
        ));
    }
    let mut buf = vec![0u8; n];
    r.read_exact(&mut buf)?;
    Ok(Some(buf))
}

fn write_msg(w: &mut impl Write, v: &impl Serialize) -> io::Result<()> {
    let data = serde_json::to_vec(v)?;
    w.write_all(&(data.len() as u32).to_le_bytes())?;
    w.write_all(&data)?;
    w.flush()
}

fn serve() -> Result<()> {
    let mut stdin = io::stdin().lock();
    let mut stdout = io::stdout().lock();
    while let Some(msg) = read_msg(&mut stdin)? {
        let reply = match serde_json::from_slice::<Request>(&msg) {
            Ok(req) => handle(req).unwrap_or_else(|e| Reply {
                ok: false,
                error: Some(format!("{e:#}")),
                ..Default::default()
            }),
            Err(e) => Reply {
                ok: false,
                error: Some(format!("bad request: {e}")),
                ..Default::default()
            },
        };
        write_msg(&mut stdout, &reply)?;
    }
    Ok(())
}

fn handle(req: Request) -> Result<Reply> {
    use dl_ipc::Request as Q;
    let dir = dl_ipc::state_dir();
    let forward = |q: Q| -> Result<Reply> { Ok(dl_ipc::call(&dir, &q)?.into()) };
    match req {
        Request::Ping => Ok(Reply {
            ok: true,
            // the version this binary was built with (workspace version)
            version: Some(env!("CARGO_PKG_VERSION")),
            daemon: daemon_version(&dir),
            ..Default::default()
        }),
        Request::Download(d) => {
            let task = new_task(&d)?;
            dl_ipc::ensure_daemon(&dl_path()?, &dir)?;
            forward(Q::Add { task })
        }
        Request::List => {
            if !dl_ipc::ping(&dir) {
                return Ok(Reply {
                    ok: true,
                    tasks: Some(vec![]),
                    ..Default::default()
                });
            }
            forward(Q::List)
        }
        Request::Pause { id } => forward(Q::Pause { id }),
        Request::Resume { id } => forward(Q::Resume { id }),
        Request::Remove { id, delete } => forward(Q::Remove {
            id,
            delete_file: delete,
        }),
        Request::Clear => forward(Q::Clear),
        Request::Reveal { id } => {
            let r = dl_ipc::call(&dir, &Q::List)?;
            if !r.ok {
                bail!(r.error.unwrap_or_else(|| "daemon refused the list".into()));
            }
            let file = revealable(&r.tasks.unwrap_or_default(), id)?;
            reveal(Path::new(&file))?;
            Ok(Reply {
                ok: true,
                ..Default::default()
            })
        }
    }
}

fn daemon_version(dir: &Path) -> Option<String> {
    let ep = dl_ipc::read_endpoint(dir)?;
    dl_ipc::call_endpoint(
        &ep,
        &dl_ipc::Request::Ping,
        std::time::Duration::from_millis(800),
    )
    .ok()
    .filter(|r| r.ok)
    .and_then(|r| r.version)
}

/// The file of a finished task in the daemon's queue. Only these are ever
/// revealed: the path comes from the queue, never from the page (v0.4.1).
fn revealable(tasks: &[dl_ipc::TaskInfo], id: u64) -> Result<String> {
    tasks
        .iter()
        .find(|t| t.id == id && t.status == dl_ipc::Status::Done)
        .and_then(|t| t.file.clone())
        .filter(|f| !f.is_empty())
        .context("not a finished download")
}

/// Arguments for `explorer.exe` to open the folder with `path` selected:
/// `/select,` and the path as two separate arguments, never through cmd.
/// Explorer does not understand `/` separators or the verbatim (`\\?\`)
/// prefix, so both are normalised.
#[cfg_attr(not(windows), allow(dead_code))]
fn explorer_args(path: &str) -> Vec<String> {
    let p = path.replace('/', "\\");
    let p = if let Some(unc) = p.strip_prefix("\\\\?\\UNC\\") {
        format!("\\\\{unc}")
    } else {
        p.strip_prefix("\\\\?\\").map(str::to_owned).unwrap_or(p)
    };
    vec!["/select,".to_string(), p]
}

/// Open the folder with the file selected. No shell is involved.
fn reveal(file: &Path) -> Result<()> {
    if !file.is_file() {
        bail!("file no longer exists: {}", file.display());
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;
        let file = std::path::absolute(file).unwrap_or_else(|_| file.to_path_buf());
        // the real explorer, not whatever "explorer.exe" is on PATH
        let exe = std::env::var_os("SystemRoot")
            .map(|r| PathBuf::from(r).join("explorer.exe"))
            .filter(|p| p.is_file())
            .unwrap_or_else(|| PathBuf::from("explorer.exe"));
        let args = explorer_args(&file.to_string_lossy());
        let path = &args[1];
        // Windows paths cannot contain a double quote, so quoting the path
        // token ourselves cannot be broken; it keeps a comma in a file name
        // from being read as an explorer option separator
        if path.contains('"') {
            bail!("bad path");
        }
        let build = || {
            let mut c = Command::new(&exe);
            c.arg(&args[0]).raw_arg(format!("\"{path}\""));
            c
        };
        // Chrome runs native hosts in a job object and ends the host right
        // after its reply; explorer must break away from that job or it can
        // be killed before it hands the request to the running shell
        if build()
            .creation_flags(CREATE_BREAKAWAY_FROM_JOB)
            .spawn()
            .is_err()
        {
            build()
                .spawn()
                .with_context(|| format!("could not start {}", exe.display()))?;
        }
    }
    #[cfg(target_os = "macos")]
    {
        Command::new("open").arg("-R").arg(file).spawn()?;
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let dir = file.parent().context("file has no folder")?;
        Command::new("xdg-open").arg(dir).spawn()?;
    }
    Ok(())
}

// ---------------------------------------------------------------- tasks

fn exe_dir() -> Result<PathBuf> {
    Ok(std::env::current_exe()?
        .parent()
        .context("exe has no parent")?
        .to_path_buf())
}

fn dl_path() -> Result<PathBuf> {
    let name = if cfg!(windows) { "dl.exe" } else { "dl" };
    let p = exe_dir()?.join(name);
    if !p.exists() {
        bail!("{} not found next to dl-nmhost", p.display());
    }
    Ok(p)
}

/// Player headers worth replaying: Origin, Referer, Authorization and the
/// site's own `X-*` headers. Never hop-by-hop or body headers, or Cookie
/// (cookies come from the browser's jar for the right domain).
fn forwardable(name: &str) -> bool {
    let n = name.to_ascii_lowercase();
    matches!(n.as_str(), "origin" | "referer" | "authorization")
        || (n.starts_with("x-")
            && n.len() > 2
            && n.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'))
}

/// Turn the extension's message into a queue entry. Cookies travel in the
/// task (over the local socket), never on a command line.
fn new_task(req: &DownloadReq) -> Result<dl_ipc::NewTask> {
    if !(req.url.starts_with("http://") || req.url.starts_with("https://")) {
        bail!("only http(s) URLs are supported");
    }
    let mut headers = vec![];
    if let Some(r) = req.referrer.as_deref().filter(|r| !r.is_empty()) {
        headers.push(("Referer".to_string(), r.to_string()));
    }
    if let Some(c) = req.cookies.as_deref().filter(|c| !c.is_empty()) {
        headers.push(("Cookie".to_string(), c.to_string()));
    }
    // headers the page's player actually sent with the media request
    for (k, v) in req.headers.iter().flatten() {
        if !forwardable(k) || v.contains(['\r', '\n']) {
            continue;
        }
        headers.retain(|(x, _)| !x.eq_ignore_ascii_case(k));
        headers.push((k.clone(), v.clone()));
    }
    // only a bare name; never let the page choose a path
    let filename = match req.filename.as_deref().filter(|f| !f.is_empty()) {
        Some(f) => Some(
            Path::new(f)
                .file_name()
                .context("bad filename")?
                .to_string_lossy()
                .into_owned(),
        ),
        None => None,
    };
    Ok(dl_ipc::NewTask {
        url: req.url.clone(),
        headers,
        user_agent: req.user_agent.clone().filter(|u| !u.is_empty()),
        dir: req.dir.clone(),
        filename,
        connections: req.connections.map(|c| c.clamp(1, 32)),
        kind: req.kind.clone(),
    })
}

// ---------------------------------------------------------------- install

fn manifest_json(host: &Path, firefox: bool) -> String {
    let allowed = if firefox {
        format!(r#""allowed_extensions": ["{FIREFOX_ID}"]"#)
    } else {
        format!(r#""allowed_origins": ["chrome-extension://{EXTENSION_ID}/"]"#)
    };
    format!(
        "{{\n  \"name\": \"{HOST_NAME}\",\n  \"description\": \"dl-rs downloader\",\n  \"path\": {},\n  \"type\": \"stdio\",\n  {allowed}\n}}\n",
        serde_json::to_string(&host.to_string_lossy()).unwrap()
    )
}

#[cfg(windows)]
fn install() -> Result<String> {
    let dir = exe_dir()?;
    let host = std::env::current_exe()?;
    let chrome = dir.join(format!("{HOST_NAME}.json"));
    std::fs::write(&chrome, manifest_json(&host, false))?;
    let _ = std::fs::remove_file(dir.join(format!("{HOST_NAME}.firefox.json")));
    let keys = [
        (r"Software\Google\Chrome\NativeMessagingHosts", &chrome),
        (r"Software\Microsoft\Edge\NativeMessagingHosts", &chrome),
        (r"Software\Chromium\NativeMessagingHosts", &chrome),
        (
            r"Software\BraveSoftware\Brave-Browser\NativeMessagingHosts",
            &chrome,
        ),
    ];
    for (k, file) in keys {
        let key = format!(r"HKCU\{k}\{HOST_NAME}");
        let st = Command::new("reg")
            .args(["add", &key, "/ve", "/t", "REG_SZ", "/d"])
            .arg(file.as_os_str())
            .arg("/f")
            .output()?;
        if !st.status.success() {
            bail!(
                "reg add {key} failed: {}",
                String::from_utf8_lossy(&st.stderr)
            );
        }
    }
    Ok(format!(
        "registered {HOST_NAME} for Chrome, Edge, Chromium and Brave\nmanifest: {}",
        chrome.display()
    ))
}

#[cfg(windows)]
fn uninstall() -> Result<String> {
    for k in [
        r"Software\Google\Chrome\NativeMessagingHosts",
        r"Software\Microsoft\Edge\NativeMessagingHosts",
        r"Software\Chromium\NativeMessagingHosts",
        r"Software\BraveSoftware\Brave-Browser\NativeMessagingHosts",
        r"Software\Mozilla\NativeMessagingHosts",
    ] {
        let _ = Command::new("reg")
            .args(["delete", &format!(r"HKCU\{k}\{HOST_NAME}"), "/f"])
            .output();
    }
    Ok("unregistered".into())
}

#[cfg(not(windows))]
fn host_dirs() -> Vec<(PathBuf, bool)> {
    let home = PathBuf::from(std::env::var_os("HOME").unwrap_or_default());
    if cfg!(target_os = "macos") {
        let app = home.join("Library/Application Support");
        vec![
            (app.join("Google/Chrome/NativeMessagingHosts"), false),
            (app.join("Microsoft Edge/NativeMessagingHosts"), false),
            (app.join("Chromium/NativeMessagingHosts"), false),
            (
                app.join("BraveSoftware/Brave-Browser/NativeMessagingHosts"),
                false,
            ),
            (app.join("Mozilla/NativeMessagingHosts"), true),
        ]
    } else {
        let cfg = home.join(".config");
        vec![
            (cfg.join("google-chrome/NativeMessagingHosts"), false),
            (cfg.join("microsoft-edge/NativeMessagingHosts"), false),
            (cfg.join("chromium/NativeMessagingHosts"), false),
            (
                cfg.join("BraveSoftware/Brave-Browser/NativeMessagingHosts"),
                false,
            ),
            (home.join(".mozilla/native-messaging-hosts"), true),
        ]
    }
}

#[cfg(not(windows))]
fn install() -> Result<String> {
    let host = std::env::current_exe()?;
    let mut done = vec![];
    for (dir, ff) in host_dirs() {
        let f = dir.join(format!("{HOST_NAME}.json"));
        if ff {
            // Firefox cannot run the MV3 extension; drop old registrations
            let _ = std::fs::remove_file(&f);
            continue;
        }
        std::fs::create_dir_all(&dir)?;
        std::fs::write(&f, manifest_json(&host, false))?;
        done.push(f.display().to_string());
    }
    Ok(format!("registered {HOST_NAME}:\n{}", done.join("\n")))
}

#[cfg(not(windows))]
fn uninstall() -> Result<String> {
    for (dir, _) in host_dirs() {
        let _ = std::fs::remove_file(dir.join(format!("{HOST_NAME}.json")));
    }
    Ok("unregistered".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_protocol() {
        let mut buf = Vec::new();
        write_msg(&mut buf, &serde_json::json!({"action": "ping"})).unwrap();
        let msg = read_msg(&mut buf.as_slice()).unwrap().unwrap();
        assert!(matches!(
            serde_json::from_slice::<Request>(&msg).unwrap(),
            Request::Ping
        ));
        assert!(read_msg(&mut &b""[..]).unwrap().is_none());
    }

    #[test]
    fn task_is_safe() {
        let req: DownloadReq = serde_json::from_value(serde_json::json!({
            "url": "https://x.com/a.zip",
            "filename": "../../evil/a.zip",
            "cookies": "a=b",
            "referrer": "https://x.com/page",
            "connections": 99
        }))
        .unwrap();
        let t = new_task(&req).unwrap();
        assert_eq!(t.filename.as_deref(), Some("a.zip"));
        assert_eq!(t.connections, Some(32));
        assert!(t.headers.contains(&("Cookie".into(), "a=b".into())));
        assert!(t
            .headers
            .contains(&("Referer".into(), "https://x.com/page".into())));

        let bad: DownloadReq =
            serde_json::from_value(serde_json::json!({"url": "file:///etc/passwd"})).unwrap();
        assert!(new_task(&bad).is_err());
    }

    #[test]
    fn captured_headers_are_filtered() {
        let req: DownloadReq = serde_json::from_value(serde_json::json!({
            "url": "https://cdn/a.m3u8", "referrer": "https://site/page", "cookies": "a=1",
            "headers": [["Origin", "https://site"], ["Referer", "https://site/player"], ["X-Token", "t"],
                        ["Cookie", "evil=1"], ["Host", "x"], ["X-Bad", "a\r\nInjected: 1"]]
        })).unwrap();
        let t = new_task(&req).unwrap();
        let get = |k: &str| {
            t.headers
                .iter()
                .filter(|(x, _)| x.eq_ignore_ascii_case(k))
                .map(|(_, v)| v.as_str())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            get("referer"),
            ["https://site/player"],
            "player's Referer replaces the tab URL"
        );
        assert_eq!(get("origin"), ["https://site"]);
        assert_eq!(get("x-token"), ["t"]);
        assert_eq!(get("cookie"), ["a=1"], "cookies only from the jar");
        assert!(get("host").is_empty() && get("x-bad").is_empty());
    }

    fn task(id: u64, status: dl_ipc::Status, file: Option<&str>) -> dl_ipc::TaskInfo {
        dl_ipc::TaskInfo {
            id,
            url: "https://x/a.mp4".into(),
            status,
            file: file.map(Into::into),
            total: Some(1),
            downloaded: 1,
            speed: 0,
            connections: 0,
            error: None,
            created: 0,
            kind: None,
            avg_speed: 0,
            max_speed: 0,
            active_secs: 0,
        }
    }

    #[test]
    fn reveal_only_finished_known_files() {
        use dl_ipc::Status::*;
        let tasks = [
            task(1, Done, Some("C:\\dl\\a.mp4")),
            task(2, Running, Some("C:\\dl\\b.mp4")),
            task(3, Done, None),
            task(4, Done, Some("")),
        ];
        assert_eq!(revealable(&tasks, 1).unwrap(), "C:\\dl\\a.mp4");
        assert!(revealable(&tasks, 2).is_err(), "running task");
        assert!(revealable(&tasks, 3).is_err(), "no file");
        assert!(revealable(&tasks, 4).is_err(), "empty path");
        assert!(revealable(&tasks, 9).is_err(), "unknown id");
    }

    #[test]
    fn reveal_request_parses() {
        let r: Request = serde_json::from_str(r#"{"action":"reveal","id":7}"#).unwrap();
        assert!(matches!(r, Request::Reveal { id: 7 }));
    }

    #[test]
    fn explorer_gets_select_and_path_as_separate_args() {
        let long = "C:\\Users\\a b\\Downloads\\FC2-PPV-5029783 — Sakura, part 2 (1080p).mp4";
        assert_eq!(explorer_args(long), ["/select,", long]);
        assert_eq!(
            explorer_args("C:/Users/a/Downloads/x.mp4"),
            ["/select,", "C:\\Users\\a\\Downloads\\x.mp4"]
        );
        assert_eq!(
            explorer_args("\\\\?\\C:\\dl\\x.mp4"),
            ["/select,", "C:\\dl\\x.mp4"]
        );
        assert_eq!(
            explorer_args("\\\\?\\UNC\\nas\\share\\x.mp4"),
            ["/select,", "\\\\nas\\share\\x.mp4"]
        );
    }

    #[test]
    fn ping_reports_host_version() {
        let r = handle(Request::Ping).unwrap();
        let v = serde_json::to_value(&r).unwrap();
        assert_eq!(v["ok"], true);
        assert_eq!(v["version"], env!("CARGO_PKG_VERSION"));
    }

    #[test]
    fn manifest_shapes() {
        let m = manifest_json(Path::new("C:\\dl\\dl-nmhost.exe"), false);
        assert!(m.contains(EXTENSION_ID) && m.contains("C:\\\\dl\\\\dl-nmhost.exe"));
        let v: serde_json::Value = serde_json::from_str(&m).unwrap();
        assert_eq!(v["type"], "stdio");
        let f: serde_json::Value =
            serde_json::from_str(&manifest_json(Path::new("/x"), true)).unwrap();
        assert_eq!(f["allowed_extensions"][0], FIREFOX_ID);
    }
}
