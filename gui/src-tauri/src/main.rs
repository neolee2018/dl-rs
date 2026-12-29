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

/// Native folder picker for the download folder.
#[tauri::command(async)]
fn pick_dir(app: tauri::AppHandle, start: Option<String>) -> Option<String> {
    use tauri_plugin_dialog::DialogExt;
    let mut d = app.dialog().file().set_title("选择下载文件夹");
    if let Some(s) = start.filter(|s| std::path::Path::new(s).is_dir()) {
        d = d.set_directory(s);
    }
    d.blocking_pick_folder().and_then(|p| p.into_path().ok()).map(|p| p.to_string_lossy().into_owned())
}

/// Open a finished file, or show it in the file manager.
///
/// File names come from servers, so nothing here goes through a shell:
/// the path must be a file of a finished task in the queue, and it is
/// handed to the OS opener (ShellExecuteW on Windows) as one argument.
#[tauri::command(async)]
fn open_path(app: tauri::AppHandle, path: String, reveal: bool) -> Result<(), String> {
    use tauri_plugin_opener::OpenerExt;
    let known = call(Request::List)?
        .tasks
        .unwrap_or_default()
        .into_iter()
        .any(|t| t.status == dl_ipc::Status::Done && t.file.as_deref() == Some(path.as_str()));
    if !known {
        return Err("not a finished download".into());
    }
    let p = PathBuf::from(&path);
    if !p.is_file() {
        return Err("file no longer exists".into());
    }
    if reveal {
        app.opener().reveal_item_in_dir(&p).map_err(|e| e.to_string())
    } else {
        app.opener().open_path(path, None::<&str>).map_err(|e| e.to_string())
    }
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

/// Point the browsers at this install's dl-nmhost when they still start
/// one from an older install (an old portable folder, a copy the installer
/// could not replace): the popup would otherwise keep showing the old host
/// version. Does nothing when the registration is already ours.
fn repair_browser_bridge() {
    let host = sibling("dl-nmhost");
    if !host.exists() {
        return;
    }
    let mut c = Command::new(host);
    c.args(["install", "--if-stale"]);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        c.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    let _ = c.output();
}

fn main() {
    std::thread::spawn(repair_browser_bridge);
    tauri::Builder::default()
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_dialog::init())
        .invoke_handler(tauri::generate_handler![
            list,
            add,
            pause,
            resume,
            remove,
            clear,
            get_settings,
            set_settings,
            pick_dir,
            open_path,
            install_browser_bridge,
            extension_dir,
            version
        ])
        .run(tauri::generate_context!())
        .expect("error while running dl-rs");
}
