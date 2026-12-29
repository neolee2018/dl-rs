import { test } from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { shortName, statusLine, speedStats, speedText, versionInfo, actionError, baseName, percent, showAllLabel, titleFileName, fixCommands, TITLE_MAX } from "../ui.js";

const LONG = "FC2-PPV-5029783 — Sakura-chan goes to the seaside for the very first time, part 2 of 3 (uncensored) [1080p].mp4";

test("long names keep the first 20 characters and the extension", () => {
  assert.equal(shortName(LONG), "FC2-PPV-5029783 — Sa….mp4");
  assert.equal(shortName("a".repeat(40) + ".mkv"), "a".repeat(20) + "….mkv");
});

test("short names are unchanged", () => {
  assert.equal(shortName("movie.mp4"), "movie.mp4");
  // exactly as long as the truncated form would be: nothing to gain
  const edge = "b".repeat(21) + ".mp4";
  assert.equal(shortName(edge), edge);
  assert.equal(shortName(""), "");
});

test("names without an extension, dotfiles and odd suffixes", () => {
  assert.equal(shortName("x".repeat(30)), "x".repeat(20) + "…");
  assert.equal(shortName("." + "y".repeat(30)), "." + "y".repeat(19) + "…");
  // a dot followed by words is not an extension
  assert.equal(shortName("Chapter 1. The beginning of everything"), "Chapter 1. The begin…");
});

test("CJK and emoji are counted as characters, never split", () => {
  const zh = "这是一个非常非常非常非常非常非常非常长的中文文件名字用来测试截断.mp4";
  const s = shortName(zh);
  assert.equal(s, Array.from(zh).slice(0, 20).join("") + "….mp4");
  const emoji = "🎬".repeat(30) + ".webm";
  assert.equal(shortName(emoji), "🎬".repeat(20) + "….webm");
});

test("trailing space before the ellipsis is dropped", () => {
  assert.equal(shortName("abcdefghijklmnopqrs tuvwxyz long name.zip"), "abcdefghijklmnopqrs….zip");
});

test("finished tasks show size, average and peak speed", () => {
  const t = { status: "done", total: 779_200_000, downloaded: 779_200_000, avg_speed: 12.3 * 1024 * 1024, max_speed: 25.1 * 1024 * 1024 };
  assert.equal(statusLine(t), "done · 743.1 MB · avg 12.3 MB/s · peak 25.1 MB/s");
});

test("finished tasks without statistics (older daemons) show only the size", () => {
  assert.equal(statusLine({ status: "done", total: 2048, downloaded: 2048 }), "done · 2.0 KB");
});

test("peak is never below the average", () => {
  assert.deepEqual(speedStats({ avg_speed: 500, max_speed: 0 }), { avg: 500, peak: 500 });
  assert.deepEqual(speedStats({ avg_speed: 500, max_speed: 900 }), { avg: 500, peak: 900 });
  assert.equal(speedText(0), "");
  assert.equal(speedText(1536), "1.5 KB/s");
});

test("running and failed lines", () => {
  assert.equal(statusLine({ status: "running", downloaded: 1024 * 1024, total: 4 * 1024 * 1024, speed: 2048 }), "running · 1.0 MB / 4.0 MB · 2.0 KB/s");
  assert.equal(statusLine({ status: "failed", downloaded: 0, error: "HTTP 403" }), "failed · 0 B · HTTP 403");
  assert.equal(percent({ status: "running", downloaded: 1, total: 4 }), 25);
  assert.equal(percent({ status: "done", downloaded: 0 }), 100);
});

test("version header: match, mismatch, stale daemon, missing host", () => {
  const ok = versionInfo("0.6.1", { ok: true, version: "0.6.1", daemon: "0.6.1" });
  assert.equal(ok.text, "ext v0.6.1 · host v0.6.1");
  assert.equal(ok.warn, false);
  const old = versionInfo("0.6.1", { ok: true, version: "0.5.1" });
  assert.equal(old.warn, true);
  assert.match(old.text, /^⚠ ext v0\.6\.1 · host v0\.5\.1$/);
  assert.match(old.title, /v0\.5\.1.*v0\.6\.1/);
  const daemon = versionInfo("0.6.1", { ok: true, version: "0.6.1", daemon: "0.5.2" });
  assert.equal(daemon.warn, true);
  assert.match(daemon.text, /daemon v0\.5\.2/);
  const none = versionInfo("0.6.1", { ok: false, error: "Specified native messaging host not found." });
  assert.equal(none.text, "ext v0.6.1 · host not installed");
  assert.equal(none.warn, true);
});

test("errors from an old host are explained", () => {
  assert.match(actionError("reveal", { ok: false, error: "bad request: unknown variant `reveal`, expected one of `ping`" }), /not supported by the installed native host/);
  assert.equal(actionError("reveal", { ok: false, error: "file no longer exists: C:\\a.mp4" }), "Could not show the file: file no longer exists: C:\\a.mp4");
});

test("helpers", () => {
  assert.equal(baseName("C:\\Users\\a\\Downloads\\x.mp4"), "x.mp4");
  assert.equal(baseName("/home/a/x.mp4"), "x.mp4");
  assert.equal(showAllLabel("zh-CN"), "显示全部任务");
  assert.equal(showAllLabel("en-US"), "Show all tasks");
});

test("popup list height is capped at 5 rows plus 4 separators", () => {
  const html = readFileSync(new URL("../popup.html", import.meta.url), "utf8");
  const v = (name) => Number(new RegExp(`--${name}:\\s*(\\d+)`).exec(html)[1]);
  assert.equal(v("row-h"), 58);
  assert.equal(v("rows"), 5);
  assert.equal(v("sep"), 1);
  assert.equal(v("row-h") * v("rows") + v("sep") * (v("rows") - 1), 294);
  assert.match(html, /#queue \{ max-height: calc\(var\(--row-h\) \* var\(--rows\) \+ var\(--sep\) \* \(var\(--rows\) - 1\)\); \}/);
});

test("manifest version matches the Rust workspace version", () => {
  const manifest = JSON.parse(readFileSync(new URL("../manifest.json", import.meta.url), "utf8"));
  const cargo = readFileSync(new URL("../../Cargo.toml", import.meta.url), "utf8");
  const ws = /\[workspace\.package\][^[]*?version\s*=\s*"([^"]+)"/.exec(cargo)[1];
  assert.equal(manifest.version, ws);
});

test("a stale host gets the exact fix commands", () => {
  const old = versionInfo("0.6.2", { ok: true, version: "0.5.1", path: "D:\\old\\dl-nmhost.exe" }, "win");
  assert.equal(old.warn, true);
  assert.match(old.title, /native host v0\.5\.1 \(D:\\old\\dl-nmhost\.exe\)/);
  assert.ok(old.title.includes('"%LOCALAPPDATA%\\dl-rs\\dl.exe" stop'));
  assert.ok(old.title.includes('"%LOCALAPPDATA%\\dl-rs\\dl-nmhost.exe" install'));
  assert.match(old.title, /reload the extension/);
  const mac = versionInfo("0.6.2", { ok: true, version: "0.6.1" }, "mac");
  assert.ok(mac.title.includes("dl-nmhost\" install"));
  assert.ok(!mac.title.includes("LOCALAPPDATA"));
  const none = versionInfo("0.6.2", { ok: false, error: "Specified native messaging host not found." }, "win");
  assert.match(none.title, /not found[\s\S]*dl-nmhost\.exe" install/);
  assert.deepEqual(fixCommands(true, "C:\\dl"), ['"C:\\dl\\dl.exe" stop', '"C:\\dl\\dl-nmhost.exe" install']);
});

test("page titles become short, safe file names", () => {
  const title = "【4K60fps】超絶かわいい新人アイドル——初めての撮影会！[限定公開] Vol.2 ".repeat(8) + "...";
  const n = titleFileName(title, "mp4");
  assert.ok(n.endsWith(".mp4"));
  assert.ok(n.length - 4 <= TITLE_MAX, String(n.length));
  assert.ok(!/[. ]\.mp4$/.test(n));
  assert.ok(n.startsWith("【4K60fps】超絶かわいい新人アイドル——初めての撮影会！[限定公開] Vol.2"));
  assert.equal(titleFileName("a\tb\u0000c / d: e?", "mp4"), "a b c _ d_ e_.mp4");
  assert.equal(titleFileName("", "mp4"), "video.mp4");
  assert.equal(titleFileName(" ... ", "m4a"), "video.m4a");
  // emoji (surrogate pairs) are never cut in half
  const e = titleFileName("😀".repeat(100), "webm", 11);
  assert.equal(e, "😀".repeat(5) + ".webm");
});
