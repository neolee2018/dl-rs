import { humanSize } from "./media.js";

const $ = (id) => document.getElementById(id);
const send = (msg) => chrome.runtime.sendMessage(msg);

const [tab] = await chrome.tabs.query({ active: true, currentWindow: true });

send({ type: "ping" }).then((r) => {
  $("host").textContent = r.ok ? `host v${r.version}` : "host not installed";
  $("host").className = r.ok ? "ok" : "bad";
  if (!r.ok) $("host").title = r.error || "";
});

send({ type: "settings" }).then((s) => ($("takeover").checked = s.takeover));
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
  meta.firstChild.textContent = `${label} ${humanSize(it.size)}`;
  meta.lastChild.textContent = it.sabr ? `${it.mime || "UMP"} · streamed by the player (SABR)` : `${it.mime || ""} · ${it.url || ""}`;
  const btn = document.createElement("button");
  btn.textContent = "Download";
  btn.disabled = !it.url || it.sabr || it.kind === "HDS";
  if (btn.disabled) btn.title = "This stream is negotiated by the player and is not a downloadable file URL";
  btn.onclick = async () => {
    btn.disabled = true;
    const ext = (it.mime || "").includes("audio") ? "m4a" : (it.mime || "").includes("webm") ? "webm" : "mp4";
    const name = it.kind === "YouTube" || it.kind === "Video" || it.kind === "Audio" ? `${(tab.title || "video").replace(/[\\/:*?"<>|]/g, "_")}.${ext}` : "";
    const kind = it.kind === "HLS" ? "hls" : it.kind === "DASH" ? "dash" : "file";
    const base = (tab.title || "video").replace(/[\\/:*?"<>|]/g, "_");
    const r = await send({ type: "download", url: it.url, referrer: tab.url, filename: kind === "file" ? name : `${base}.mp4`, kind, headers: it.headers });
    btn.textContent = r.ok ? "Sent" : "Failed";
    if (!r.ok) btn.title = r.error || "";
  };
  li.append(meta, btn);
  ul.append(li);
}

// ---------------------------------------------------------------- queue
const q = $("queue");
const pct = (t) => (t.total ? Math.min(100, (t.downloaded * 100) / t.total) : 0);
const base = (p) => (p || "").split(/[\\/]/).pop();

function button(label, fn) {
  const b = document.createElement("button");
  b.className = "ghost";
  b.textContent = label;
  b.onclick = fn;
  return b;
}

async function refresh() {
  const r = await send({ type: "queue", action: "list" });
  q.textContent = "";
  const tasks = (r.tasks || []).slice().reverse();
  if (!r.ok || !tasks.length) {
    const d = document.createElement("div");
    d.className = "empty";
    d.textContent = r.ok ? "Nothing in the queue." : "Queue unavailable: " + (r.error || "");
    q.append(d);
    return;
  }
  for (const t of tasks.slice(0, 20)) {
    const li = document.createElement("li");
    const meta = document.createElement("div");
    meta.className = "meta";
    const title = document.createElement("div");
    title.className = "kind";
    title.textContent = base(t.file) || t.url;
    const sub = document.createElement("div");
    sub.className = "sub";
    const speed = t.speed ? ` · ${humanSize(t.speed)}/s` : "";
    sub.textContent = `${t.status} · ${humanSize(t.downloaded)}${t.total ? " / " + humanSize(t.total) : ""}${speed}${t.error ? " · " + t.error : ""}`;
    const bar = document.createElement("div");
    bar.className = `bar ${t.status}`;
    bar.innerHTML = "<i></i>";
    bar.firstChild.style.width = `${t.status === "done" ? 100 : pct(t)}%`;
    meta.append(title, sub, bar);
    li.append(meta);
    if (t.status === "running" || t.status === "queued") li.append(button("Pause", () => act("pause", t.id)));
    if (t.status === "paused" || t.status === "failed") li.append(button("Resume", () => act("resume", t.id)));
    li.append(button("✕", () => act("remove", t.id)));
    q.append(li);
  }
}

async function act(action, id) {
  await send({ type: "queue", action, id });
  refresh();
}

refresh();
setInterval(refresh, 1000);
