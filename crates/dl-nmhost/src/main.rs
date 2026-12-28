//! dl-nmhost: Chrome/Edge/Firefox Native Messaging host.
//!
//! The browser starts this program and talks to it over stdin/stdout
//! (4-byte little-endian length + UTF-8 JSON). For every `download`
//! message it launches `dl` (next to this executable) in its own window.
//!
//! `dl-nmhost install`   register the host for Chrome, Edge, Chromium, Brave, Firefox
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
    connections: Option<u32>,
}

#[derive(Serialize)]
struct Reply {
    ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    version: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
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
            Ok(Request::Ping) => Reply {
                ok: true,
                version: Some(env!("CARGO_PKG_VERSION")),
                error: None,
            },
            Ok(Request::Download(req)) => match launch(&req) {
                Ok(()) => Reply {
                    ok: true,
                    version: None,
                    error: None,
                },
                Err(e) => Reply {
                    ok: false,
                    version: None,
                    error: Some(format!("{e:#}")),
                },
            },
            Err(e) => Reply {
                ok: false,
                version: None,
                error: Some(format!("bad request: {e}")),
            },
        };
        write_msg(&mut stdout, &reply)?;
    }
    Ok(())
}

// ---------------------------------------------------------------- launching dl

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

fn default_dir() -> PathBuf {
    let home =
        std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).map(PathBuf::from);
    home.map(|h| h.join("Downloads"))
        .unwrap_or_else(|| PathBuf::from("."))
}

/// Build the argument list for `dl`. Kept separate for testing.
fn dl_args(req: &DownloadReq) -> Result<Vec<String>> {
    if !(req.url.starts_with("http://") || req.url.starts_with("https://")) {
        bail!("only http(s) URLs are supported");
    }
    let dir = req
        .dir
        .clone()
        .map(PathBuf::from)
        .unwrap_or_else(default_dir);
    let mut a = vec!["-d".into(), dir.to_string_lossy().into_owned()];
    if let Some(f) = req.filename.as_deref().filter(|f| !f.is_empty()) {
        // only a bare name; never let the page choose a path
        let name = Path::new(f)
            .file_name()
            .context("bad filename")?
            .to_string_lossy()
            .into_owned();
        a.push("-o".into());
        a.push(dir.join(name).to_string_lossy().into_owned());
    }
    if let Some(c) = req.connections {
        a.push("-c".into());
        a.push(c.clamp(1, 32).to_string());
    }
    if let Some(r) = req.referrer.as_deref().filter(|r| !r.is_empty()) {
        a.push("--referer".into());
        a.push(r.into());
    }
    if let Some(ua) = req.user_agent.as_deref().filter(|u| !u.is_empty()) {
        a.push("--user-agent".into());
        a.push(ua.into());
    }
    if let Some(c) = req.cookies.as_deref().filter(|c| !c.is_empty()) {
        a.push("-H".into());
        a.push(format!("Cookie: {c}"));
    }
    a.push("--".into());
    a.push(req.url.clone());
    Ok(a)
}

fn launch(req: &DownloadReq) -> Result<()> {
    let dl = dl_path()?;
    let args = dl_args(req)?;
    let mut cmd;
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NEW_CONSOLE: u32 = 0x0000_0010;
        cmd = Command::new(&dl);
        cmd.args(&args).creation_flags(CREATE_NEW_CONSOLE);
    }
    #[cfg(not(windows))]
    {
        // no terminal to show on Linux/macOS: log next to the download
        let log = std::env::temp_dir().join("dl-nmhost.log");
        let f = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(log)?;
        cmd = Command::new(&dl);
        cmd.arg("--quiet")
            .args(&args)
            .stdout(f.try_clone()?)
            .stderr(f);
    }
    cmd.stdin(std::process::Stdio::null());
    cmd.spawn()
        .with_context(|| format!("starting {}", dl.display()))?;
    Ok(())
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
    let firefox = dir.join(format!("{HOST_NAME}.firefox.json"));
    std::fs::write(&chrome, manifest_json(&host, false))?;
    std::fs::write(&firefox, manifest_json(&host, true))?;
    let keys = [
        (r"Software\Google\Chrome\NativeMessagingHosts", &chrome),
        (r"Software\Microsoft\Edge\NativeMessagingHosts", &chrome),
        (r"Software\Chromium\NativeMessagingHosts", &chrome),
        (
            r"Software\BraveSoftware\Brave-Browser\NativeMessagingHosts",
            &chrome,
        ),
        (r"Software\Mozilla\NativeMessagingHosts", &firefox),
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
        "registered {HOST_NAME} for Chrome, Edge, Chromium, Brave and Firefox\nmanifest: {}",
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
        std::fs::create_dir_all(&dir)?;
        let f = dir.join(format!("{HOST_NAME}.json"));
        std::fs::write(&f, manifest_json(&host, ff))?;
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
    fn args_are_safe() {
        let req: DownloadReq = serde_json::from_value(serde_json::json!({
            "url": "https://x.com/a.zip",
            "filename": "../../evil/a.zip",
            "dir": "/tmp/d",
            "cookies": "a=b",
            "connections": 99
        }))
        .unwrap();
        let a = dl_args(&req).unwrap();
        let want = Path::new("/tmp/d")
            .join("a.zip")
            .to_string_lossy()
            .into_owned();
        assert!(a.contains(&want), "{a:?}");
        assert!(a.contains(&"32".to_string()));
        assert!(a.contains(&"Cookie: a=b".to_string()));
        assert_eq!(a.last().unwrap(), "https://x.com/a.zip");
        assert_eq!(a[a.len() - 2], "--");

        let bad: DownloadReq =
            serde_json::from_value(serde_json::json!({"url": "file:///etc/passwd"})).unwrap();
        assert!(dl_args(&bad).is_err());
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
