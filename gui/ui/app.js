// dl-rs window: polls the queue once a second and renders it.
const invoke = (cmd, args) => window.__TAURI__.core.invoke(cmd, args);
const $ = (id) => document.getElementById(id);

const STATUS = { queued: "等待", running: "下载中", paused: "已暂停", done: "完成", failed: "失败" };
let filter = "all";
let tasks = [];

function size(n) {
  if (!n) return "—";
  const u = ["B", "KB", "MB", "GB", "TB"];
  let i = 0;
  while (n >= 1024 && i < u.length - 1) { n /= 1024; i++; }
  return `${n.toFixed(i ? 1 : 0)} ${u[i]}`;
}
const base = (p) => (p || "").split(/[\\/]/).pop();

function eta(t) {
  if (!t.speed || !t.total) return "";
  const s = Math.max(0, (t.total - t.downloaded) / t.speed);
  if (s < 60) return `${Math.round(s)} 秒`;
  if (s < 3600) return `${Math.round(s / 60)} 分钟`;
  return `${(s / 3600).toFixed(1)} 小时`;
}

function showError(e) {
  const box = $("error");
  box.textContent = String(e);
  box.hidden = false;
  clearTimeout(showError.t);
  showError.t = setTimeout(() => (box.hidden = true), 5000);
}

async function act(fn) {
  try { await fn(); await refresh(); } catch (e) { showError(e); }
}

function btn(label, onclick, title) {
  const b = document.createElement("button");
  b.textContent = label;
  if (title) b.title = title;
  b.onclick = (ev) => { ev.stopPropagation(); onclick(); };
  return b;
}

function visible(t) {
  if (filter === "active") return ["queued", "running", "paused"].includes(t.status);
  if (filter === "done") return t.status === "done";
  if (filter === "failed") return t.status === "failed";
  return true;
}

function render() {
  const rows = $("rows");
  rows.textContent = "";
  const list = tasks.filter(visible).sort((a, b) => b.id - a.id);
  $("empty").hidden = list.length > 0;
  const running = tasks.filter((t) => t.status === "running");
  const speed = running.reduce((s, t) => s + (t.speed || 0), 0);
  $("summary").textContent = running.length ? `${running.length} 个下载中 · ${size(speed)}/s` : "";

  for (const t of list) {
    const tr = document.createElement("tr");
    tr.className = t.status;
    const pct = t.status === "done" ? 100 : t.total ? Math.min(100, (t.downloaded * 100) / t.total) : 0;

    const name = document.createElement("td");
    name.innerHTML = `<div class="n"></div><div class="sub"></div>`;
    name.firstChild.textContent = base(t.file) || t.url;
    name.lastChild.textContent = t.error ? t.error : t.url;
    name.title = t.file || t.url;
    if (t.kind && t.kind !== "file") name.firstChild.textContent += `  [${t.kind.toUpperCase()}]`;

    const sz = document.createElement("td");
    sz.textContent = t.total ? size(t.total) : size(t.downloaded);

    const prog = document.createElement("td");
    prog.innerHTML = `<div class="bar"><i></i></div><div class="pct"></div>`;
    prog.querySelector("i").style.width = `${pct}%`;
    prog.querySelector(".pct").textContent = t.total ? `${pct.toFixed(1)}%  ${size(t.downloaded)}` : size(t.downloaded);

    const sp = document.createElement("td");
    sp.textContent = t.status === "running" ? `${size(t.speed)}/s` : "";
    if (t.status === "done" && t.avg_speed) {
      sp.innerHTML = `<div></div><div class="sub"></div>`;
      sp.firstChild.textContent = `平均 ${size(t.avg_speed)}/s`;
      sp.lastChild.textContent = `最高 ${size(t.max_speed)}/s`;
      sp.title = `用时 ${t.active_secs} 秒`;
    }
    if (t.status === "running" && eta(t)) sp.title = `剩余 ${eta(t)}`;

    const st = document.createElement("td");
    st.className = "status";
    st.textContent = STATUS[t.status] || t.status;
    if (t.status === "running" && t.connections) st.textContent += ` · ${t.connections} 连接`;

    const a = document.createElement("td");
    a.className = "act";
    if (t.status === "running" || t.status === "queued") a.append(btn("暂停", () => act(() => invoke("pause", { id: t.id }))));
    if (t.status === "paused" || t.status === "failed") a.append(btn("继续", () => act(() => invoke("resume", { id: t.id }))));
    if (t.status === "done" && t.file) {
      a.append(btn("打开", () => act(() => invoke("open_path", { path: t.file, reveal: false }))));
      a.append(btn("📁", () => act(() => invoke("open_path", { path: t.file, reveal: true })), "在文件夹中显示"));
    }
    a.append(btn("✕", () => {
      const del = t.status !== "done" && confirm("同时删除未完成的文件？");
      act(() => invoke("remove", { id: t.id, deleteFile: del }));
    }, "移除"));
    if (t.status === "done" && t.file) tr.ondblclick = () => act(() => invoke("open_path", { path: t.file, reveal: false }));

    tr.append(name, sz, prog, sp, st, a);
    rows.append(tr);
  }
}

// a short note when a download finishes while the window is open
let seenDone = null;
function toast(text) {
  const box = $("toast");
  box.textContent = text;
  box.hidden = false;
  clearTimeout(toast.t);
  toast.t = setTimeout(() => (box.hidden = true), 4000);
}

async function refresh() {
  try {
    tasks = await invoke("list");
    const done = new Set(tasks.filter((t) => t.status === "done").map((t) => t.id));
    if (seenDone) {
      for (const t of tasks) if (done.has(t.id) && !seenDone.has(t.id)) toast(`下载完成：${base(t.file)}`);
    }
    seenDone = done;
    render();
  } catch (e) {
    showError(e);
  }
}

$("add").onsubmit = (ev) => {
  ev.preventDefault();
  const url = $("url").value.trim();
  if (!/^https?:\/\//i.test(url)) return showError("请输入 http(s) 链接");
  act(async () => {
    await invoke("add", { url, kind: $("kind").value, filename: null, dir: null, connections: null });
    $("url").value = "";
  });
};

for (const b of document.querySelectorAll("#filters [data-f]")) {
  b.onclick = () => {
    filter = b.dataset.f;
    document.querySelectorAll("#filters [data-f]").forEach((x) => x.classList.toggle("on", x === b));
    render();
  };
}
$("clear").onclick = () => {
  if (confirm("清空已完成和失败的下载记录？文件不会被删除。")) act(() => invoke("clear"));
};

// settings
$("settings-btn").onclick = async () => {
  try {
    const s = await invoke("get_settings");
    $("s-dir").value = s.default_dir || "";
    $("s-max").value = s.max_active || 3;
    $("s-conn").value = s.connections || 8;
    $("ext-dir").textContent = await invoke("extension_dir");
    $("ver").textContent = "v" + (await invoke("version"));
    $("bridge-msg").textContent = "";
    $("settings").showModal();
  } catch (e) { showError(e); }
};
$("s-browse").onclick = async () => {
  const p = await invoke("pick_dir", { start: $("s-dir").value.trim() || null });
  if (p) $("s-dir").value = p;
};
// save: the queue checks the folder is a full, writable path; keep the
// dialog open with the reason when it is not
$("settings").addEventListener("close", async () => {
  if ($("settings").returnValue !== "save") return;
  try {
    await invoke("set_settings", {
      settings: { default_dir: $("s-dir").value.trim(), max_active: Number($("s-max").value), connections: Number($("s-conn").value) },
    });
    $("s-msg").textContent = "";
  } catch (e) {
    $("s-msg").textContent = "没有保存：" + e;
    $("settings").showModal();
  }
});
$("bridge").onclick = async () => {
  try { $("bridge-msg").textContent = "已注册：" + (await invoke("install_browser_bridge")).split("\n")[0]; }
  catch (e) { $("bridge-msg").textContent = "失败：" + e; }
};

// paste a link anywhere to start adding it
document.addEventListener("paste", (ev) => {
  if (document.activeElement === $("url")) return;
  const t = (ev.clipboardData || window.clipboardData).getData("text").trim();
  if (/^https?:\/\//i.test(t)) { $("url").value = t; $("url").focus(); }
});

refresh();
setInterval(refresh, 1000);
