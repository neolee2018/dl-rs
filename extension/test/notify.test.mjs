import { test } from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { diffTasks, migrateSettings, notificationsFor, clickAction, hasActive, MAX_BUBBLES } from "../notify.js";

const T = (id, status, extra = {}) => ({ id, status, url: `https://x.com/${id}.zip`, file: `C:\\dl\\${id}.zip`, total: 1048576, downloaded: 0, created: 1000, ...extra });
const NOW = 2_000_000; // ms

test("first check records history without notifying", () => {
  const { notes, state } = diffTasks([T(1, "done"), T(2, "failed"), T(3, "running")], undefined, NOW);
  assert.deepEqual(notes, []);
  assert.deepEqual(state, { base: true, last: NOW, seen: { 1: "done", 2: "failed", 3: "running" } });
});

test("running -> done and running -> failed notify once each", () => {
  let s = diffTasks([T(1, "running"), T(2, "running")], undefined, NOW).state;
  let r = diffTasks([T(1, "done"), T(2, "failed", { error: "HTTP 403" })], s, NOW + 1000);
  assert.deepEqual(r.notes.map((n) => [n.kind, n.task.id]), [["done", 1], ["failed", 2]]);
  // the same listing again (popup reopened, worker restarted with the stored state)
  r = diffTasks([T(1, "done"), T(2, "failed")], r.state, NOW + 2000);
  assert.deepEqual(r.notes, []);
});

test("a failed task that is resumed and fails again notifies again", () => {
  let s = diffTasks([T(1, "running")], undefined, NOW).state;
  s = diffTasks([T(1, "failed")], s, NOW + 1).state;
  let r = diffTasks([T(1, "queued")], s, NOW + 2);
  assert.equal(r.notes.length, 0);
  r = diffTasks([T(1, "failed")], r.state, NOW + 3);
  assert.deepEqual(r.notes.map((n) => n.kind), ["failed"]);
  r = diffTasks([T(1, "running")], r.state, NOW + 4);
  r = diffTasks([T(1, "done")], r.state, NOW + 5);
  assert.deepEqual(r.notes.map((n) => n.kind), ["done"]);
});

test("paused, queued and running never notify", () => {
  let s = diffTasks([T(1, "queued")], undefined, NOW).state;
  for (const st of ["running", "paused", "queued", "running"]) {
    const r = diffTasks([T(1, st)], s, NOW);
    assert.equal(r.notes.length, 0, st);
    s = r.state;
  }
});

test("a task that started and finished between two checks is notified", () => {
  const s = diffTasks([], undefined, NOW).state;
  const quick = T(7, "done", { created: NOW / 1000 + 1 });
  const r = diffTasks([quick], s, NOW + 3000);
  assert.deepEqual(r.notes.map((n) => n.task.id), [7]);
});

test("an old finished task never seen before is only recorded", () => {
  const s = diffTasks([], undefined, NOW).state;
  const old = T(8, "done", { created: NOW / 1000 - 3600 });
  const r = diffTasks([old], s, NOW + 3000);
  assert.deepEqual(r.notes, []);
  assert.equal(r.state.seen[8], "done");
});

test("removed tasks are forgotten", () => {
  const s = diffTasks([T(1, "done"), T(2, "running")], undefined, NOW).state;
  const r = diffTasks([T(2, "running")], s, NOW + 1);
  assert.deepEqual(r.state.seen, { 2: "running" });
});

test("daemon offline (empty listing) keeps unfinished tasks", () => {
  let s = diffTasks([T(1, "running"), T(2, "done")], undefined, NOW).state;
  s = diffTasks([], s, NOW + 1000).state;
  assert.deepEqual(s.seen, { 1: "running" });
  // daemon back, the task resumed and finished before the next listing
  const r = diffTasks([T(1, "done"), T(2, "done")], s, NOW + 60000);
  assert.deepEqual(r.notes.map((n) => n.task.id), [1]);
});

test("malformed entries are skipped", () => {
  const r = diffTasks([null, { status: "done" }, T(1, "done")], { base: true, last: 0, seen: {} }, NOW);
  assert.deepEqual(r.notes.map((n) => n.task.id), [1]);
});

test("settings: old media-found switch migrates to the finished/failed switch", () => {
  assert.equal(migrateSettings({}), null);
  assert.equal(migrateSettings({ notifyDone: false }), null);
  assert.deepEqual(migrateSettings({ notify: true }), { set: { notifyDone: true }, remove: ["notify"] });
  assert.deepEqual(migrateSettings({ notify: false }), { set: { notifyDone: false }, remove: ["notify"] });
  // an explicit new choice wins; the stale key still goes
  assert.deepEqual(migrateSettings({ notify: false, notifyDone: true }), { set: {}, remove: ["notify"] });
});

test("notification text for finished and failed downloads", () => {
  const [d, f] = notificationsFor([{ kind: "done", task: T(1, "done") }, { kind: "failed", task: T(2, "failed", { error: "HTTP 403 on segment 3" }) }], "en-US");
  assert.equal(d.id, "done:1");
  assert.equal(d.options.title, "Download finished");
  assert.equal(d.options.message, "1.zip");
  assert.match(d.options.contextMessage, /1\.0 MB|1 MB/);
  assert.equal(f.id, "failed:2");
  assert.equal(f.options.title, "Download failed");
  assert.equal(f.options.contextMessage, "HTTP 403 on segment 3");
  const [z] = notificationsFor([{ kind: "done", task: T(3, "done") }], "zh-CN");
  assert.equal(z.options.title, "下载完成");
});

test("a task without a file falls back to its URL", () => {
  const [n] = notificationsFor([{ kind: "failed", task: T(4, "failed", { file: null }) }], "en");
  assert.equal(n.options.message, "https://x.com/4.zip");
});

test("many transitions at once become one summary", () => {
  const notes = [1, 2, 3, 4].map((i) => ({ kind: i === 4 ? "failed" : "done", task: T(i, "done") }));
  assert.ok(notes.length > MAX_BUBBLES);
  const out = notificationsFor(notes, "en", 42);
  assert.equal(out.length, 1);
  assert.equal(out[0].id, "tasks:42");
  assert.equal(out[0].options.message, "3 downloads finished, 1 failed");
  assert.equal(notificationsFor([], "en").length, 0);
});

test("clicks: finished reveals the file, the rest open the task page, others ignored", () => {
  assert.deepEqual(clickAction("done:12"), { reveal: 12 });
  assert.deepEqual(clickAction("failed:3"), { tasks: true });
  assert.deepEqual(clickAction("tasks:99"), { tasks: true });
  assert.equal(clickAction("found:1:2"), null);
  assert.equal(clickAction(undefined), null);
});

test("hasActive", () => {
  assert.equal(hasActive([T(1, "done"), T(2, "paused")]), false);
  assert.equal(hasActive([T(1, "queued")]), true);
  assert.equal(hasActive(undefined), false);
});

test("popup has the new switch and no media-found switch", () => {
  const html = readFileSync(new URL("../popup.html", import.meta.url), "utf8");
  assert.match(html, /id="notify-done"/);
  assert.doesNotMatch(html, /Notify when media is found/);
  const manifest = JSON.parse(readFileSync(new URL("../manifest.json", import.meta.url), "utf8"));
  assert.ok(manifest.permissions.includes("notifications"));
  assert.ok(manifest.permissions.includes("alarms"));
});
