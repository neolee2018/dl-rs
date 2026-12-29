//! Final step for streams: turn the assembled track files into one file,
//! with ffmpeg when it is available (stream copy, no re-encoding).

use anyhow::{bail, Context, Result};
use std::path::{Path, PathBuf};
use std::process::Command;

/// ffmpeg from `DL_FFMPEG`, next to the running executable, or on PATH.
pub fn ffmpeg_path() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("DL_FFMPEG") {
        let p = PathBuf::from(p);
        return p.exists().then_some(p);
    }
    let exe = if cfg!(windows) {
        "ffmpeg.exe"
    } else {
        "ffmpeg"
    };
    if let Some(dir) = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf))
    {
        let p = dir.join(exe);
        if p.exists() {
            return Some(p);
        }
    }
    std::env::var_os("PATH").and_then(|paths| {
        std::env::split_paths(&paths)
            .map(|d| d.join(exe))
            .find(|p| p.is_file())
    })
}

pub struct Part {
    pub path: PathBuf,
    pub ext: &'static str,
}

fn run_ffmpeg(ff: &Path, args: &[&std::ffi::OsStr]) -> Result<()> {
    let mut cmd = Command::new(ff);
    cmd.args(["-hide_banner", "-loglevel", "error", "-y"])
        .args(args);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    let out = cmd
        .output()
        .with_context(|| format!("running {}", ff.display()))?;
    if !out.status.success() {
        bail!(
            "ffmpeg failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(())
}

fn with_suffix(out: &Path, suffix: &str, ext: &str) -> PathBuf {
    let stem = out
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    out.with_file_name(format!("{stem}{suffix}.{ext}"))
}

/// Join runs that each start with their own init segment (ffmpeg concat).
pub fn concat(files: &[PathBuf], out: &Path, ffmpeg: Option<&Path>) -> Result<()> {
    let Some(ff) = ffmpeg else {
        bail!("this stream switches init segments part-way (ads or periods); ffmpeg is needed to join it");
    };
    let list = out.with_extension("concat.txt");
    let body: String = files
        .iter()
        .map(|f| format!("file '{}'\n", f.to_string_lossy().replace('\'', "'\\''")))
        .collect();
    std::fs::write(&list, body)?;
    let args: Vec<std::ffi::OsString> = vec![
        "-f".into(),
        "concat".into(),
        "-safe".into(),
        "0".into(),
        "-i".into(),
        list.clone().into(),
        "-c".into(),
        "copy".into(),
        out.into(),
    ];
    let refs: Vec<&std::ffi::OsStr> = args.iter().map(|a| a.as_os_str()).collect();
    run_ffmpeg(ff, &refs)
}

/// Produce the final file(s). Returns the main output path.
/// `out` is the requested path (usually `.mp4`).
pub fn finish(parts: &[Part], out: &Path, ffmpeg: Option<&Path>) -> Result<PathBuf> {
    let os = |p: &Path| p.as_os_str().to_owned();
    match (parts, ffmpeg) {
        ([one], Some(ff)) => {
            let target = if one.ext == "webm" {
                out.with_extension("webm")
            } else {
                out.to_path_buf()
            };
            let mut args = vec![
                os("-i".as_ref()),
                os(&one.path),
                os("-c".as_ref()),
                os("copy".as_ref()),
            ];
            if matches!(one.ext, "ts" | "aac") {
                args.extend([os("-bsf:a".as_ref()), os("aac_adtstoasc".as_ref())]);
            }
            if target.extension().is_some_and(|e| e == "mp4") {
                args.extend([os("-movflags".as_ref()), os("+faststart".as_ref())]);
            }
            args.push(os(&target));
            let refs: Vec<&std::ffi::OsStr> = args.iter().map(|a| a.as_os_str()).collect();
            run_ffmpeg(ff, &refs)?;
            Ok(target)
        }
        ([one], None) => {
            // fMP4 is already a playable file; TS/AAC keep their container
            let target = match one.ext {
                "mp4" | "m4a" => out.to_path_buf(),
                e => out.with_extension(e),
            };
            std::fs::rename(&one.path, &target)?;
            Ok(target)
        }
        ([v, a], Some(ff)) => {
            let target = if v.ext == "webm" && a.ext == "webm" {
                out.with_extension("webm")
            } else if v.ext == "webm" || a.ext == "webm" {
                out.with_extension("mkv")
            } else {
                out.to_path_buf()
            };
            let mut args: Vec<std::ffi::OsString> = ["-i"].iter().map(|s| s.into()).collect();
            args.push(os(&v.path));
            args.push("-i".into());
            args.push(os(&a.path));
            for s in ["-map", "0:v:0", "-map", "1:a:0", "-c", "copy"] {
                args.push(s.into());
            }
            if matches!(a.ext, "ts" | "aac") {
                args.extend(["-bsf:a".into(), "aac_adtstoasc".into()]);
            }
            if target.extension().is_some_and(|e| e == "mp4") {
                args.extend(["-movflags".into(), "+faststart".into()]);
            }
            args.push(os(&target));
            let refs: Vec<&std::ffi::OsStr> = args.iter().map(|a| a.as_os_str()).collect();
            run_ffmpeg(ff, &refs)?;
            Ok(target)
        }
        ([v, a], None) => {
            let vt = with_suffix(out, ".video", v.ext);
            let at = with_suffix(out, ".audio", a.ext);
            std::fs::rename(&v.path, &vt)?;
            std::fs::rename(&a.path, &at)?;
            tracing::warn!("ffmpeg not found: video and audio saved as separate files");
            Ok(vt)
        }
        _ => bail!("unexpected number of tracks: {}", parts.len()),
    }
}
