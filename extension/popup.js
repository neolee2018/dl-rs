import { humanSize, extOf, hlsEstimate, dashEstimate, clock } from "./media.js";
import { baseName, shortName, statusLine, percent, versionInfo, actionError, showAllLabel, titleFileName } from "./ui.js";

const $ = (id) => document.getElementById(id);
const send = (msg) => chrome.runtime.sendMessage(msg);

const [tab] = await chrome.tabs.query({ active: true, currentWindow: true });

// extension version from the manifest, host (and daemon) version from the
// native host itself, so a stale install shows up instead of hiding
const platform = chrome.runtime.getPlatformInfo().then((p) => p.os).catch(() => "win");
send({ type: "ping" }).then(async (r) => {
  const v = versionInfo(chrome.runtime.getManifest().version, r, await platform);
  $("host").textContent = v.text;
  $("host").title = v.title;
  $("host").className = v.warn ? "bad" : "ok";
});

send({ type: "settings" }).then((s) => {
  $("takeover").checked = s.takeover;
  $("notify-done").checked = s.notifyDone !== false;
});
$("notify-done").onchange = (e) => send({ type: "settings", set: { notifyDone: e.target.checked } });
$("takeover").onchange = (e) => send({ type: "settings", set: { takeover: e.target.checked } });

// let the parser (yt-dlp or the built-in one) find the video on this page
$("page-dl").disabled = !/^https?:/i.test(tab.url || "");
$("page-dl").onclick = async () => {
  $("page-dl").disabled = true;
  const r = await send({ type: "download", url: tab.url, referrer: tab.url, kind: "page" });
  $("page-msg").textContent = r.ok ? "added to the queue" : r.error || "failed";
};

const items = await send({ type: "list", tabId: tab.id });
const ul = $("list");
if (!items.length) {
  ul.innerHTML = '<div class="empty">No media detected on this page yet. Start playing the video, then reopen.</div>';
}
for (const it of items) {
  const li = document.createElement("li");
  const meta = document.createElement("div");
  meta.className = "meta";
  const label = it.kind === "YouTube" ? `YouTube itag ${it.itag ?? "?"}` : it.kind;
  meta.innerHTML = `<div class="kind"></div><div class="sub"></div>`;
  const ext = extOf(it);
  const head = `${label}${ext ? " · ." + ext : ""}`;
  meta.firstChild.textContent = it.size ? `${head} · ${humanSize(it.size)}` : head;
  if ((it.kind === "HLS" || it.kind === "DASH") && it.url) {
    meta.firstChild.textContent = `${head} · size…`;
    estimate(it).then((e) => {
      const parts = [head];
      parts.push(e.size ? `${e.exact ? "" : "≈ "}${humanSize(e.size)}` : "size unknown");
      if (e.height) parts.push(`${e.height}p`);
      if (e.duration) parts.push(clock(e.duration));
      meta.firstChild.textContent = parts.join(" · ");
    });
  }
  meta.lastChild.textContent = it.sabr ? `${it.mime || "UMP"} · streamed by the player (SABR)` : `${it.mime || ""} · ${it.url || ""}`;
  const btn = document.createElement("button");
  btn.textContent = "Download";
  btn.disabled = !it.url || it.sabr || it.kind === "HDS";
  if (btn.disabled) btn.title = "This stream is negotiated by the player and is not a downloadable file URL";
  btn.onclick = async () => {
    btn.disabled = true;
    const ext = (it.mime || "").includes("audio") ? "m4a" : (it.mime || "").includes("webm") ? "webm" : "mp4";
    // page titles can run to hundreds of characters; keep names short
    // and free of characters Windows refuses (the daemon checks again)
    const name = it.kind === "YouTube" || it.kind === "Video" || it.kind === "Audio" ? titleFileName(tab.title, ext) : "";
    const kind = it.kind === "HLS" ? "hls" : it.kind === "DASH" ? "dash" : "file";
    const r = await send({ type: "download", url: it.url, referrer: tab.url, filename: kind === "file" ? name : titleFileName(tab.title, "mp4"), kind, headers: it.headers });
    btn.textContent = r.ok ? "Sent" : "Failed";
    if (!r.ok) btn.title = r.error || "";
  };
  li.append(meta, btn);
  ul.append(li);
}

// stream size: fetch the playlist the player used (with the site's cookies)
async function estimate(it) {
  const fetchText = async (u) => {
    const r = await fetch(u, { credentials: "include" });
    if (!r.ok) throw new Error(`HTTP ${r.status}`);
    return r.text();
  };
  const headSize = async (u) => {
    const r = await fetch(u, { method: "GET", headers: { Range: "bytes=0-0" }, credentials: "include" });
    const cr = r.headers.get("content-range");
    r.body?.cancel();
    return cr ? Number(cr.split("/")[1]) || 0 : Number(r.headers.get("content-length") || 0);
  };
  try {
    const text = await fetchText(it.url);
    return it.kind === "DASH" ? dashEstimate(text) : await hlsEstimate(text, it.url, fetchText, headSize);
  } catch {
    return { size: 0 };
  }
}

// ---------------------------------------------------------------- queue
const q = $("queue");
const rows = new Map(); // task id -> { sig, li }

function button(label, title, fn) {
  const b = document.createElement("button");
  b.className = "ghost";
  b.textContent = label;
  b.title = title;
  b.onclick = fn;
  return b;
}

function row(t) {
  const li = document.createElement("li");
  const meta = document.createElement("div");
  meta.className = "meta";
  const title = document.createElement("div");
  title.className = "kind";
  const full = baseName(t.file) || t.url;
  title.textContent = shortName(full);
  title.title = full;
  const sub = document.createElement("div");
  sub.className = "sub";
  sub.textContent = statusLine(t);
  sub.title = t.error || sub.textContent;
  const bar = document.createElement("div");
  bar.className = `bar ${t.status}`;
  bar.innerHTML = "<i></i>";
  bar.firstChild.style.width = `${percent(t)}%`;
  meta.append(title, sub, bar);
  li.append(meta);
  if (t.status === "running" || t.status === "queued") li.append(button("Pause", "Pause", () => act("pause", t.id)));
  if (t.status === "paused" || t.status === "failed") li.append(button("Resume", "Resume", () => act("resume", t.id)));
  if (t.status === "done" && t.file) li.append(button("📁", "Show in folder", () => act("reveal", t.id)));
  li.append(button("✕", "Remove from the list (the file stays on disk)", () => act("remove", t.id)));
  return li;
}

async function refresh() {
  const r = await send({ type: "queue", action: "list" });
  const tasks = (r.tasks || []).slice().reverse();
  if (!r.ok || !tasks.length) {
    rows.clear();
    q.textContent = "";
    const d = document.createElement("div");
    d.className = "empty";
    d.textContent = r.ok ? "Nothing in the queue." : "Queue unavailable: " + (r.error || "");
    q.append(d);
    return;
  }
  // update rows in place: rebuilding the list every second would reset the
  // scroll position and close tooltips
  q.querySelector(".empty")?.remove();
  const seen = new Set();
  let prev = null;
  for (const t of tasks.slice(0, 200)) {
    seen.add(t.id);
    const sig = JSON.stringify([t.status, t.file, t.url, t.total, t.downloaded, t.speed, t.error, t.avg_speed, t.max_speed]);
    let e = rows.get(t.id);
    if (!e || e.sig !== sig) {
      const li = row(t);
      if (e) e.li.replaceWith(li);
      e = { sig, li };
      rows.set(t.id, e);
    }
    const want = prev ? prev.nextSibling : q.firstChild;
    if (want !== e.li) q.insertBefore(e.li, want);
    prev = e.li;
  }
  for (const [id, e] of rows) {
    if (!seen.has(id)) {
      e.li.remove();
      rows.delete(id);
    }
  }
}

$("clear-all").onclick = () => act("clear");
$("show-all").textContent = showAllLabel(navigator.language);
$("show-all").onclick = () => chrome.tabs.create({ url: chrome.runtime.getURL("tasks.html") });

async function act(action, id) {
  const r = await send({ type: "queue", action, id });
  $("msg").textContent = r && r.ok ? "" : actionError(action, r);
  refresh();
}

refresh();
setInterval(refresh, 1000);
