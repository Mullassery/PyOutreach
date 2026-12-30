import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import { test } from "node:test";
import vm from "node:vm";
import { PyOutreachChat, PyOutreachPush } from "./index.js";

const bytes = (...b) => new Uint8Array(b).buffer;

function browser({ permission = "granted", existing = null } = {}) {
  const calls = [];
  const subscription = {
    endpoint: "https://fcm.googleapis.com/fcm/send/x",
    options: { applicationServerKey: bytes(1, 2, 3) },
    getKey: (n) => (n === "auth" ? bytes(255, 254) : bytes(4, 5)),
    unsubscribe: async () => calls.push("unsubscribe"),
  };
  const registration = {
    pushManager: {
      getSubscription: async () => existing && { ...subscription, ...existing },
      subscribe: async (o) => (calls.push(["subscribe", o]), subscription),
    },
  };
  const sw = { register: async (u) => (calls.push(["register", u]), registration), getRegistration: async () => registration, ready: true };
  Object.defineProperty(globalThis, "navigator", { value: { serviceWorker: sw }, configurable: true });
  globalThis.PushManager = {};
  globalThis.Notification = { requestPermission: async () => permission };
  globalThis.fetch = async (url, o) => {
    calls.push([o?.method ?? "GET", url, o]);
    return { ok: true, json: async () => ({ vapid_public_key: "AQID" }) };
  };
  return calls;
}
const push = () => new PyOutreachPush({ url: "https://po.example/", getToken: async () => "tok" });

test("registers this browser", async () => {
  const calls = browser();
  assert.equal(await push().enable(), true);
  const subscribe = calls.find((c) => c[0] === "subscribe")[1];
  assert.deepEqual([...subscribe.applicationServerKey], [1, 2, 3]);
  const put = calls.find((c) => c[0] === "PUT");
  assert.equal(put[1], "https://po.example/v1/client/device");
  assert.equal(put[2].headers.authorization, "Bearer tok");
  assert.deepEqual(JSON.parse(put[2].body).keys, { p256dh: "BAU", auth: "__4" });
});

test("respects a refusal, and replaces a subscription made with an old key", async () => {
  let calls = browser({ permission: "denied" });
  assert.equal(await push().enable(), false);
  assert.equal(calls.length, 0);
  calls = browser({ existing: { options: { applicationServerKey: bytes(9) } } });
  await push().enable();
  assert.ok(calls.includes("unsubscribe") && calls.some((c) => c[0] === "subscribe"));
  calls = browser({ existing: {} });
  await push().disable();
  assert.ok(calls.some((c) => c[0] === "DELETE") && calls.includes("unsubscribe"));
});

function cacheStorage() {
  const entries = new Map();
  const cache = {
    put: async (url) => void entries.set(url, { url }),
    keys: async () => [...entries.values()],
    delete: async (request) => entries.delete(request.url),
  };
  return { open: async () => cache };
}

async function worker({ offline = false, caches } = {}) {
  const on = {}, shown = [], reports = [], opened = [], net = { offline, status: 204 };
  const self = {
    location: { href: "https://shop.example/sw.js?url=https%3A%2F%2Fpo.example" },
    addEventListener: (n, f) => (on[n] = f),
    registration: { showNotification: async (t, o) => shown.push([t, o]) },
    clients: { openWindow: async (u) => opened.push(u) },
  };
  const fetch = async (u, o) => {
    if (net.offline) throw new Error("offline");
    reports.push([u, JSON.parse(o.body)]);
    return { status: net.status };
  };
  vm.runInNewContext(await readFile(new URL("service-worker.js", import.meta.url), "utf8"), { self, fetch, URL, caches, Response });
  const fire = async (name, event) => {
    let wait;
    on[name]({ ...event, waitUntil: (p) => (wait = p) });
    await wait;
  };
  return { fire, shown, reports, opened, net };
}
const message = { title: "Hi", body: "There", link: "https://shop.example/cart", message_id: "m1", receipt: "r1" };

test("shows a push, then reports it shown and clicked", async () => {
  const w = await worker();
  await w.fire("push", { data: { json: () => message } });
  assert.equal(w.shown[0][0], "Hi");
  assert.equal(w.shown[0][1].tag, "m1");
  await w.fire("notificationclick", { notification: { data: message, close() {} } });
  assert.deepEqual(w.reports.map((r) => r[1].kind), ["displayed", "clicked"]);
  assert.deepEqual(w.opened, ["https://shop.example/cart"]);
  await w.fire("notificationclick", { notification: { data: { ...message, link: "javascript:alert(1)" }, close() {} } });
  assert.equal(w.opened[1], "/");
});

test("ignores other senders, and still shows the push when offline", async () => {
  const w = await worker({ offline: true });
  await w.fire("push", { data: { json: () => ({ title: "other" }) } });
  await w.fire("push", { data: { json: () => { throw new SyntaxError(); } } });
  assert.equal(w.shown.length, 0);
  await w.fire("push", { data: { json: () => message } });
  assert.equal(w.shown.length, 1);
});

test("keeps reports made offline, and sends each once", async () => {
  const w = await worker({ offline: true, caches: cacheStorage() });
  await w.fire("push", { data: { json: () => message } });
  await w.fire("notificationclick", { notification: { data: message, close() {} } });
  assert.equal(w.reports.length, 0);
  w.net.offline = false;
  await w.fire("message", { data: "pyoutreach-flush" });
  await w.fire("message", { data: "pyoutreach-flush" });
  assert.deepEqual(w.reports.map((r) => r[1]), [{ receipt: "r1", kind: "displayed" }, { receipt: "r1", kind: "clicked" }]);
  // Refused for good: not tried for ever.
  w.net.status = 422;
  await w.fire("push", { data: { json: () => ({ ...message, receipt: "r/2.x" }) } });
  await w.fire("message", { data: "pyoutreach-flush" });
  assert.deepEqual(w.reports.slice(2).map((r) => r[1].receipt), ["r/2.x"]);
});

test("chat sends once, shows each message once, and keeps a visitor", async () => {
  const kept = new Map(), sent = [], shown = [];
  Object.defineProperty(globalThis, "localStorage", { configurable: true, value: { getItem: (k) => kept.get(k) ?? null, setItem: (k, v) => kept.set(k, v), removeItem: (k) => kept.delete(k) } });
  let drop = 1, visitors = 0;
  globalThis.fetch = async (url, o) => {
    const ok = (v) => ({ ok: true, status: 200, json: async () => v });
    if (url.endsWith("/visitor")) return ok({ token: `v${++visitors}` });
    assert.equal(o.headers.authorization, "Bearer v1");
    if (o.method === "POST") {
      sent.push(JSON.parse(o.body));
      // It arrived, but the answer got lost.
      if (drop-- > 0) throw new TypeError("network");
      return ok({ message_id: "m1" });
    }
    return ok({ messages: [{ id: "m1", from: "you", text: "Hello" }], next: 5 });
  };
  const chat = () => new PyOutreachChat({ url: "https://po.example/", account: "a1", onMessage: (m) => shown.push(m.text) });
  const c = chat();
  await c.send("Hello");
  await c.look();
  assert.equal(sent.length, 2);
  assert.equal(sent[0].id, sent[1].id);
  assert.deepEqual(shown, ["Hello"]);
  await chat().look();
  assert.equal(visitors, 1, "who comes back is the same visitor");
});
