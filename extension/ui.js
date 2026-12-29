// Display helpers shared by the popup and the all-tasks page. No chrome.*
// calls here, so `node --test` can cover them.

import { humanSize } from "./media.js";

/** Last path component of a Windows or POSIX path. */
export const baseName = (p) => String(p || "").split(/[\\/]/).pop();

/**
 * Middle-truncate a file name for display: the first `head` characters,
 * an ellipsis, then the extension ("FC2-PPV-5029783 — Sa….mp4"). Counts
 * code points, so CJK and emoji are never split. Names that already fit
 * are returned unchanged. Display only: the file on disk keeps its name.
 */
export function shortName(name, head = 20) {
  const s = String(name || "");
  const chars = Array.from(s);
  const m = /\.([A-Za-z0-9]{1,6})$/.exec(s);
  // a dot at the very start (".bashrc") is not an extension
  const ext = m && m.index > 0 ? "." + m[1] : "";
  const keep = head + 1 + Array.from(ext).length; // head + "…" + ext
  if (chars.length <= keep) return s;
  const stem = chars.slice(0, chars.length - Array.from(ext).length);
  return stem.slice(0, head).join("").trimEnd() + "…" + ext;
}

/** "12.3 MB/s", or "" for nothing measured. */
export const speedText = (bps) => (bps > 0 ? `${humanSize(bps)}/s` : "");

/**
 * Average and peak speed of a task. Peak is never below the average (a
 * download shorter than one sampling tick only has an average).
 */
export function speedStats(t) {
  const avg = Number(t.avg_speed) || 0;
  const peak = Math.max(Number(t.max_speed) || 0, avg);
  return { avg, peak };
}

/** The status line under a task name. */
export function statusLine(t) {
  if (t.status === "done") {
    const parts = ["done"];
    const size = humanSize(t.total || t.downloaded);
    if (size) parts.push(size);
    const { avg, peak } = speedStats(t);
    if (avg) parts.push(`avg ${speedText(avg)}`);
    if (peak) parts.push(`peak ${speedText(peak)}`);
    return parts.join(" · ");
  }
  const parts = [t.status];
  const got = humanSize(t.downloaded) || "0 B";
  parts.push(t.total ? `${got} / ${humanSize(t.total)}` : got);
  if (t.status === "running" && t.speed) parts.push(speedText(t.speed));
  if (t.error) parts.push(t.error);
  return parts.join(" · ");
}

/** Progress in percent, 100 for finished tasks. */
export function percent(t) {
  if (t.status === "done") return 100;
  return t.total ? Math.min(100, (t.downloaded * 100) / t.total) : 0;
}

/** Default folder of the Windows installer (per-user NSIS install). */
export const WIN_INSTALL_DIR = "%LOCALAPPDATA%\\dl-rs";

/**
 * The commands that point the browser at the current native host again.
 * `win` picks Windows (cmd) or POSIX shell syntax.
 */
export function fixCommands(win, dir = win ? WIN_INSTALL_DIR : "<dl-rs folder>") {
  return win
    ? [`"${dir}\\dl.exe" stop`, `"${dir}\\dl-nmhost.exe" install`]
    : [`"${dir}/dl" stop`, `"${dir}/dl-nmhost" install`];
}

/**
 * What the header shows about versions. `ext` is the extension's manifest
 * version, `ping` the native host's reply ({ ok, version, daemon, path }),
 * `os` the platform ("win", "mac", "linux"; chrome.runtime.getPlatformInfo).
 * Returns { text, warn, title }.
 */
export function versionInfo(ext, ping, os = "win") {
  const e = `ext v${ext}`;
  const win = os === "win";
  const fix = () =>
    [
      win ? "To fix, open a Command Prompt and run (installed copy; for a portable copy use its folder instead):" : "To fix, run from the folder of the new version:",
      ...fixCommands(win).map((c) => "  " + c),
      "then reload the extension at chrome://extensions (or edge://extensions).",
    ].join("\n");
  if (!ping || !ping.ok) {
    return { text: `${e} · host not installed`, warn: true, title: [(ping && ping.error) || "native host not found", fix()].join("\n") };
  }
  const host = ping.version || "?";
  const notes = [];
  if (host !== ext) {
    const where = ping.path ? ` (${ping.path})` : "";
    notes.push(`The browser starts native host v${host}${where}, but the extension is v${ext}: its registration still points at an older copy.`);
  }
  if (ping.daemon && ping.daemon !== host) {
    notes.push(`An older dl daemon (v${ping.daemon}) is still running; "dl stop" ends it and the next download starts the new one.`);
  }
  const text = `${e} · host v${host}${ping.daemon && ping.daemon !== host ? ` · daemon v${ping.daemon}` : ""}`;
  if (notes.length) notes.push(fix());
  return { text: notes.length ? `⚠ ${text}` : text, warn: notes.length > 0, title: notes.join("\n") || "extension, native host and daemon versions match" };
}

/** Longest file name stem the popup sends, in UTF-16 units (the daemon caps names again). */
export const TITLE_MAX = 120;

/**
 * A file name from a page title: no control characters or characters
 * Windows refuses, whitespace collapsed, at most `max` UTF-16 units (never
 * splitting an emoji), no trailing dots or spaces, then `.ext`.
 */
export function titleFileName(title, ext, max = TITLE_MAX) {
  let s = String(title || "")
    .replace(/[\u0000-\u001f\u007f-\u009f\u202a-\u202e\u2066-\u2069]/g, " ")
    .replace(/[\\/:*?"<>|]/g, "_")
    .replace(/\s+/g, " ")
    .trim();
  let out = "";
  for (const ch of s) {
    if (out.length + ch.length > max) break;
    out += ch;
  }
  out = out.replace(/[. ]+$/, "").trim();
  if (!out || /^\.+$/.test(out)) out = "video";
  return ext ? `${out}.${ext}` : out;
}

/** Explain a failed queue action in plain words. */
export function actionError(action, r) {
  const err = (r && r.error) || "unknown error";
  if (/unknown variant/i.test(err)) {
    return `"${action}" is not supported by the installed native host. Update dl-rs so the host matches the extension.`;
  }
  return action === "reveal" ? `Could not show the file: ${err}` : `${action} failed: ${err}`;
}

/** Button label in the browser's language. */
export const showAllLabel = (lang) => (/^zh/i.test(lang || "") ? "显示全部任务" : "Show all tasks");
