// dl-rs extension service worker.
//  1. takes over browser downloads and hands them to dl via Native Messaging
//  2. sniffs media responses per tab (video/audio files, HLS/DASH manifests,
//     YouTube googlevideo streams) and lists them in the popup

import { classify } from "./media.js";

const HOST = "com.neolee.dl";
const DEFAULTS = { takeover: true, minTakeover: 1024 * 1024, connections: 8, minMedia: 512 * 1024 };
const methods = new Map(); // requestId -> method
const bypass = new Set(); // URLs the user wants the browser to handle

async function settings() {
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

export async function sendToDl({ url, referrer, filename, kind }) {
  const s = await settings();
  return native({
    action: "download",
    url,
    kind: kind || "file",
    referrer: referrer || "",
    filename: filename || "",
    cookies: await cookieHeader(url),
    userAgent: navigator.userAgent,
    connections: s.connections,
  });
}

// ------------------------------------------------------------ takeover

chrome.downloads.onCreated.addListener(async (item) => {
  const s = await settings();
  const url = item.finalUrl || item.url;
  if (!s.takeover || !/^https?:/i.test(url) || item.state !== "in_progress") return;
  if (bypass.has(url)) {
    bypass.delete(url);
    return;
  }
  if (item.totalBytes > 0 && item.totalBytes < s.minTakeover) return;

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

chrome.webRequest.onHeadersReceived.addListener(
  (d) => {
    if (d.tabId < 0) return;
    const method = methods.get(d.requestId) || "GET";
    methods.delete(d.requestId);
    record(d.tabId, { ...d, method });
  },
  FILTER,
  ["responseHeaders"]
);

chrome.webRequest.onErrorOccurred.addListener((d) => methods.delete(d.requestId), FILTER);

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
    } else {
      list.push({ ...item, hits: 1, seen: Date.now() });
    }
    await chrome.storage.session.set({ [k]: list });
    chrome.action.setBadgeText({ tabId, text: String(list.length) });
    chrome.action.setBadgeBackgroundColor({ tabId, color: "#2563eb" });
  });
  return queue;
}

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
      reply(await native({ action: msg.action, id: msg.id, delete: msg.delete }));
    } else if (msg.type === "settings") {
      if (msg.set) await chrome.storage.local.set(msg.set);
      reply(await settings());
    }
  })();
  return true; // async reply
});

chrome.runtime.onInstalled.addListener(() => {
  chrome.contextMenus.create({ id: "dl-link", title: "Download with dl-rs", contexts: ["link", "video", "audio"] });
});

chrome.contextMenus.onClicked.addListener((info, tab) => {
  const url = info.linkUrl || info.srcUrl;
  if (url) sendToDl({ url, referrer: tab?.url });
});
