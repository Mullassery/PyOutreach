"use strict";

const assert = require("node:assert/strict");
const { createServer } = require("node:http");
const Module = require("node:module");
const { after, before, test } = require("node:test");

// n8n brings this one along; without it the tests need only its two errors.
const resolve = Module._resolveFilename;
Module._resolveFilename = function (name, ...rest) {
  try { return resolve.call(this, name, ...rest); } catch (e) { if (name !== "n8n-workflow") throw e; return "n8n-workflow"; }
};
try { require("n8n-workflow"); } catch {
  class NodeOperationError extends Error { constructor(_, m) { super(m); } }
  class NodeApiError extends Error { constructor(_, e, o) { super(o?.message ?? e.message); } }
  require.cache["n8n-workflow"] = { id: "n8n-workflow", loaded: true, exports: { NodeOperationError, NodeApiError } };
}
const { PyOutreach } = require("./nodes/PyOutreach/PyOutreach.node.js");
const { PyOutreachTrigger } = require("./nodes/PyOutreach/PyOutreachTrigger.node.js");
const manifest = require("./package.json");

let server, base, seen = [], answers = {};
before(async () => {
  server = createServer(async (req, res) => {
    let body = "";
    for await (const c of req) body += c;
    const url = new URL(req.url, "http://x");
    seen.push({ method: req.method, path: url.pathname, qs: Object.fromEntries(url.searchParams), key: req.headers["idempotency-key"], auth: req.headers.authorization, body: body && JSON.parse(body) });
    const a = answers[url.pathname];
    const [code, v] = (typeof a === "function" ? a(url) : a) ?? [200, { ok: true }];
    res.writeHead(code, { "content-type": "application/json" }).end(JSON.stringify(v));
  });
  await new Promise((r) => server.listen(0, "127.0.0.1", r));
  base = `http://127.0.0.1:${server.address().port}`;
});
after(() => server.close());

/** What n8n gives a node, as far as these use it. */
function n8n(parameters, { items = [{ json: {} }], more = {} } = {}) {
  seen = [];
  return {
    getCredentials: async () => ({ url: base + "/", key: "k" }),
    getNodeParameter: (n) => parameters[n], getInputData: () => items, continueOnFail: () => false,
    getNode: () => ({ id: "node-1", name: "PyOutreach" }), getWorkflow: () => ({ id: "w1" }), getExecutionId: () => "7",
    helpers: {
      async httpRequestWithAuthentication(name, o) {
        assert.equal(name, "pyOutreachApi");
        const url = new URL(o.url);
        for (const [k, v] of Object.entries(o.qs ?? {})) url.searchParams.set(k, v);
        const r = await fetch(url, { method: o.method, headers: { ...o.headers, authorization: "Bearer k", "content-type": "application/json" }, body: o.body && JSON.stringify(o.body) });
        const data = await r.json().catch(() => null);
        if (!r.ok) throw Object.assign(new Error("HTTP " + r.status), { response: { data } });
        return data;
      },
    },
    ...more,
  };
}
const run = (p, o) => new PyOutreach().execute.call(n8n(p, o));

test("the package names files that are there, and every operation is done by something", async () => {
  for (const f of [...manifest.n8n.nodes, ...manifest.n8n.credentials]) assert.ok(require("./" + f), f);
  const node = new PyOutreach();
  const values = { conversation: "c1", campaign: "p1", text: "Hi", buttons: "Yes, No", media: "image", link: "https://x.example/a.png", caption: "", template: "sale", language: "de", values: ["Ann"],
    note: "n", to: "inbox", change: { assigned_to: "" }, filter: { status: "open", customer_id: "" }, limit: 5, customer: "ann", type: "order.completed", data: '{"a":1}', eventId: "", agent: "etl", question: "?" };
  let n = 0;
  for (const o of node.description.properties.filter((p) => p.name === "operation")) {
    for (const { value } of o.options) {
      const resource = o.displayOptions.show.resource[0];
      const [out] = await run({ resource, operation: value, ...values });
      assert.equal(seen.length, 1, resource + value);
      assert.deepEqual(out[0].pairedItem, { item: 0 });
      assert.equal(seen[0].auth, "Bearer k");
      n++;
    }
  }
  assert.equal(n, 14);
});

test("a message sent again has the same key, another item another", async () => {
  const p = { resource: "message", operation: "sendText", conversation: "a/b", text: "Hi" };
  const items = [{ json: {} }, { json: {} }];
  await run(p, { items });
  const first = seen.map((s) => s.key);
  assert.equal(seen[0].path, "/v1/conversations/a%2Fb/messages");
  assert.deepEqual(seen[0].body, { content: { type: "text", body: "Hi" } });
  await run(p, { items });
  assert.deepEqual(seen.map((s) => s.key), first);
  assert.equal(new Set(first).size, 2);
});

test("what PyOutreach says is what one reads", async () => {
  answers["/v1/conversations/c1/messages"] = [409, { error: "their day is over" }];
  await assert.rejects(run({ resource: "message", operation: "sendText", conversation: "c1", text: "Hi" }), /their day is over/);
  delete answers["/v1/conversations/c1/messages"];
});

test("the trigger starts now, goes on where it was, and loses nothing when a call fails", async () => {
  const kept = {}, p = { events: ["engagement.conversation.received"], load: true };
  const poll = () => new PyOutreachTrigger().poll.call(n8n(p, { more: { getWorkflowStaticData: () => kept, getMode: () => "trigger" } }));
  const event = (n, type = "engagement.conversation.received") => ({ event_id: String(n), event_type: type, conversation_id: "c1" });
  const feed = (items, cursor, more = false) => [200, { items, cursor, more }];
  answers["/v1/message-outcomes"] = (u) => (u.searchParams.get("after") ? feed([event(2)], "2") : feed([event(1)], "1", true));
  assert.equal(await poll(), null, "old ones are not started");
  assert.equal(kept.cursor, "2");
  answers["/v1/message-outcomes"] = (u) => (u.searchParams.get("after") === "2" ? feed([event(3), event(4, "engagement.message.sent")], "4") : feed([], "4"));
  answers["/v1/conversations/c1/messages"] = [500, {}];
  await assert.rejects(poll());
  assert.equal(kept.cursor, "2", "it will be read again");
  answers["/v1/conversations/c1/messages"] = [200, [{ body: "Hello" }]];
  const [out] = await poll();
  assert.deepEqual(out.map((o) => o.json.event_id), ["3"]);
  assert.equal(out[0].json.messages[0].body, "Hello");
  assert.equal(await poll(), null);
});
