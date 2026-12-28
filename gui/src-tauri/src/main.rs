//! dl-rs desktop app: a window onto the background download queue.
//! The queue itself runs in `dl daemon`, so downloads keep going when the
//! window is closed, and the browser extension feeds the same queue.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use dl_ipc::{NewTask, Request, Response, Settings, TaskInfo};
use std::path::{Path, PathBuf};
use std::process::Command;

fn exe_dir() -> PathBuf {
    std::env::current_exe().ok().and_then(|p| p.parent().map(Path::to_path_buf)).unwrap_or_default()
}

fn sibling(name: &str) -> PathBuf {
    exe_dir().join(if cfg!(windows) { format!("{name}.exe") } else { name.to_string() })
}

fn call(req: Request) -> Result<Response, String> {
    let dir = dl_ipc::state_dir();
    dl_ipc::ensure_daemon(&sibling("dl"), &dir).map_err(|e| format!("{e:#}"))?;
    let r = dl_ipc::call(&dir, &req).map_err(|e| format!("{e:#}"))?;
    if r.ok {
        Ok(r)
    } else {
        Err(r.error.unwrap_or_else(|| "request failed".into()))
    }
}

#[tauri::command(async)]
fn list() -> Result<Vec<TaskInfo>, String> {
    Ok(call(Request::List)?.tasks.unwrap_or_default())
}

#[tauri::command(async)]
fn add(url: String, filename: Option<String>, dir: Option<String>, kind: Option<String>, connections: Option<usize>) -> Result<u64, String> {
    let url = url.trim().to_string();
    let task = NewTask {
        url,
        filename: filename.filter(|f| !f.trim().is_empty()),
        dir: dir.filter(|d| !d.trim().is_empty()),
        kind: kind.filter(|k| k != "auto"),
        connections,
        ..Default::default()
    };
    call(Request::Add { task })?.id.ok_or_else(|| "no id".into())
}

#[tauri::command(async)]
fn pause(id: u64) -> Result<(), String> {
    call(Request::Pause { id }).map(|_| ())
}

#[tauri::command(async)]
fn resume(id: u64) -> Result<(), String> {
    call(Request::Resume { id }).map(|_| ())
}

#[tauri::command(async)]
fn remove(id: u64, delete_file: bool) -> Result<(), String> {
    call(Request::Remove { id, delete_file }).map(|_| ())
}

#[tauri::command(async)]
fn clear() -> Result<(), String> {
    call(Request::Clear).map(|_| ())
}

#[tauri::command(async)]
fn get_settings() -> Result<Settings, String> {
    Ok(call(Request::Config { set: None })?.settings.unwrap_or_default())
}

#[tauri::command(async)]
fn set_settings(settings: Settings) -> Result<Settings, String> {
    Ok(call(Request::Config { set: Some(settings) })?.settings.unwrap_or_default())
}

/// Open a finished file, or show it in the file manager.
#[tauri::command(async)]
fn open_path(path: String, reveal: bool) -> Result<(), String> {
    let p = PathBuf::from(&path);
    let res = if cfg!(windows) {
        if reveal {
            Command::new("explorer").arg(format!("/select,{}", p.display())).spawn()
        } else {
            let mut c = Command::new("cmd");
            c.args(["/C", "start", ""]).arg(&p);
            #[cfg(windows)]
            {
                use std::os::windows::process::CommandExt;
                c.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
            }
            c.spawn()
        }
    } else if cfg!(target_os = "macos") {
        let mut c = Command::new("open");
        if reveal {
            c.arg("-R");
        }
        c.arg(&p).spawn()
    } else {
        let target = if reveal { p.parent().map(Path::to_path_buf).unwrap_or(p.clone()) } else { p.clone() };
        Command::new("xdg-open").arg(target).spawn()
    };
    res.map(|_| ()).map_err(|e| e.to_string())
}

/// Register the native messaging host so the browser extension can reach us.
#[tauri::command(async)]
fn install_browser_bridge() -> Result<String, String> {
    let mut c = Command::new(sibling("dl-nmhost"));
    c.arg("install");
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        c.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    let out = c.output().map_err(|e| e.to_string())?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    } else {
        Err(String::from_utf8_lossy(&out.stderr).trim().to_string())
    }
}

/// Folder holding the unpacked extension (for "Load unpacked").
#[tauri::command]
fn extension_dir() -> String {
    exe_dir().join("extension").to_string_lossy().into_owned()
}

#[tauri::command]
fn version() -> String {
    env!("CARGO_PKG_VERSION").to_string()
}

fn main() {
    tauri::Builder::default()
        .invoke_handler(tauri::generate_handler![
            list,
            add,
            pause,
            resume,
            remove,
            clear,
            get_settings,
            set_settings,
            open_path,
            install_browser_bridge,
            extension_dir,
            version
        ])
        .run(tauri::generate_context!())
        .expect("error while running dl-rs");
}
