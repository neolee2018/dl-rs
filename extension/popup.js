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
  btn.disabled = !it.url || it.sabr;
  if (btn.disabled) btn.title = "This stream is negotiated by the player and is not a downloadable file URL";
  btn.onclick = async () => {
    btn.disabled = true;
    const ext = (it.mime || "").includes("audio") ? "m4a" : (it.mime || "").includes("webm") ? "webm" : "mp4";
    const name = it.kind === "YouTube" || it.kind === "Video" || it.kind === "Audio" ? `${(tab.title || "video").replace(/[\\/:*?"<>|]/g, "_")}.${ext}` : "";
    const r = await send({ type: "download", url: it.url, referrer: tab.url, filename: name });
    btn.textContent = r.ok ? "Sent" : "Failed";
    if (!r.ok) btn.title = r.error || "";
  };
  li.append(meta, btn);
  ul.append(li);
}
