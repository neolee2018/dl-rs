// All tasks in a full page. Same data source as the popup: the background
// worker forwards { type: "queue" } to the native host, which asks the daemon.
import { humanSize } from "./media.js";
import { baseName, speedStats, speedText, percent, versionInfo, actionError, showAllLabel } from "./ui.js";

const $ = (id) => document.getElementById(id);
const send = (msg) => chrome.runtime.sendMessage(msg);
const body = $("rows");
const rows = new Map(); // id -> { sig, tr }
document.title = `dl-rs · ${showAllLabel(navigator.language)}`;

const platform = chrome.runtime.getPlatformInfo().then((p) => p.os).catch(() => "win");
send({ type: "ping" }).then(async (r) => {
  const v = versionInfo(chrome.runtime.getManifest().version, r, await platform);
  $("host").textContent = v.text;
  $("host").title = v.title;
  $("host").className = v.warn ? "bad" : "";
});

function td(cls, ...kids) {
  const c = document.createElement("td");
  if (cls) c.className = cls;
  c.append(...kids);
  return c;
}
function el(tag, cls, text) {
  const e = document.createElement(tag);
  if (cls) e.className = cls;
  if (text !== undefined) e.textContent = text;
  return e;
}
function button(label, title, fn) {
  const b = el("button", "", label);
  b.title = title;
  b.onclick = fn;
  return b;
}

function row(t) {
  const tr = document.createElement("tr");
  const name = el("div", "n", baseName(t.file) || t.url);
  const url = el("div", "u", t.url);
  url.title = t.url;
  const nameCell = td("name", name, url);
  if (t.file) name.title = t.file;
  if (t.error) nameCell.append(el("div", "err", t.error));

  const size = t.total ? (t.status === "done" ? humanSize(t.total) : `${humanSize(t.downloaded) || "0 B"} / ${humanSize(t.total)}`) : humanSize(t.downloaded) || "—";
  const { avg, peak } = speedStats(t);
  const live = t.status === "running" && t.speed ? ` (now ${speedText(t.speed)})` : "";

  const bar = el("div", `bar ${t.status}`);
  bar.append(el("i"));
  bar.firstChild.style.width = `${percent(t)}%`;
  const prog = td("num", bar, el("span", "pct", `${percent(t).toFixed(t.status === "done" ? 0 : 1)}%`));

  const acts = td("act");
  if (t.status === "running" || t.status === "queued") acts.append(button("Pause", "Pause", () => act("pause", t.id)));
  if (t.status === "paused" || t.status === "failed") acts.append(button("Resume", "Resume", () => act("resume", t.id)));
  if (t.status === "done" && t.file) acts.append(" ", button("📁", "Show in folder", () => act("reveal", t.id)));
  acts.append(" ", button("✕", "Remove from the list (the file stays on disk)", () => act("remove", t.id)));

  tr.append(nameCell, td("", el("span", `st ${t.status}`, t.status)), td("num", size + live), td("num", speedText(avg) || "—"), td("num", speedText(peak) || "—"), prog, acts);
  return tr;
}

async function refresh() {
  const r = await send({ type: "queue", action: "list" });
  const tasks = (r.tasks || []).slice().reverse();
  $("count").textContent = r.ok ? `${tasks.length} task${tasks.length === 1 ? "" : "s"}` : "";
  if (!r.ok || !tasks.length) {
    rows.clear();
    body.textContent = "";
    const tr = el("tr");
    const c = td("empty", r.ok ? "Nothing in the queue." : "Queue unavailable: " + (r.error || ""));
    c.colSpan = 7;
    tr.append(c);
    tr.dataset.empty = "1";
    body.append(tr);
    return;
  }
  body.querySelector("tr[data-empty]")?.remove();
  const seen = new Set();
  let prev = null;
  for (const t of tasks) {
    seen.add(t.id);
    const sig = JSON.stringify([t.status, t.file, t.url, t.total, t.downloaded, t.speed, t.error, t.avg_speed, t.max_speed]);
    let e = rows.get(t.id);
    if (!e || e.sig !== sig) {
      const tr = row(t);
      if (e) e.tr.replaceWith(tr);
      e = { sig, tr };
      rows.set(t.id, e);
    }
    const want = prev ? prev.nextSibling : body.firstChild;
    if (want !== e.tr) body.insertBefore(e.tr, want);
    prev = e.tr;
  }
  for (const [id, e] of rows) {
    if (!seen.has(id)) {
      e.tr.remove();
      rows.delete(id);
    }
  }
}

async function act(action, id) {
  const r = await send({ type: "queue", action, id });
  $("msg").textContent = r && r.ok ? "" : actionError(action, r);
  refresh();
}
$("clear-all").onclick = () => act("clear");

refresh();
setInterval(refresh, 1000);
