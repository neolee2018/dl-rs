// Download notifications (v0.6.1). Pure logic only, no chrome.* calls, so
// `node --test` covers it; background.js wires it to storage, the native
// host and chrome.notifications.
//
// Sniffed media never raises a notification (the badge and the popup's
// "On this page" list show it). A notification appears only when a queue
// task finishes or fails, once per transition: the last status seen for
// every task is persisted in chrome.storage.local, so reopening the popup or
// restarting the service worker never repeats one.

import { humanSize } from "./media.js";
import { baseName } from "./ui.js";

/** chrome.storage.local key of the persisted watcher state. */
export const STATE_KEY = "notifyState";

/** At most this many separate bubbles per check; more are summarised. */
export const MAX_BUBBLES = 3;

const TERMINAL = new Set(["done", "failed"]);
export const isTerminal = (status) => TERMINAL.has(status);

/** Tasks that will still change on their own (worth polling for). */
export const hasActive = (tasks) => (tasks || []).some((t) => t.status === "running" || t.status === "queued");

/**
 * Settings migration. v0.6.0 stored `notify` ("Notify when media is found",
 * default on). v0.6.1 replaces it with `notifyDone` ("Notify when downloads
 * finish or fail", default on). Someone who switched the old bubbles off
 * clearly did not want notifications, so the choice carries over; the old key
 * is removed either way. Returns { set, remove } to apply, or null.
 */
export function migrateSettings(stored) {
  if (!stored || !("notify" in stored)) return null;
  const set = "notifyDone" in stored ? {} : { notifyDone: stored.notify !== false };
  return { set, remove: ["notify"] };
}

/**
 * Compare a fresh queue listing with the persisted state.
 *
 * state: { base: bool, last: ms of the previous check, seen: { [id]: status } }
 * Returns { notes: [{ kind: "done" | "failed", task }], state: newState }.
 *
 * - First check ever (no base): record everything, notify nothing, so
 *   installing or updating the extension does not replay old history.
 * - A task whose status becomes done/failed and differs from the last status
 *   recorded for it is notified (running -> done, failed -> resumed -> failed).
 * - A task never seen before that is already done/failed is notified only if
 *   it was created after the previous check (it finished between two polls);
 *   older unseen tasks are just recorded.
 * - Ids no longer in the queue (removed, history cleared) are forgotten.
 *   An empty listing is also what the host answers while the daemon is not
 *   running, so then unfinished tasks are kept: when the daemon comes back
 *   and one of them ends, it still counts as a transition.
 */
export function diffTasks(tasks, state, now = Date.now()) {
  const prev = (state && state.seen) || {};
  const base = !!(state && state.base);
  const last = (state && state.last) || 0;
  const seen = {};
  const notes = [];
  for (const t of tasks || []) {
    if (t == null || t.id == null) continue;
    const id = String(t.id);
    seen[id] = t.status;
    if (!base || !isTerminal(t.status)) continue;
    const before = prev[id];
    if (before === undefined) {
      // created is unix seconds; allow a little clock slack
      const created = (Number(t.created) || 0) * 1000;
      if (created + 5000 >= last) notes.push({ kind: t.status, task: t });
    } else if (before !== t.status) {
      notes.push({ kind: t.status, task: t });
    }
  }
  if (!tasks || !tasks.length) {
    for (const [id, st] of Object.entries(prev)) if (!isTerminal(st)) seen[id] = st;
  }
  return { notes, state: { base: true, last: now, seen } };
}

const zh = (lang) => /^zh/i.test(lang || "");

function texts(lang) {
  return zh(lang)
    ? { done: "下载完成", failed: "下载失败", many: (d, f) => [d && `${d} 个下载完成`, f && `${f} 个下载失败`].filter(Boolean).join("，"), more: "点击查看全部任务", reveal: "点击在文件夹中显示" }
    : {
        done: "Download finished",
        failed: "Download failed",
        many: (d, f) => [d && `${d} download${d > 1 ? "s" : ""} finished`, f && `${f} failed`].filter(Boolean).join(", "),
        more: "Click to see all tasks",
        reveal: "Click to show in folder",
      };
}

/**
 * Notifications to create for a list of notes: [{ id, options }].
 * Ids: `done:<taskId>` (click reveals the file), `failed:<taskId>` and
 * `tasks:<time>` (click opens the all-tasks page).
 */
export function notificationsFor(notes, lang, now = Date.now()) {
  const T = texts(lang);
  const base = { type: "basic", iconUrl: "icons/128.png", priority: 0 };
  if (!notes || !notes.length) return [];
  if (notes.length > MAX_BUBBLES) {
    const d = notes.filter((n) => n.kind === "done").length;
    const f = notes.length - d;
    return [{ id: `tasks:${now}`, options: { ...base, title: f ? T.failed : T.done, message: T.many(d, f), contextMessage: T.more } }];
  }
  return notes.map(({ kind, task }) => {
    const name = baseName(task.file) || task.url || `#${task.id}`;
    if (kind === "done") {
      const size = humanSize(task.total || task.downloaded);
      const ctx = [size, task.file ? T.reveal : ""].filter(Boolean).join(" · ");
      return { id: `done:${task.id}`, options: { ...base, title: T.done, message: name, contextMessage: ctx } };
    }
    return { id: `failed:${task.id}`, options: { ...base, title: T.failed, message: name, contextMessage: task.error || T.more } };
  });
}

/** What a click on notification `id` should do: { reveal: id } | { tasks: true } | null. */
export function clickAction(id) {
  const m = /^(done|failed|tasks):(\d+)$/.exec(String(id || ""));
  if (!m) return null;
  if (m[1] === "done") return { reveal: Number(m[2]) };
  return { tasks: true };
}
