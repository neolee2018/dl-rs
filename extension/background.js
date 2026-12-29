// dl-rs extension service worker.
//  1. takes over browser downloads and hands them to dl via Native Messaging
//  2. sniffs media responses per tab (video/audio files, HLS/DASH manifests,
//     YouTube googlevideo streams) and lists them in the popup (badge only,
//     no notification)
//  3. notifies when a queue task finishes or fails (notify.js)

import { classify, replayable } from "./media.js";
import { STATE_KEY, diffTasks, hasActive, migrateSettings, notificationsFor, clickAction } from "./notify.js";

const HOST = "com.neolee.dl";
const DEFAULTS = { takeover: true, notifyDone: true, minTakeover: 1024 * 1024, connections: 8, minMedia: 512 * 1024 };
const methods = new Map(); // requestId -> method
const sent = new Map(); // requestId -> request headers worth replaying
const bypass = new Set(); // URLs the user wants the browser to handle

let migrated = null;
async function settings() {
  // v0.6.0 "notify" (media found) -> v0.6.1 "notifyDone" (finished/failed)
  migrated ??= (async () => {
    const m = migrateSettings(await chrome.storage.local.get(["notify", "notifyDone"]));
    if (m) {
      if (Object.keys(m.set).length) await chrome.storage.local.set(m.set);
      await chrome.storage.local.remove(m.remove);
    }
  })().catch(() => {});
  await migrated;
  return { ...DEFAULTS, ...(await chrome.storage.local.get(Object.keys(DEFAULTS))) };
}

// ------------------------------------------------------------ native host

function native(msg) {
  return new Promise((resolve) => {
    try {
      chrome.runtime.sendNativeMessage(HOST, msg, (reply) => {
        if (chrome.runtime.lastError) resolve({ ok: false, error: chrome.runtime.lastError.message });
        else resolve(reply || { ok: false, error: "no reply" });
      });
    } catch (e) {
      resolve({ ok: false, error: String(e) });
    }
  });
}

async function cookieHeader(url) {
  try {
    const list = await chrome.cookies.getAll({ url });
    return list.map((c) => `${c.name}=${c.value}`).join("; ");
  } catch {
    return "";
  }
}

export async function sendToDl({ url, referrer, filename, kind, headers }) {
  const s = await settings();
  const r = await native({
    action: "download",
    url,
    // "auto" lets the queue recognise .m3u8 / .mpd links as streams
    kind: kind || "auto",
    referrer: referrer || "",
    filename: filename || "",
    cookies: await cookieHeader(url),
    headers: Array.isArray(headers) ? headers : [],
    userAgent: navigator.userAgent,
    connections: s.connections,
  });
  if (r.ok) watch();
  return r;
}

// ------------------------------------------------------------ takeover

const DOWNLOAD_EXT = /\.(zip|7z|rar|gz|tgz|xz|bz2|zst|tar|iso|img|dmg|pkg|exe|msi|msix|appx|apk|deb|rpm|appimage|bin|mp4|mkv|avi|mov|webm|flv|m4v|mp3|flac|wav|m4a|aac|ogg|pdf|epub)$/i;
export function looksLikeDownload(name) {
  const base = String(name || "").split(/[?#]/)[0].split(/[\\/]/).pop();
  return DOWNLOAD_EXT.test(base);
}

// URLs recently requested with a body (form POST etc.)
const posted = new Map(); // url -> time
function wasPosted(url) {
  const t = posted.get(url);
  return t !== undefined && Date.now() - t < 120000;
}
chrome.webRequest.onBeforeRequest.addListener(
  (d) => {
    if (d.method && d.method !== "GET") {
      posted.set(d.url, Date.now());
      if (posted.size > 200) posted.delete(posted.keys().next().value);
    }
  },
  { urls: ["<all_urls>"], types: ["main_frame", "sub_frame", "other"] }
);

chrome.downloads.onCreated.addListener(async (item) => {
  const s = await settings();
  const url = item.finalUrl || item.url;
  if (!s.takeover || !/^https?:/i.test(url) || item.state !== "in_progress") return;
  if (bypass.has(url)) {
    bypass.delete(url);
    return;
  }
  // a form POST cannot be replayed as a GET: leave it to the browser
  if (wasPosted(item.url) || wasPosted(url)) return;
  if (item.totalBytes > 0 && item.totalBytes < s.minTakeover) return;
  // unknown size: only take over things that look like real downloads
  if (item.totalBytes <= 0 && !looksLikeDownload(item.filename || url)) return;

  await chrome.downloads.cancel(item.id).catch(() => {});
  await chrome.downloads.erase({ id: item.id }).catch(() => {});
  const name = (item.filename || "").split(/[\\/]/).pop();
  const r = await sendToDl({ url, referrer: item.referrer, filename: name });
  if (!r.ok) {
    // host missing or failed: give the download back to the browser
    console.warn("dl-rs: native host failed, falling back", r.error);
    bypass.add(url);
    chrome.downloads.download({ url });
  }
});

// ------------------------------------------------------------ sniffing

const FILTER = { urls: ["<all_urls>"], types: ["media", "xmlhttprequest", "other", "object"] };

chrome.webRequest.onBeforeRequest.addListener(
  (d) => {
    if (d.tabId >= 0) methods.set(d.requestId, d.method);
  },
  FILTER
);

// what the player sent: Origin, Referer, Authorization and site X-* headers
chrome.webRequest.onBeforeSendHeaders.addListener(
  (d) => {
    if (d.tabId >= 0) {
      const h = replayable(d.requestHeaders);
      if (h.length) sent.set(d.requestId, h);
    }
  },
  FILTER,
  ["requestHeaders", "extraHeaders"]
);

chrome.webRequest.onHeadersReceived.addListener(
  (d) => {
    if (d.tabId < 0) return;
    const method = methods.get(d.requestId) || "GET";
    const headers = sent.get(d.requestId);
    methods.delete(d.requestId);
    sent.delete(d.requestId);
    record(d.tabId, { ...d, method, headers });
  },
  FILTER,
  ["responseHeaders"]
);

chrome.webRequest.onErrorOccurred.addListener((d) => {
  methods.delete(d.requestId);
  sent.delete(d.requestId);
}, FILTER);

const tabKey = (tabId) => `tab:${tabId}`;
let queue = Promise.resolve();

async function record(tabId, details) {
  const s = await settings();
  const item = classify(details, s.minMedia);
  if (!item) return;
  // serialise storage updates per worker
  queue = queue.then(async () => {
    const k = tabKey(tabId);
    const list = (await chrome.storage.session.get(k))[k] || [];
    const old = list.find((x) => x.key === item.key);
    if (old) {
      old.hits = (old.hits || 1) + 1;
      old.size = Math.max(old.size || 0, item.size || 0);
      if (item.url) old.url = item.url;
      if (item.headers) old.headers = item.headers;
    } else {
      list.push({ ...item, hits: 1, seen: Date.now() });
    }
    await chrome.storage.session.set({ [k]: list });
    chrome.action.setBadgeText({ tabId, text: String(list.length) });
    chrome.action.setBadgeBackgroundColor({ tabId, color: "#2563eb" });
  });
  return queue;
}

// ------------------------------------------------------------ notifications
// Sniffed media raises no notification (badge + popup list only). A bubble
// appears when a download finishes or fails, once per task transition; the
// last status of every task is kept in chrome.storage.local (notify.js).

const ALARM = "dl-watch";
let checking = Promise.resolve();
let fastTimer = null;

// compare a queue listing with the stored state and notify what changed;
// serialised so the popup's polling and the watcher never race
function checkTasks(tasks) {
  checking = checking
    .then(async () => {
      const state = (await chrome.storage.local.get(STATE_KEY))[STATE_KEY];
      const { notes, state: next } = diffTasks(tasks, state);
      await chrome.storage.local.set({ [STATE_KEY]: next });
      if (!notes.length || (await settings()).notifyDone === false) return;
      for (const n of notificationsFor(notes, navigator.language)) chrome.notifications.create(n.id, n.options);
    })
    .catch((e) => console.warn("dl-rs: notify check failed", e));
  return checking;
}

// poll the queue while something is queued or running: every 4 s while the
// worker is alive, plus a 30 s alarm that wakes it up again if it was stopped
async function poll() {
  clearTimeout(fastTimer);
  fastTimer = null;
  const r = await native({ action: "list" });
  if (!r.ok) return; // host/daemon unavailable: keep the state, try later
  await checkTasks(r.tasks || []);
  if (hasActive(r.tasks)) {
    fastTimer = setTimeout(poll, 4000);
    chrome.alarms?.create(ALARM, { periodInMinutes: 0.5 });
  } else {
    chrome.alarms?.clear(ALARM);
  }
}
function watch() {
  if (!fastTimer) fastTimer = setTimeout(poll, 1500);
}
chrome.alarms?.onAlarm.addListener((a) => {
  if (a.name === ALARM) poll();
});
chrome.runtime.onStartup.addListener(() => poll());
poll(); // worker (re)start: catch up on anything that ended while it slept

chrome.notifications.onClicked.addListener(async (id) => {
  const act = clickAction(id);
  if (!act) return;
  chrome.notifications.clear(id);
  if (act.reveal !== undefined) {
    const r = await native({ action: "reveal", id: act.reveal });
    if (r.ok) return;
  }
  chrome.tabs.create({ url: chrome.runtime.getURL("tasks.html") });
});

chrome.tabs.onUpdated.addListener((tabId, info) => {
  if (info.status === "loading" && info.url) {
    chrome.storage.session.remove(tabKey(tabId));
    chrome.action.setBadgeText({ tabId, text: "" });
  }
});
chrome.tabs.onRemoved.addListener((tabId) => chrome.storage.session.remove(tabKey(tabId)));

// ------------------------------------------------------------ popup + menu

chrome.runtime.onMessage.addListener((msg, _sender, reply) => {
  (async () => {
    if (msg.type === "list") {
      const k = tabKey(msg.tabId);
      reply((await chrome.storage.session.get(k))[k] || []);
    } else if (msg.type === "download") {
      reply(await sendToDl(msg));
    } else if (msg.type === "ping") {
      reply(await native({ action: "ping" }));
    } else if (msg.type === "queue") {
      // list / pause / resume / remove / clear on the daemon
      const r = await native({ action: msg.action, id: msg.id, delete: msg.delete });
      if (msg.action === "list" && r.ok) {
        checkTasks(r.tasks || []);
        if (hasActive(r.tasks)) watch();
      }
      reply(r);
    } else if (msg.type === "settings") {
      if (msg.set) await chrome.storage.local.set(msg.set);
      reply(await settings());
    }
  })();
  return true; // async reply
});

chrome.runtime.onInstalled.addListener(() => {
  chrome.contextMenus.create({ id: "dl-link", title: "Download with dl-rs", contexts: ["link", "video", "audio"] });
  chrome.contextMenus.create({ id: "dl-page", title: "Download this page's video with dl-rs", contexts: ["page"] });
});

chrome.contextMenus.onClicked.addListener((info, tab) => {
  if (info.menuItemId === "dl-page") {
    if (tab?.url) sendToDl({ url: tab.url, referrer: tab.url, kind: "page" });
    return;
  }
  const url = info.linkUrl || info.srcUrl;
  // a blob: video has no fetchable URL; parse the page instead
  if (url && /^blob:/i.test(url) && tab?.url) return void sendToDl({ url: tab.url, referrer: tab.url, kind: "page" });
  if (url) sendToDl({ url, referrer: tab?.url });
});
