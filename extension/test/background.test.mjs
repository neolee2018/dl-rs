// Loads background.js against a fake `chrome` to check the wiring:
// sniffed media never notifies, finished/failed downloads notify once, and a
// service worker restart (fresh module, same storage) does not repeat them.
import { test } from "node:test";
import assert from "node:assert/strict";

let workers = 0; // each boot imports a fresh module instance
const tick = (ms = 20) => new Promise((r) => setTimeout(r, ms));

function event() {
  const fns = [];
  return { addListener: (f) => fns.push(f), fire: (...a) => fns.map((f) => f(...a)), fns };
}

function area(store) {
  return {
    async get(keys) {
      const ks = keys == null ? Object.keys(store) : Array.isArray(keys) ? keys : [keys];
      return Object.fromEntries(ks.filter((k) => k in store).map((k) => [k, structuredClone(store[k])]));
    },
    async set(o) {
      Object.assign(store, structuredClone(o));
    },
    async remove(keys) {
      for (const k of [].concat(keys)) delete store[k];
    },
  };
}

// one "browser profile": storage and the daemon's queue survive worker restarts
function profile() {
  const local = {};
  const session = {};
  const daemon = { tasks: [], calls: [] };
  const created = [];
  async function boot() {
    const ev = {};
    const e = (name) => (ev[name] ??= event());
    globalThis.chrome = {
      storage: { local: area(local), session: area(session) },
      runtime: {
        lastError: undefined,
        sendNativeMessage(_host, msg, cb) {
          daemon.calls.push(msg);
          const reply = msg.action === "list" ? { ok: true, tasks: structuredClone(daemon.tasks) } : { ok: true };
          setTimeout(() => cb(reply), 0);
        },
        onMessage: e("onMessage"),
        onInstalled: e("onInstalled"),
        onStartup: e("onStartup"),
        getURL: (p) => `chrome-extension://id/${p}`,
      },
      webRequest: { onBeforeRequest: e("wr1"), onBeforeSendHeaders: e("wr2"), onHeadersReceived: e("wr3"), onErrorOccurred: e("wr4") },
      downloads: { onCreated: e("dlc"), cancel: async () => {}, erase: async () => {}, download: () => {} },
      cookies: { getAll: async () => [] },
      tabs: { onUpdated: e("tu"), onRemoved: e("tr"), get: async () => ({ title: "t" }), update: async () => {}, create: (o) => created.push(["tab", o.url]) },
      action: { setBadgeText: () => {}, setBadgeBackgroundColor: () => {}, openPopup: async () => {} },
      notifications: { create: (id, o) => created.push([id, o.title]), clear: () => {}, onClicked: e("nc") },
      contextMenus: { create: () => {}, onClicked: e("cm") },
      alarms: { create: () => {}, clear: () => {}, onAlarm: e("alarm") },
    };
    await import(`../background.js?worker=${++workers}`);
    await tick();
    return ev;
  }
  return { local, daemon, created, boot };
}

const task = (id, status, created = Math.floor(Date.now() / 1000)) => ({ id, status, url: `https://x.com/${id}.mp4`, file: `/dl/${id}.mp4`, total: 10, downloaded: 10, created });

function ask(ev, msg) {
  return new Promise((resolve) => ev.onMessage.fire(msg, {}, resolve));
}

test("sniffed media updates the list but raises no notification", async () => {
  const p = profile();
  const ev = await p.boot();
  const before = p.created.length;
  ev.wr3.fire({ tabId: 5, requestId: "r1", url: "https://cdn.x.com/v/master.m3u8", statusCode: 200, responseHeaders: [{ name: "content-type", value: "application/vnd.apple.mpegurl" }] });
  await tick(50);
  const list = await ask(ev, { type: "list", tabId: 5 });
  assert.equal(list.length, 1);
  assert.equal(list[0].kind, "HLS");
  assert.equal(p.created.length, before, "no notification for sniffed media");
});

test("finish and failure notify once, across popup polls and worker restarts", async () => {
  const p = profile();
  p.daemon.tasks = [task(1, "done", 1), task(2, "running"), task(3, "running")];
  let ev = await p.boot(); // first check: history only
  assert.deepEqual(p.created, []);

  p.daemon.tasks = [task(1, "done", 1), task(2, "done"), task(3, "failed")];
  await ask(ev, { type: "queue", action: "list" }); // popup polling
  await tick();
  assert.deepEqual(p.created, [["done:2", "Download finished"], ["failed:3", "Download failed"]]);

  await ask(ev, { type: "queue", action: "list" }); // popup reopened
  ev = await p.boot(); // service worker restarted
  await ask(ev, { type: "queue", action: "list" });
  await tick();
  assert.equal(p.created.length, 2, "no duplicates");

  // clicking the finished one asks the host to reveal that task's file
  ev.nc.fire("done:2");
  await tick();
  assert.deepEqual(p.daemon.calls.at(-1), { action: "reveal", id: 2 });
});

test("the switch turns notifications off, and the old v0.6.0 key migrates", async () => {
  const p = profile();
  p.local.notify = false; // user had switched media bubbles off in v0.6.0
  p.daemon.tasks = [task(1, "running")];
  const ev = await p.boot();
  const s = await ask(ev, { type: "settings" });
  assert.equal(s.notifyDone, false);
  assert.ok(!("notify" in p.local));
  p.daemon.tasks = [task(1, "done")];
  await ask(ev, { type: "queue", action: "list" });
  await tick();
  assert.deepEqual(p.created, []);
  // state still advanced: turning it back on does not replay the old finish
  await ask(ev, { type: "settings", set: { notifyDone: true } });
  await ask(ev, { type: "queue", action: "list" });
  await tick();
  assert.deepEqual(p.created, []);
});
