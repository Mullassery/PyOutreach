// PyOutreach Studio: journeys on a canvas. The canvas edits the same draft
// graph the API takes (docs/API.md, "The graph"); where each step sits is
// kept beside it in `layout`, which the runner ignores.
"use strict";

let J = null;

function leaving() {
  return !!(J && J.dirty);
}

const KINDS = [
  ["message", "Message", "Send an email, push, SMS or WhatsApp"],
  ["delay", "Wait", "Let time pass, or wait until a date"],
  ["condition", "Condition", "Yes or no, on the customer, event or variables"],
  ["split", "Split", "Divide people at random, always the same way"],
  ["wait_for_event", "Wait for an event", "Go on when something happens, or after a while"],
  ["digest", "Digest", "Collect events into one message"],
  ["webhook", "Call a system", "Send a request, keep the answer"],
  ["exit", "Exit", "Leave early with a reason"],
  ["end", "End", "Finished"],
];
const KIND_NAME = Object.fromEntries(KINDS.map((k) => [k[0], k[1]]));
const UNITS = ["minutes", "hours", "days", "weeks", "months"];
const DAYS = ["mon", "tue", "wed", "thu", "fri", "sat", "sun"];
const NODE_W = 210;
const START = "__start";

// ---- The list ----

const JOURNEY_STARTERS = {
  blank: {
    name: "Blank",
    note: "Starts on an event, sends one message",
    graph: () => ({
      trigger: { kind: "event", event_type: "signed_up" },
      entry: "welcome",
      nodes: [
        { id: "welcome", kind: "message", channel: "email", template: "welcome", next: "end" },
        { id: "end", kind: "end" },
      ],
    }),
  },
  onboarding: {
    name: "Onboarding series",
    note: "Welcome, then a nudge two days later for those who did not open it",
    graph: () => ({
      trigger: { kind: "event", event_type: "signed_up" },
      entry: "welcome",
      nodes: [
        { id: "welcome", kind: "message", channel: "email", template: "welcome", wait_for: "opened", within: { amount: 2, unit: "days" }, on_timeout: "nudge", next: "tips" },
        { id: "nudge", kind: "message", channel: "email", template: "welcome_nudge", next: "end", wait: { best_time: { within_hours: 24 } } },
        { id: "tips", kind: "message", channel: "email", template: "tips", next: "end", wait: { amount: 3, unit: "days", best_time: { within_hours: 24 } } },
        { id: "end", kind: "end" },
      ],
    }),
  },
  cart: {
    name: "Abandoned cart",
    note: "Waits an hour; stops if they buy",
    graph: () => ({
      trigger: { kind: "event", event_type: "cart.abandoned", key: ["cart_id"] },
      entry: "wait",
      nodes: [
        { id: "wait", kind: "wait_for_event", branches: [{ event_type: "order.paid", next: "bought" }], timeout_seconds: 3600, on_timeout: "remind" },
        { id: "remind", kind: "message", channel: "email", template: "cart_reminder", next: "end" },
        { id: "bought", kind: "exit", reason: "bought" },
        { id: "end", kind: "end" },
      ],
    }),
  },
  scheduled: {
    name: "Weekly newsletter",
    note: "Every Monday for an audience, at each reader's best hour",
    graph: () => ({
      trigger: { kind: "schedule", audience_id: "newsletter", start: nextMonday(), every: 1, unit: "weeks" },
      entry: "issue",
      nodes: [
        { id: "issue", kind: "message", channel: "email", template: "newsletter", topic: "newsletter", next: "end", wait: { best_time: { within_hours: 12, avoid_hours: [22, 23, 0, 1, 2, 3, 4, 5, 6] } } },
        { id: "end", kind: "end" },
      ],
    }),
  },
};

function nextMonday() {
  const d = new Date();
  d.setUTCDate(d.getUTCDate() + ((8 - d.getUTCDay()) % 7 || 7));
  d.setUTCHours(6, 0, 0, 0);
  return d.toISOString().replace(".000Z", "Z");
}

function triggerText(t) {
  if (!t || !t.kind) return "No trigger";
  switch (t.kind) {
    case "event": return "On " + (t.event_type || "an event");
    case "audience_entered": return "On entering audience " + (t.audience_id || "");
    case "api": return "Started by the API";
    case "webhook": return "Started by its own address";
    case "schedule": return (t.every ? "Every " + (t.every > 1 ? t.every + " " : "") + (t.every > 1 ? t.unit : (t.unit || "days").replace(/s$/, "")) : "Once") + (t.audience_id ? " for " + t.audience_id : t.everyone ? " for everyone" : "");
    case "journey_finished": return "After another journey" + (t.status ? " is " + t.status : "");
    default: return t.kind;
  }
}

let showArchived = false;

function journeyState(j) {
  if (j.archived_at) return h("span", { class: "tag draft" }, "Archived " + when(j.archived_at));
  if (j.archive_requested_at) return h("span", { class: "tag draft" }, "Archiving: waiting for people to finish");
  return j.published_version ? h("span", { class: "tag published" }, "Live, version " + j.published_version) : h("span", { class: "tag draft" }, "Draft");
}

async function journeysPage() {
  const list = await api("GET", "/v1/journeys" + (showArchived ? "?archived=true" : ""));
  list.sort((a, b) => (b.updated_at || "").localeCompare(a.updated_at || ""));
  main().replaceChildren(...kids(
    h("div", { class: "bar" },
      h("h1", { class: "grow", style: "margin:0" }, showArchived ? "Archived journeys" : "Journeys"),
      h("button", { onclick: () => { showArchived = !showArchived; journeysPage(); } }, showArchived ? "Back to journeys" : "Archived"),
      h("a", { class: "button", href: "#/reports/journeys" }, "Reports"),
      showArchived ? null : h("button", { class: "primary", onclick: newJourney }, "New journey")),
    list.length
      ? h("table", { class: "list" },
        h("tr", {}, ["Name", "Starts", "State", "Changed", ""].map((t) => h("th", {}, t))),
        list.map((j) => h("tr", {},
          h("td", {}, h("a", { href: "#/journey/" + j.id }, j.name)),
          h("td", {}, triggerText(j.draft && j.draft.trigger)),
          h("td", {}, journeyState(j)),
          h("td", {}, when(j.updated_at)),
          h("td", {}, showArchived
            ? h("button", { class: "small", onclick: () => restoreJourney(j.id) }, "Restore")
            : h("button", { class: "small", onclick: () => duplicateJourney(j) }, "Duplicate")))))
      : h("div", { class: "card" }, h("p", {}, showArchived
        ? "Nothing archived. Archiving a journey keeps its history and reports, and takes it out of this list."
        : "No journeys yet. Make one from a starting point, then publish it when it checks out."))
  ));
}

async function duplicateJourney(j) {
  const name = prompt("Name of the copy", j.name + " copy");
  if (!name) return;
  const c = await attempt(() => api("POST", "/v1/journeys/" + j.id + "/duplicate", { name }), "Copied");
  if (c) location.hash = "#/journey/" + c.id;
}

function newJourney() {
  let pick = "onboarding";
  const name = h("input", { placeholder: "Welcome series" });
  const cards = h("div", { class: "starters" });
  const draw = () => cards.replaceChildren(...Object.entries(JOURNEY_STARTERS).map(([k, s]) =>
    h("button", { class: pick === k ? "on" : "", type: "button", onclick: () => { pick = k; draw(); } }, h("strong", {}, s.name), h("small", {}, s.note))));
  draw();
  const dialog = h("dialog", {},
    h("form", {
      method: "dialog", onsubmit: async (ev) => {
        ev.preventDefault();
        const graph = JOURNEY_STARTERS[pick].graph();
        graph.layout = autoLayout(graph);
        const j = await attempt(() => api("POST", "/v1/journeys", { name: name.value.trim() || JOURNEY_STARTERS[pick].name, graph }), "Made");
        if (j) { dialog.close(); location.hash = "#/journey/" + j.id; }
      },
    },
      h("h1", {}, "New journey"),
      field("Name", name),
      h("h3", {}, "Start from"),
      cards,
      h("div", { class: "row" }, h("span", { class: "grow" }), h("button", { type: "button", onclick: () => dialog.close() }, "Cancel"), h("button", { class: "primary" }, "Make it"))));
  dialog.addEventListener("close", () => dialog.remove());
  document.body.append(dialog);
  dialog.showModal();
  name.focus();
}

// ---- The graph ----

function nodeById(id) {
  return J.graph.nodes.find((n) => n.id === id);
}

// Where a step can go next, each with a name and a way to change it.
function outputs(n) {
  const one = (label, key, opt) => ({ label, get: () => n[key] || "", set: (v) => { if (v) n[key] = v; else if (opt) delete n[key]; else n[key] = ""; } });
  switch (n.kind) {
    case "delay": case "digest": return [one("then", "next")];
    case "condition": return [one("yes", "if_true"), one("no", "if_false")];
    case "split": return (n.branches || []).map((b, i) => ({ label: String.fromCharCode(65 + i) + " " + (b.weight || 0), get: () => b.next || "", set: (v) => (b.next = v || "") }));
    case "wait_for_event": return (n.branches || []).map((b) => ({ label: b.event_type || "event", get: () => b.next || "", set: (v) => (b.next = v || "") })).concat([one("timeout", "on_timeout")]);
    case "message": return n.wait_for ? [one(n.wait_for, "next"), one("not " + n.wait_for, "on_timeout")] : [one("then", "next")];
    case "webhook": return [one("then", "next"), one("failed", "on_failure", true)];
    default: return [];
  }
}

function startOutput() {
  return { label: "starts", get: () => J.graph.entry || "", set: (v) => (J.graph.entry = v || "") };
}

function describeWait(w) {
  if (!w || !Object.keys(w).length) return "";
  const parts = [];
  if (w.until) parts.push((w.offset ? Math.abs(w.offset) + " " + (w.unit || "days") + (w.offset < 0 ? " before " : " after ") : "until ") + w.until);
  else if (w.amount) parts.push(w.amount + " " + (w.amount === 1 ? (w.unit || "days").replace(/s$/, "") : (w.unit || "days")));
  else if (w.seconds) parts.push(w.seconds + " seconds");
  if (w.at) parts.push("at " + w.at);
  if (w.weekdays && w.weekdays.length) parts.push("on " + w.weekdays.join(", "));
  if (w.best_time) parts.push("best hour within " + (w.best_time.within_hours || 24) + "h" + (w.best_time.days && w.best_time.days !== "any" ? " on " + w.best_time.days : ""));
  return parts.join(", ");
}

function summary(n) {
  switch (n.kind) {
    case "message": return [n.channel || "email", n.template || "no template", n.purpose === "transactional" ? "transactional" : null, n.wait_for ? "waits for " + n.wait_for + (n.within ? " within " + describeWait(n.within) : "") : null].filter(Boolean).join(" · ");
    case "delay": return describeWait(n) || "no time set";
    case "condition": return conditionText(n.condition);
    case "split": return (n.branches || []).length + " branches";
    case "wait_for_event": return "up to " + duration(n.timeout_seconds);
    case "digest": return (n.event_type || "events") + " for " + (describeWait(n.window) || "?");
    case "webhook": return (n.method || "POST") + " " + (n.url || "");
    case "exit": return n.reason || "";
    default: return "";
  }
}

function duration(s) {
  if (!s) return "0";
  for (const [n, u] of [[604800, "week"], [86400, "day"], [3600, "hour"], [60, "minute"]]) {
    if (s % n === 0) return s / n + " " + u + (s / n === 1 ? "" : "s");
  }
  return s + " seconds";
}

function conditionText(c) {
  if (!c) return "no condition";
  if (c.compare) return [c.compare.source, (c.compare.path || []).join("."), c.compare.op, c.compare.value === undefined ? "" : JSON.stringify(c.compare.value)].join(" ").trim();
  if (c.in_audience) return "in audience " + c.in_audience.audience_id;
  if (c.engaged) return "message " + (c.engaged.step || "?") + " was " + c.engaged.reached + (c.engaged.ignore_scanner_opens ? " (by a person)" : "");
  if (c.not) return "not (" + conditionText(c.not) + ")";
  if (c.all) return c.all.map(conditionText).join(" and ");
  if (c.any) return c.any.map(conditionText).join(" or ");
  return "condition";
}

// Steps in rows by how far they are from the start.
function autoLayout(g) {
  const layout = {};
  const depth = {};
  const order = [];
  const queue = g.entry ? [[g.entry, 1]] : [];
  while (queue.length) {
    const [id, d] = queue.shift();
    if (depth[id] !== undefined) continue;
    const n = g.nodes.find((x) => x.id === id);
    if (!n) continue;
    depth[id] = d;
    order.push(id);
    for (const o of outputs(n)) if (o.get()) queue.push([o.get(), d + 1]);
  }
  let extra = Math.max(1, ...Object.values(depth)) + 1;
  for (const n of g.nodes) if (depth[n.id] === undefined) { depth[n.id] = extra; order.push(n.id); }
  const rows = {};
  for (const id of order) (rows[depth[id]] = rows[depth[id]] || []).push(id);
  const widest = Math.max(1, ...Object.values(rows).map((r) => r.length));
  for (const [d, ids] of Object.entries(rows)) {
    const left = 60 + ((widest - ids.length) * 250) / 2;
    ids.forEach((id, i) => (layout[id] = [left + i * 250, 40 + d * 150]));
  }
  layout[START] = [60 + ((widest - 1) * 250) / 2, 30];
  return layout;
}

function changedJ() {
  J.dirty = true;
  J.issues = null;
  drawJHead();
  drawBoard();
}

// ---- The editor ----

async function journeyPage(id) {
  const j = await api("GET", "/v1/journeys/" + id);
  const graph = j.draft && typeof j.draft === "object" ? clone(j.draft) : {};
  graph.nodes = Array.isArray(graph.nodes) ? graph.nodes : [];
  graph.trigger = graph.trigger || { kind: "api" };
  J = {
    id, journey: j, graph, revision: j.draft_revision, dirty: false, selected: START, issues: null, warnings: [],
    overlay: null, run: null, viewing: null,
  };
  if (!graph.layout || typeof graph.layout !== "object") graph.layout = autoLayout(graph);
  for (const n of graph.nodes) if (!graph.layout[n.id]) graph.layout[n.id] = [80, 80 + 150 * graph.nodes.length];
  if (!graph.layout[START]) graph.layout[START] = [80, 30];
  main().className = "wide";
  main().replaceChildren(h("div", { class: "jstudio" },
    h("div", { class: "head", id: "jhead" }),
    h("div", { class: "palette", id: "jpalette" }),
    h("div", { class: "board", id: "board" }),
    h("div", { class: "props", id: "jprops" })));
  drawJHead();
  drawJPalette();
  drawBoard();
  drawJProps();
  check(true);
}

function graphNow() {
  return J.viewing ? J.viewing.graph : J.graph;
}

function drawJHead() {
  const j = J.journey;
  const live = j.published_version;
  const versions = h("select", { title: "Look at a published version" },
    h("option", { value: "" }, "Draft"),
    (J.versions || []).map((v) => h("option", { value: v.version, selected: J.viewing && J.viewing.version === v.version }, "Version " + v.version + (v.version === live ? " (live)" : ""))));
  versions.addEventListener("focus", async () => {
    if (!J.versions) {
      J.versions = await attempt(() => api("GET", "/v1/journeys/" + J.id + "/versions")) || [];
      drawJHead();
      $("#jhead select").focus();
    }
  }, { once: true });
  versions.addEventListener("change", () => {
    const v = (J.versions || []).find((x) => String(x.version) === versions.value);
    if (v && J.dirty && !confirm("Look at version " + v.version + "? Your unsaved changes stay in the draft.")) return;
    J.viewing = v ? { version: v.version, graph: clone(v.graph) } : null;
    if (J.viewing && !J.viewing.graph.layout) J.viewing.graph.layout = autoLayout(J.viewing.graph);
    J.selected = START;
    drawJHead(); drawJPalette(); drawBoard(); drawJProps();
  });
  const issues = J.issues;
  $("#jhead").replaceChildren(...kids(
    h("a", { href: "#/journeys" }, "Journeys"),
    h("span", { class: "title" }, j.name),
    live ? h("span", { class: "tag published" }, "Live, version " + live) : h("span", { class: "tag draft" }, "Not live"),
    J.dirty ? h("span", { class: "tag in_review" }, "Unsaved") : null,
    issues ? h("span", { class: "tag " + (issues.length ? "bad" : "approved") }, issues.length ? issues.length + " to fix" : "Checks out") : null,
    h("span", { class: "grow" }),
    versions,
    J.viewing
      ? h("button", { onclick: () => { if (confirm("Replace the draft with version " + J.viewing.version + "?")) { J.graph = clone(J.viewing.graph); J.viewing = null; J.selected = START; changedJ(); drawJPalette(); drawJProps(); } } }, "Use as draft")
      : null,
    h("button", { onclick: toggleOverlay, class: J.overlay ? "on" : "" }, J.overlay ? "Hide results" : "Show results"),
    h("button", { onclick: runsPanel }, "Runs"),
    h("button", { onclick: () => { graphNow().layout = autoLayout(graphNow()); if (!J.viewing) J.dirty = true; drawJHead(); drawBoard(); } }, "Tidy"),
    J.viewing ? null : h("button", { onclick: () => check(false) }, "Check"),
    J.viewing ? null : h("button", { onclick: saveJourney, disabled: !J.dirty }, "Save"),
    J.viewing ? null : h("button", { class: "primary", onclick: publishJourney }, live ? "Publish changes" : "Publish"),
    live ? h("button", { class: "danger", onclick: unpublishJourney }, "Stop") : null,
    J.journey && J.journey.archive_requested_at
      ? h("button", { onclick: () => restoreJourney(J.id) }, "Restore")
      : h("button", { class: "danger", onclick: archiveJourney }, "Archive")
  ));
}

function drawJPalette() {
  const read = !!J.viewing;
  $("#jpalette").replaceChildren(...kids(
    h("h3", {}, "Add a step"),
    read ? h("p", { class: "note" }, "A published version never changes. Use it as the draft to edit it.") : null,
    KINDS.map(([kind, name, note]) => h("button", {
      class: "item", disabled: read, title: note, draggable: read ? null : "true",
      ondragstart: (ev) => ev.dataTransfer.setData("text/x-step", kind),
      onclick: () => addStep(kind),
    }, name, h("small", { class: "note", style: "display:block" }, note))),
    h("h3", {}, "How to"),
    h("p", { class: "note" }, "Drag a step by its title. Drag from an output at its foot onto another step to connect them, or choose in the panel on the right.")
  ));
}

function newStep(kind) {
  const ids = new Set(J.graph.nodes.map((n) => n.id));
  let i = 1;
  while (ids.has(kind + "_" + i)) i++;
  const id = kind === "end" && !ids.has("end") ? "end" : kind + "_" + i;
  const n = { id, kind };
  switch (kind) {
    case "message": Object.assign(n, { channel: "email", template: "", next: "" }); break;
    case "delay": Object.assign(n, { amount: 1, unit: "days", next: "" }); break;
    case "condition": Object.assign(n, { condition: { compare: { source: "event", path: [""], op: "exists" } }, if_true: "", if_false: "" }); break;
    case "split": Object.assign(n, { branches: [{ weight: 50, next: "" }, { weight: 50, next: "" }] }); break;
    case "wait_for_event": Object.assign(n, { branches: [{ event_type: "", next: "" }], timeout_seconds: 86400, on_timeout: "" }); break;
    case "digest": Object.assign(n, { event_type: "", window: { amount: 1, unit: "hours" }, next: "" }); break;
    case "webhook": Object.assign(n, { url: "https://", method: "POST", next: "" }); break;
    case "exit": Object.assign(n, { reason: "" }); break;
  }
  return n;
}

function addStep(kind, at) {
  if (J.viewing) return;
  const n = newStep(kind);
  J.graph.nodes.push(n);
  // Under the step chosen, or under everything.
  const near = J.graph.layout[J.selected];
  const lowest = Math.max(0, ...Object.values(J.graph.layout).map((p) => p[1]));
  J.graph.layout[n.id] = at || (near ? [near[0] + 40, near[1] + 150] : [80, lowest + 150]);
  // Joined to the step chosen, where it has a free output.
  const from = J.selected === START ? startOutput() : (nodeById(J.selected) ? outputs(nodeById(J.selected)).find((o) => !o.get()) : null);
  if (from && !from.get()) from.set(n.id);
  J.selected = n.id;
  changedJ();
  drawJProps();
}

function removeStep(id) {
  J.graph.nodes = J.graph.nodes.filter((n) => n.id !== id);
  for (const n of J.graph.nodes) for (const o of outputs(n)) if (o.get() === id) o.set("");
  if (J.graph.entry === id) J.graph.entry = "";
  delete J.graph.layout[id];
  J.selected = START;
  changedJ();
  drawJProps();
}

function renameStep(n, to) {
  to = to.trim().replace(/\s+/g, "_");
  if (!to || to === n.id) return;
  if (nodeById(to)) return toast("Another step is called " + to, true);
  const from = n.id;
  for (const m of J.graph.nodes) for (const o of outputs(m)) if (o.get() === from) o.set(to);
  if (J.graph.entry === from) J.graph.entry = to;
  J.graph.layout[to] = J.graph.layout[from];
  delete J.graph.layout[from];
  n.id = to;
  J.selected = to;
  changedJ();
  drawJProps();
}

// ---- The board ----

function drawBoard() {
  const g = graphNow();
  const board = $("#board");
  const keep = [board.scrollLeft, board.scrollTop];
  const plane = h("div", { class: "plane" });
  const svg = document.createElementNS("http://www.w3.org/2000/svg", "svg");
  svg.setAttribute("class", "edges");
  plane.append(svg);
  const bad = new Set((J.issues || []).map((i) => i.node).filter(Boolean));
  const onPath = new Set(J.run ? J.run.steps.map((s) => s.node_id) : []);
  const stat = J.overlay ? Object.fromEntries(J.overlay.steps.map((s) => [s.step, s])) : {};
  const cards = [startCard(g)].concat(g.nodes.map((n) => stepCard(n, bad.has(n.id), onPath.has(n.id), stat[n.id])));
  for (const c of cards) plane.append(c);
  let w = 1200, ht = 800;
  for (const [x, y] of Object.values(g.layout || {})) { w = Math.max(w, x + NODE_W + 400); ht = Math.max(ht, y + 400); }
  plane.style.width = w + "px";
  plane.style.height = ht + "px";
  board.replaceChildren(plane);
  board.scrollLeft = keep[0];
  board.scrollTop = keep[1];
  board.ondragover = (ev) => { if (ev.dataTransfer.types.includes("text/x-step")) ev.preventDefault(); };
  board.ondrop = (ev) => {
    const kind = ev.dataTransfer.getData("text/x-step");
    if (!kind) return;
    ev.preventDefault();
    const r = plane.getBoundingClientRect();
    addStep(kind, [ev.clientX - r.left - NODE_W / 2, ev.clientY - r.top - 20]);
  };
  drawEdges();
}

function startCard(g) {
  const pos = g.layout[START] || [60, 30];
  return h("div", {
    class: "jnode start" + (J.selected === START ? " sel" : ""), "data-id": START,
    style: `left:${pos[0]}px;top:${pos[1]}px`,
    onmousedown: (ev) => grab(ev, START),
  },
    h("div", { class: "kind" }, "Start"),
    h("div", { class: "name" }, triggerText(g.trigger)),
    h("div", { class: "sum" }, reentryText(g)),
    h("div", { class: "outs" }, port(startOutput(), START, 0)));
}

function reentryText(g) {
  const r = g.reentry || { mode: "after_exit" };
  const parts = [{ once: "Once per customer", always: "Every time", after_exit: "Again after leaving" }[r.mode] || r.mode];
  if (g.holdout_percent) parts.push(g.holdout_percent + "% held out");
  if (g.entry_limit) parts.push("limit " + g.entry_limit.max_entries);
  return parts.join(" · ");
}

function stepCard(n, bad, onPath, st) {
  const pos = graphNow().layout[n.id] || [80, 80];
  const wait = n.kind !== "delay" ? describeWait(n.wait) : "";
  const outs = outputs(n);
  return h("div", {
    class: "jnode k-" + n.kind + (J.selected === n.id ? " sel" : "") + (bad ? " bad" : "") + (onPath ? " path" : ""),
    "data-id": n.id,
    style: `left:${pos[0]}px;top:${pos[1]}px`,
    onmousedown: (ev) => grab(ev, n.id),
  },
    wait ? h("div", { class: "wait" }, "Waits first: " + wait) : null,
    h("div", { class: "kind" }, KIND_NAME[n.kind] || n.kind),
    h("div", { class: "name" }, n.id),
    h("div", { class: "sum" }, summary(n)),
    st ? h("div", { class: "stat" },
      h("span", { title: "Reached this step" }, st.reached + " reached"),
      st.waiting ? h("span", { title: "Here now" }, st.waiting + " here") : null,
      st.stopped_here ? h("span", { class: "stop", title: "Ended here: cancelled, failed, restricted or erased" }, st.stopped_here + " stopped") : null,
      st.conversion_rate_after !== undefined ? h("span", { title: "Converted after this step" }, pct1(st.conversion_rate_after) + " converted") : null) : null,
    outs.length ? h("div", { class: "outs" }, outs.map((o, i) => port(o, n.id, i))) : null);
}

function pct1(v) {
  return v === null || v === undefined ? "" : (v * 100).toFixed(1) + "%";
}

function port(o, owner, i) {
  return h("span", {
    class: "port" + (o.get() ? "" : " free"), "data-owner": owner, "data-i": i,
    title: o.get() ? o.label + " goes to " + o.get() : o.label + ": drag onto a step",
    onmousedown: (ev) => connect(ev, owner, i),
  }, o.label);
}

function outputsOf(owner) {
  if (owner === START) {
    if (J.viewing) return [{ label: "starts", get: () => J.viewing.graph.entry || "", set: () => {} }];
    return [startOutput()];
  }
  const n = graphNow().nodes.find((x) => x.id === owner);
  if (!n) return [];
  if (!J.viewing) return outputs(n);
  return outputs(n).map((o) => ({ label: o.label, get: o.get, set: () => {} }));
}

function drawEdges() {
  const plane = $("#board .plane");
  if (!plane) return;
  const svg = plane.querySelector("svg.edges");
  const r0 = plane.getBoundingClientRect();
  const parts = [];
  const went = {};
  if (J.overlay) for (const s of J.overlay.steps) went[s.step] = s.went_on_to || {};
  for (const p of plane.querySelectorAll(".port")) {
    const owner = p.dataset.owner;
    const o = outputsOf(owner)[+p.dataset.i];
    const to = o && o.get();
    const target = to && plane.querySelector(`.jnode[data-id="${CSS.escape(to)}"]`);
    if (!target) continue;
    const a = p.getBoundingClientRect();
    const b = target.getBoundingClientRect();
    const x1 = a.left + a.width / 2 - r0.left, y1 = a.bottom - r0.top;
    const x2 = b.left + b.width / 2 - r0.left, y2 = b.top - r0.top;
    const back = y2 < y1 + 10;
    const bend = back ? 120 : Math.max(30, (y2 - y1) / 2);
    const d = back
      ? `M${x1},${y1} C${x1},${y1 + bend} ${x2 + NODE_W * 0.7},${y2 - bend} ${x2},${y2}`
      : `M${x1},${y1} C${x1},${y1 + bend} ${x2},${y2 - bend} ${x2},${y2}`;
    const lit = J.run && J.run.pairs.has(owner + ">" + to);
    parts.push(`<path d="${d}" class="${lit ? "lit" : ""}" marker-end="url(#arrow)"/>`);
    const n = went[owner] && went[owner][to];
    if (n !== undefined) parts.push(`<text x="${(x1 + x2) / 2 + 6}" y="${(y1 + y2) / 2}" class="count">${n}</text>`);
  }
  svg.innerHTML = `<defs><marker id="arrow" viewBox="0 0 10 10" refX="9" refY="5" markerWidth="7" markerHeight="7" orient="auto-start-reverse"><path d="M0,0 L10,5 L0,10 z"/></marker></defs>` + parts.join("");
}

// Moves a step with the mouse; a click without a move selects it.
function grab(ev, id) {
  if (ev.button !== 0 || ev.target.classList.contains("port")) return;
  ev.preventDefault();
  const g = graphNow();
  const el = ev.currentTarget;
  const start = [ev.clientX, ev.clientY];
  const pos = (g.layout[id] || [0, 0]).slice();
  let moved = false;
  const move = (e) => {
    const dx = e.clientX - start[0], dy = e.clientY - start[1];
    if (!moved && Math.abs(dx) + Math.abs(dy) < 4) return;
    moved = true;
    const p = [Math.max(0, Math.round(pos[0] + dx)), Math.max(0, Math.round(pos[1] + dy))];
    g.layout[id] = p;
    el.style.left = p[0] + "px";
    el.style.top = p[1] + "px";
    drawEdges();
  };
  const up = () => {
    document.removeEventListener("mousemove", move);
    document.removeEventListener("mouseup", up);
    if (moved) {
      if (!J.viewing) { J.dirty = true; drawJHead(); }
    } else {
      J.selected = id;
      for (const n of document.querySelectorAll(".jnode")) n.classList.toggle("sel", n.dataset.id === id);
      drawJProps();
    }
  };
  document.addEventListener("mousemove", move);
  document.addEventListener("mouseup", up);
}

// Drags a line from an output to the step it should go to.
function connect(ev, owner, i) {
  if (ev.button !== 0 || J.viewing) return;
  ev.preventDefault();
  ev.stopPropagation();
  const plane = $("#board .plane");
  const svg = plane.querySelector("svg.edges");
  const r0 = plane.getBoundingClientRect();
  const a = ev.currentTarget.getBoundingClientRect();
  const x1 = a.left + a.width / 2 - r0.left, y1 = a.bottom - r0.top;
  const line = document.createElementNS("http://www.w3.org/2000/svg", "path");
  line.setAttribute("class", "drawing");
  svg.append(line);
  const move = (e) => {
    const r = plane.getBoundingClientRect();
    line.setAttribute("d", `M${x1},${y1} L${e.clientX - r.left},${e.clientY - r.top}`);
  };
  const up = (e) => {
    document.removeEventListener("mousemove", move);
    document.removeEventListener("mouseup", up);
    line.remove();
    const hit = document.elementFromPoint(e.clientX, e.clientY);
    const target = hit && hit.closest(".jnode");
    const o = outputsOf(owner)[i];
    if (!o) return;
    if (target && target.dataset.id !== START && target.dataset.id !== owner) {
      o.set(target.dataset.id);
      changedJ();
      drawJProps();
    } else if (!target) {
      J.selected = owner;
      drawJProps();
    }
  };
  document.addEventListener("mousemove", move);
  document.addEventListener("mouseup", up);
}

// ---- The panel ----

function drawJProps() {
  const panel = $("#jprops");
  if (!panel) return;
  const read = !!J.viewing;
  const g = graphNow();
  const body = [];
  if (J.issues && J.issues.length) {
    body.push(h("h3", {}, "To fix before publishing"),
      J.issues.map((i) => h("div", { class: "finding error", onclick: () => { if (i.node && nodeById(i.node)) { J.selected = i.node; drawBoard(); drawJProps(); scrollToStep(i.node); } } }, (i.node ? i.node + ": " : "") + i.message)));
  }
  if (J.warnings && J.warnings.length) body.push(J.warnings.map((w) => h("div", { class: "finding warning" }, w)));
  if (J.selected === START) body.push(startPanel(g, read));
  else {
    const n = g.nodes.find((x) => x.id === J.selected);
    if (n) body.push(stepPanel(n, read));
  }
  panel.replaceChildren(...kids(body));
  if (read) for (const el of panel.querySelectorAll("input, select, textarea, button.edit")) el.disabled = true;
}

function scrollToStep(id) {
  const el = document.querySelector(`.jnode[data-id="${CSS.escape(id)}"]`);
  if (el) el.scrollIntoView({ block: "center", inline: "center", behavior: "smooth" });
}

// An input bound to obj[name]; an empty value removes the field.
function jin(obj, name, kind = "line", opts = {}) {
  const el = kind === "text" ? h("textarea", { class: opts.code ? "code" : "" }) : h("input", { type: kind === "number" ? "number" : kind === "datetime" ? "datetime-local" : "text", placeholder: opts.placeholder, min: opts.min, max: opts.max, list: opts.list });
  let v = obj[name];
  if (kind === "datetime" && v) v = new Date(v).toISOString().slice(0, 16);
  if (opts.json) v = v === undefined ? "" : JSON.stringify(v, null, 2);
  if (opts.path) v = Array.isArray(v) ? v.join(".") : v || "";
  el.value = v === undefined || v === null ? "" : v;
  el.addEventListener("change", () => {
    let x = el.value;
    if (opts.json) {
      if (!x.trim()) x = undefined;
      else try { x = JSON.parse(x); } catch { toast("That is not valid JSON", true); return; }
    } else if (kind === "number") x = x === "" ? undefined : Number(x);
    else if (kind === "datetime") x = x ? new Date(x + "Z").toISOString().replace(".000Z", "Z") : undefined;
    else if (opts.path) x = x.trim() ? x.trim().split(".") : undefined;
    else if (!x.trim() && !opts.keepEmpty) x = undefined;
    if (x === undefined) delete obj[name];
    else obj[name] = x;
    if (opts.after) opts.after(x);
    changedJ();
    drawJProps();
  });
  return el;
}

function jselect(obj, name, options, opts = {}) {
  const el = h("select", {}, options.map(([v, l]) => h("option", { value: v, selected: String(obj[name] ?? opts.fallback ?? "") === String(v) }, l)));
  el.addEventListener("change", () => {
    if (el.value === "" && !opts.keepEmpty) delete obj[name];
    else obj[name] = opts.number ? Number(el.value) : el.value;
    if (opts.after) opts.after(el.value);
    changedJ();
    drawJProps();
  });
  return el;
}

function goesTo(o, owner) {
  const ids = graphNow().nodes.map((n) => n.id).filter((id) => id !== owner);
  const el = h("select", {}, h("option", { value: "" }, "Nowhere yet"), ids.map((id) => h("option", { value: id, selected: o.get() === id }, id)));
  el.addEventListener("change", () => { o.set(el.value); changedJ(); drawJProps(); });
  return field("Goes on: " + o.label, el);
}

function startPanel(g, read) {
  const t = g.trigger || (g.trigger = { kind: "api" });
  const kinds = [["event", "An event"], ["audience_entered", "Entering an audience"], ["schedule", "A schedule"], ["webhook", "Its own address (webhook)"], ["journey_finished", "Finishing another journey"], ["api", "The API only"]];
  const kind = jselect(t, "kind", kinds, {
    after: (k) => {
      for (const key of Object.keys(t)) if (key !== "kind") delete t[key];
      if (k === "schedule") Object.assign(t, { start: nextMonday(), every: 1, unit: "weeks" });
      if (k === "webhook") t.customer_path = ["customer_id"];
    },
  });
  const fields = [];
  if (t.kind === "event") fields.push(
    field("Event type", jin(t, "event_type", "line", { placeholder: "order.paid", list: "event-names" })),
    field("Run per", jin(t, "key", "line", { path: true, placeholder: "appointment_id" }), "Optional: a field in the event. Each value gets its own run, and waits only react to events with the same value"),
    field("Only when (condition JSON)", jin(t, "condition", "text", { json: true, code: true }), "Optional. See Conditions in the API docs"),
    field("Ignore events older than (hours)", jin(t, "max_event_age_hours", "number", { min: 1, max: 8784, placeholder: "any age" }),
      "Events that come in late, or history being loaded, are recorded but start nothing"));
  if (t.kind === "audience_entered") fields.push(field("Audience", jin(t, "audience_id", "line", { list: "audience-ids" })));
  if (t.kind === "schedule") {
    const who = h("select", {}, h("option", { value: "aud", selected: !t.everyone }, "An audience"), h("option", { value: "all", selected: !!t.everyone }, "Every customer kept here"));
    who.addEventListener("change", () => { if (who.value === "all") { t.everyone = true; delete t.audience_id; } else delete t.everyone; changedJ(); drawJProps(); });
    fields.push(field("For", who),
      t.everyone ? h("p", { class: "note" }, "With PyCustomerHub, customers live there: schedule an audience instead.") : field("Audience", jin(t, "audience_id", "line", { list: "audience-ids" })),
      field("First run (UTC)", jin(t, "start", "datetime")),
      h("div", { class: "split" },
        field("Repeat every", jin(t, "every", "number", { min: 1, placeholder: "once" })),
        field("Unit", jselect(t, "unit", UNITS.slice(1).map((u) => [u, u]), { fallback: "days" }))),
      field("Until (UTC)", jin(t, "until", "datetime"), "Optional"),
      read ? null : h("button", { class: "small", onclick: showSchedule }, "Next run"));
  }
  if (t.kind === "webhook") fields.push(
    field("Customer id is at", jin(t, "customer_path", "line", { path: true, placeholder: "customer_id" }), "Where in the posted JSON, such as user.id"),
    read ? null : h("div", { class: "row" },
      h("button", { class: "small edit", onclick: makeHook }, "Make its address"),
      h("button", { class: "small danger edit", onclick: removeHook }, "Remove the address")),
    h("p", { class: "note" }, "Making a new address stops the old one. The secret is shown once."));
  if (t.kind === "journey_finished") fields.push(
    field("Journey", jselect(t, "journey_id", [["", "Choose"]].concat((J.allJourneys || []).filter((x) => x.id !== J.id).map((x) => [x.id, x.name])))),
    field("When it", jselect(t, "status", [["", "finishes in any way"], ["completed", "completes"], ["exited", "exits early"], ["failed", "fails"]])));
  if (t.kind === "journey_finished" && !J.allJourneys) api("GET", "/v1/journeys").then((l) => { J.allJourneys = l; drawJProps(); }).catch(() => {});

  const r = g.reentry || { mode: "after_exit" };
  const reentry = h("select", {}, [["after_exit", "Again after leaving"], ["once", "Only once, ever"], ["always", "Every time, even in parallel"]].map(([v, l]) => h("option", { value: v, selected: r.mode === v }, l)));
  reentry.addEventListener("change", () => { g.reentry = reentry.value === "after_exit" ? { mode: "after_exit", cooldown_seconds: r.cooldown_seconds || 0 } : { mode: reentry.value }; changedJ(); drawJProps(); });
  const limit = g.entry_limit || {};
  return h("div", {},
    h("div", { class: "path" }, "Start"),
    field("Starts on", kind),
    fields,
    h("h3", {}, "Who may enter"),
    field("A customer may enter", reentry),
    r.mode === "after_exit" ? field("Wait after leaving (hours)", hoursInput(g.reentry || (g.reentry = { mode: "after_exit", cooldown_seconds: 0 }), "cooldown_seconds")) : null,
    field("Hold out (%)", jin(g, "holdout_percent", "number", { min: 0, max: 50 }), "Kept out at random to measure what the journey changes"),
    h("div", { class: "split" },
      field("Entry limit", limitInput(g, limit, "max_entries"), "Beyond it, entries wait in quarantine"),
      field("Per (hours)", limitInput(g, limit, "window_seconds", 3600))),
    goesTo(startOutput(), START));
}

function hoursInput(obj, name) {
  const el = h("input", { type: "number", min: 0, value: obj[name] ? obj[name] / 3600 : 0 });
  el.addEventListener("change", () => { obj[name] = Math.round(Number(el.value || 0) * 3600); changedJ(); });
  return el;
}

function limitInput(g, limit, name, scale = 1) {
  const el = h("input", { type: "number", min: 1, value: limit[name] ? limit[name] / scale : "" });
  el.addEventListener("change", () => {
    const l = g.entry_limit || { max_entries: 1000, window_seconds: 3600 };
    if (el.value === "") delete g.entry_limit;
    else { l[name] = Math.round(Number(el.value) * scale); g.entry_limit = l; }
    changedJ();
    drawJProps();
  });
  return el;
}

function stepPanel(n, read) {
  const id = h("input", { value: n.id });
  id.addEventListener("change", () => renameStep(n, id.value));
  const own = [];
  switch (n.kind) {
    case "message": own.push(messageFields(n)); break;
    case "delay": own.push(h("h3", {}, "How long"), waitEditor(n, false)); break;
    case "condition": own.push(field("Condition", conditionEditor2(n, "condition"))); break;
    case "split": own.push(h("h3", {}, "Branches"), (n.branches || []).map((b, i) => h("div", { class: "row" },
      h("span", {}, String.fromCharCode(65 + i)), jin(b, "weight", "number", { min: 1 }),
      h("button", { class: "small danger edit", onclick: () => { n.branches.splice(i, 1); changedJ(); drawJProps(); } }, "Remove"))),
      h("button", { class: "small edit", onclick: () => { n.branches.push({ weight: 50, next: "" }); changedJ(); drawJProps(); } }, "Add a branch"),
      h("p", { class: "note" }, "Weights are shares: the same customer always takes the same branch.")); break;
    case "wait_for_event": own.push(h("h3", {}, "Events"), (n.branches || []).map((b, i) => h("div", { class: "items" }, h("div", { class: "item" },
      field("Event type", jin(b, "event_type", "line", { keepEmpty: true, list: "event-names" })),
      field("Only when (condition JSON)", jin(b, "condition", "text", { json: true, code: true })),
      h("button", { class: "small danger edit", onclick: () => { n.branches.splice(i, 1); changedJ(); drawJProps(); } }, "Remove")))),
      h("button", { class: "small edit", onclick: () => { n.branches.push({ event_type: "", next: "" }); changedJ(); drawJProps(); } }, "Add an event"),
      field("Give up after (hours)", hoursInput(n, "timeout_seconds")),
      field("Count events reported up to (minutes) late", jin(n, "late_minutes", "number", { min: 0, max: 1440, placeholder: "0" }),
        "If they happened in time. Giving up waits that much longer.")); break;
    case "digest": own.push(field("Event type", jin(n, "event_type", "line", { keepEmpty: true, list: "event-names" })),
      h("h3", {}, "Collect for"), waitEditor(n.window || (n.window = { amount: 1, unit: "hours" }), false, true),
      field("At most", jin(n, "max", "number", { min: 1, max: 1000, placeholder: "100" })),
      h("p", { class: "note" }, "The next steps find them in vars.digest.events, and how many in vars.digest.count.")); break;
    case "webhook": own.push(
      field("Address", jin(n, "url", "line", { keepEmpty: true }), "May use Liquid, such as {{ customer.id }}"),
      field("Method", jselect(n, "method", [["POST", "POST"], ["PUT", "PUT"], ["PATCH", "PATCH"]], { fallback: "POST" })),
      field("Headers (JSON)", jin(n, "headers", "text", { json: true, code: true })),
      field("Body (JSON)", jin(n, "body", "text", { json: true, code: true }), "Without one, the customer id, event and variables are sent"),
      field("Sign with secret", jin(n, "signing_secret", "line", { placeholder: "CRM" }), "Uses PYOUTREACH_SECRET_<NAME> on the server, if it is assigned to you"),
      field("Keep the answer as", jin(n, "save_as", "line", { placeholder: "crm" }), "Then vars.crm in later steps")); break;
    case "exit": own.push(field("Reason", jin(n, "reason", "line", { keepEmpty: true }))); break;
  }
  return h("div", {},
    h("div", { class: "path" }, KIND_NAME[n.kind] || n.kind),
    field("Name", id),
    own,
    outputs(n).map((o) => goesTo(o, n.id)),
    n.kind === "delay" ? null : h("div", {},
      h("h3", {}, "Wait before this step"),
      n.wait ? waitEditor(n.wait, true) : h("button", { class: "small edit", onclick: () => { n.wait = { amount: 1, unit: "days" }; changedJ(); drawJProps(); } }, "Add a wait"),
      n.wait ? h("button", { class: "small danger edit", onclick: () => { delete n.wait; changedJ(); drawJProps(); } }, "No wait") : null),
    read ? null : h("div", { style: "margin-top:16px" }, h("button", { class: "danger", onclick: () => { if (confirm("Remove " + n.id + "?")) removeStep(n.id); } }, "Remove this step")));
}

function messageFields(n) {
  if (!J.templates) {
    J.templates = [];
    api("GET", "/v1/templates").then((t) => { J.templates = t; drawJProps(); }).catch(() => {});
    api("GET", "/v1/topics").then((t) => { J.topics = t; drawJProps(); }).catch(() => {});
  }
  const keys = [...new Set((J.templates || []).filter((t) => !n.channel || t.channel === n.channel).map((t) => t.key))];
  const topics = (J.topics || []).map((t) => t.key);
  return h("div", {},
    h("datalist", { id: "template-keys" }, keys.map((k) => h("option", { value: k }))),
    h("datalist", { id: "topic-keys" }, topics.map((k) => h("option", { value: k }))),
    field("Channel", jselect(n, "channel", [["email", "Email"], ["push", "Push"], ["sms", "SMS"], ["whatsapp", "WhatsApp"]])),
    field("Template", jin(n, "template", "line", { keepEmpty: true, list: "template-keys" }),
      n.template && n.channel === "email" ? h("a", { href: "#/email/" + encodeURIComponent(n.template) }, "Open in the Email Studio") : null),
    field("Purpose", jselect(n, "purpose", [["marketing", "Marketing: needs consent, counts against limits"], ["transactional", "Transactional: part of serving the customer"]], { fallback: "marketing" }),
      n.purpose === "transactional" ? "Marking marketing as transactional sends it to people who refused it." : null),
    field("Topic", jin(n, "topic", "line", { list: "topic-keys" }), "Marketing about a topic only goes to those who allow it"),
    h("h3", {}, "Go on only once it got somewhere"),
    field("Wait until it is", jselect(n, "wait_for", [["", "Sent is enough"], ["sent", "Sent"], ["delivered", "Delivered"], ["opened", "Opened"], ["clicked", "Clicked"]], {
      after: (v) => {
        if (v) { n.within = n.within || { amount: 2, unit: "days" }; n.on_timeout = n.on_timeout || ""; } else { delete n.within; delete n.on_timeout; }
      },
    }), n.wait_for === "delivered" ? "Needs your provider's delivery reports, sent as events." : null),
    n.wait_for ? h("div", {}, h("p", { class: "note" }, "Within:"), waitEditor(n.within, false, true),
      ["opened", "clicked", "delivered"].includes(n.wait_for) ? h("label", { class: "row" }, flagBox(n, "ignore_scanner_opens"), "Leave out mail scanner opens (right after sending, or marked as machine opens)") : null,
      field("Count opens reported up to (minutes) late", jin(n, "late_minutes", "number", { min: 0, max: 1440, placeholder: "0" }),
        "If they happened in time. The other way waits that much longer.")) : null);
}

// A checkbox for a true-or-absent flag.
function flagBox(obj, name) {
  const box = h("input", { type: "checkbox", checked: !!obj[name] });
  box.addEventListener("change", () => { if (box.checked) obj[name] = true; else delete obj[name]; changedJ(); drawJProps(); });
  return box;
}

// A wait: an interval or a date in the data, then a local time, weekdays,
// and the customer's best hour.
function waitEditor(w, ownWait, plain) {
  const mode = h("select", {}, h("option", { value: "for", selected: !w.until }, "For a while"), h("option", { value: "until", selected: !!w.until }, "Until a date in the data"));
  mode.addEventListener("change", () => {
    if (mode.value === "until") { delete w.amount; delete w.seconds; w.until = "event.date"; w.unit = w.unit || "days"; } else { delete w.until; delete w.offset; w.amount = 1; }
    changedJ(); drawJProps();
  });
  const days = h("div", { class: "row", style: "flex-wrap:wrap" }, DAYS.map((d) => {
    const box = h("input", { type: "checkbox", checked: (w.weekdays || []).includes(d) });
    box.addEventListener("change", () => {
      const set = new Set(w.weekdays || []);
      if (box.checked) set.add(d); else set.delete(d);
      w.weekdays = DAYS.filter((x) => set.has(x));
      if (!w.weekdays.length) delete w.weekdays;
      changedJ(); drawJProps();
    });
    return h("label", { class: "row" }, box, d);
  }));
  const best = h("input", { type: "checkbox", checked: !!w.best_time });
  best.addEventListener("change", () => {
    if (best.checked) { w.best_time = { within_hours: 24 }; delete w.at; } else delete w.best_time;
    changedJ(); drawJProps();
  });
  const quiet = h("input", { type: "checkbox", checked: !!(w.best_time && (w.best_time.avoid_hours || []).length) });
  quiet.addEventListener("change", () => {
    if (quiet.checked) w.best_time.avoid_hours = [22, 23, 0, 1, 2, 3, 4, 5, 6]; else delete w.best_time.avoid_hours;
    changedJ(); drawJProps();
  });
  return h("div", { class: "card", style: "padding:10px" },
    plain ? null : field("Wait", mode),
    w.until
      ? h("div", {},
        field("Date at", jin(w, "until", "line", { keepEmpty: true, placeholder: "event.appointment_at" }), "In event., customer. or vars."),
        h("div", { class: "split" }, field("Offset", jin(w, "offset", "number", { placeholder: "-1 is before" })), field("Unit", jselect(w, "unit", UNITS.map((u) => [u, u]), { fallback: "days" }))))
      : h("div", { class: "split" }, field("Amount", jin(w, "amount", "number", { min: 0 })), field("Unit", jselect(w, "unit", UNITS.map((u) => [u, u]), { fallback: "days" }))),
    plain ? null : h("div", {},
      w.best_time ? null : field("Then at (their time)", jin(w, "at", "line", { placeholder: "09:00" })),
      field("Only on", days),
      field("Time zone if theirs is not known", jin(w, "timezone", "line", { placeholder: "Europe/Berlin" })),
      ownWait || !plain ? h("label", { class: "row" }, best, "Send at the hour they usually react") : null,
      w.best_time ? h("div", {},
        field("Move by at most (hours)", jin(w.best_time, "within_hours", "number", { min: 1, max: 168 })),
        field("On", jselect(w.best_time, "days", [["any", "Any day"], ["weekdays", "Weekdays only"], ["weekends", "Weekends only"]], { fallback: "any", after: (v) => { if (v === "any") delete w.best_time.days; } }),
          "Weekdays and weekends are learned apart. If no allowed day is in reach, the next one is used."),
        field("The message hopes for", jselect(w.best_time, "goal", [["any", "Anything"], ["read", "Being read"], ["click", "A click"], ["reply", "An answer"]], { fallback: "any", after: (v) => { if (v === "any") delete w.best_time.goal; } })),
        h("label", { class: "row" }, quiet, "Never between 22:00 and 07:00"),
        h("p", { class: "note" }, "From each customer's opens, clicks and answers, on this channel above all, blended with everyone's while they have little history. Mail scanners are left out, quiet hours are kept, and an answer on WhatsApp goes while free text may still be sent.")) : null));
}

// A simple condition builder, with JSON for anything more.
function conditionEditor2(obj, name) {
  const c = obj[name] || (obj[name] = { compare: { source: "event", path: [""], op: "exists" } });
  const what = h("select", {},
    h("option", { value: "compare", selected: !!c.compare }, "A field compares"),
    h("option", { value: "engaged", selected: !!c.engaged }, "An earlier message got somewhere"));
  what.addEventListener("change", () => {
    obj[name] = what.value === "engaged" ? { engaged: { step: "", reached: "opened" } } : { compare: { source: "event", path: [""], op: "exists" } };
    changedJ(); drawJProps();
  });
  if (c.engaged) {
    const e = c.engaged;
    const steps = graphNow().nodes.filter((m) => m.kind === "message").map((m) => [m.id, m.id]);
    return h("div", {}, what,
      field("Message step", jselect(e, "step", [["", "Choose"]].concat(steps), { keepEmpty: true })),
      field("Was", jselect(e, "reached", [["sent", "Sent"], ["delivered", "Delivered"], ["opened", "Opened"], ["clicked", "Clicked"]])),
      h("label", { class: "row" }, flagBox(e, "ignore_scanner_opens"), "Leave out mail scanner opens"),
      h("p", { class: "note" }, "Asks about the message this step sent last in this run, by now. A click counts as an open."));
  }
  if (!c.compare) return jin(obj, name, "text", { json: true, code: true });
  const k = c.compare;
  const ops = ["eq", "ne", "gt", "gte", "lt", "lte", "contains", "starts_with", "in", "exists", "not_exists", "before", "after"];
  const value = h("input", { value: k.value === undefined ? "" : JSON.stringify(k.value), placeholder: '"IN" or 10 or ["a","b"]' });
  value.addEventListener("change", () => {
    if (!value.value.trim()) delete k.value;
    else try { k.value = JSON.parse(value.value); } catch { k.value = value.value; }
    changedJ(); drawJProps();
  });
  const raw = h("button", { class: "small edit", onclick: () => { obj[name] = { all: [c] }; changedJ(); drawJProps(); } }, "More conditions (JSON)");
  return h("div", {}, what,
    h("div", { class: "split" }, jselect(k, "source", [["event", "Event"], ["profile", "Customer"], ["vars", "Variables"]]), jselect(k, "op", ops.map((o) => [o, o.replace("_", " ")]))),
    field("Field", jin(k, "path", "line", { path: true, placeholder: k.source === "profile" ? "core/person@1.0.country" : "total" }), k.source === "profile" ? "Profile groups have dots in their names: the path is split on every dot" : null),
    ["exists", "not_exists"].includes(k.op) ? null : field("Value", value),
    raw);
}

// ---- Checking, saving, publishing ----

function cleanGraph() {
  const g = clone(J.graph);
  for (const k of Object.keys(g.layout || {})) if (k !== START && !g.nodes.some((n) => n.id === k)) delete g.layout[k];
  return g;
}

async function check(quiet) {
  const r = await (quiet ? api("POST", "/v1/journeys/validate", cleanGraph()).catch(() => null) : attempt(() => api("POST", "/v1/journeys/validate", cleanGraph())));
  if (!r || !J) return r;
  J.issues = r.issues;
  J.warnings = r.warnings || [];
  if (!quiet) toast(r.valid ? "It checks out" : r.issues.length + " to fix", !r.valid);
  drawJHead();
  drawBoard();
  drawJProps();
  return r;
}

async function saveJourney() {
  const j = await attempt(() => api("PUT", "/v1/journeys/" + J.id + "/draft", { graph: cleanGraph(), expected_revision: J.revision }), "Saved");
  if (!j) return false;
  J.journey = j;
  J.revision = j.draft_revision;
  J.dirty = false;
  drawJHead();
  return true;
}

async function publishJourney() {
  if (J.dirty && !(await saveJourney())) return;
  const r = await check(true);
  if (r && !r.valid) return toast("Fix what is listed first", true);
  if (!confirm("Publish? New customers start on the new version; those already in it finish on theirs.")) return;
  const v = await attempt(() => api("POST", "/v1/journeys/" + J.id + "/publish"), "Published");
  if (!v) return;
  J.journey = await api("GET", "/v1/journeys/" + J.id);
  J.versions = null;
  drawJHead();
}

async function archiveJourney() {
  const cancel = confirm("Archive this journey. No one new enters, and it leaves the list once everyone inside has finished.\n\nOK: stop everyone inside now.\nCancel: let them finish first.");
  const audiences = confirm("Also archive the audiences only this journey uses? Their members are kept aside and come back if you restore them.");
  const r = await attempt(() => api("POST", "/v1/journeys/" + J.id + "/archive", { running: cancel ? "cancel" : "finish", audiences }),
    "Archiving");
  if (!r) return;
  toast(r.state === "archived" ? "Archived" : r.still_in_it + " people still inside; it is archived once they finish");
  J.journey = await api("GET", "/v1/journeys/" + J.id);
  drawJHead();
}

async function restoreJourney(id) {
  const j = await attempt(() => api("POST", "/v1/journeys/" + id + "/restore"), "Restored; publish it when you want it live again");
  if (!j) return;
  if (J.id === id) { J.journey = j; drawJHead(); } else journeysPage();
}

async function unpublishJourney() {
  if (!confirm("Stop this journey? No one new enters. Those inside finish.")) return;
  const j = await attempt(() => api("POST", "/v1/journeys/" + J.id + "/unpublish"), "Stopped");
  if (j) { J.journey = j; drawJHead(); }
}

async function makeHook() {
  if (!confirm("Make a new address? Any old one stops working.")) return;
  const r = await attempt(() => api("POST", "/v1/journeys/" + J.id + "/hook"));
  if (!r) return;
  const url = location.origin + r.path;
  const dialog = h("dialog", {},
    h("h1", {}, "The journey's address"),
    h("p", {}, "Post JSON here from any system. It is shown only now: keep it like a password."),
    h("textarea", { class: "code", readonly: true }, url),
    h("p", { class: "note" }, "Send Idempotency-Key so a retry enters once. The journey must be published to start."),
    h("div", { class: "row" }, h("span", { class: "grow" }), h("button", { onclick: () => dialog.close() }, "Done")));
  dialog.addEventListener("close", () => dialog.remove());
  document.body.append(dialog);
  dialog.showModal();
}

async function removeHook() {
  if (!confirm("Remove the address? Systems posting to it are refused.")) return;
  await attempt(() => api("DELETE", "/v1/journeys/" + J.id + "/hook"), "Removed");
}

async function showSchedule() {
  const s = await attempt(() => api("GET", "/v1/journeys/" + J.id + "/schedule"));
  if (s) toast(s.next_run_at ? "Next run " + when(s.next_run_at) + (s.entered ? ", " + s.entered + " entered so far" : "") : "No run planned: publish it first");
}

// ---- Results and runs on the canvas ----

async function toggleOverlay() {
  if (J.overlay) { J.overlay = null; drawJHead(); drawBoard(); return; }
  if (!J.journey.published_version) return toast("Publish it first: results are for published versions", true);
  const version = J.viewing ? "&version=" + J.viewing.version : "";
  const r = await attempt(() => api("GET", "/v1/analytics/steps?journey_id=" + J.id + version));
  if (!r) return;
  J.overlay = r;
  toast("Version " + r.version + ": " + r.entries + " entered in the last 90 days");
  drawJHead();
  drawBoard();
}

async function runsPanel() {
  const list = await attempt(() => api("GET", "/v1/executions?journey_id=" + J.id + "&limit=50"));
  if (!list) return;
  const customer = h("input", { placeholder: "Customer id" });
  const table = h("div", {});
  const draw = (rows) => table.replaceChildren(rows.length
    ? h("table", { class: "list" }, h("tr", {}, ["Customer", "State", "At", "Started"].map((t) => h("th", {}, t))),
      rows.map((e) => h("tr", {},
        h("td", {}, h("a", { href: "#", onclick: (ev) => { ev.preventDefault(); dialog.close(); showRun(e.id); } }, e.customer_id)),
        h("td", {}, h("span", { class: "tag" }, e.status)),
        h("td", {}, e.current_node || ""),
        h("td", {}, when(e.created_at)))))
    : h("p", { class: "note" }, "No runs."));
  draw(list);
  customer.addEventListener("change", async () => {
    const q = customer.value.trim() ? "&customer_id=" + encodeURIComponent(customer.value.trim()) : "";
    const rows = await attempt(() => api("GET", "/v1/executions?journey_id=" + J.id + "&limit=50" + q));
    if (rows) draw(rows);
  });
  const dialog = h("dialog", {},
    h("h1", {}, "Runs"),
    h("div", { class: "bar" }, customer),
    table,
    h("div", { class: "row", style: "margin-top:12px" }, h("span", { class: "grow" }),
      J.run ? h("button", { onclick: () => { J.run = null; dialog.close(); drawBoard(); } }, "Clear the path") : null,
      h("button", { onclick: () => dialog.close() }, "Close")));
  dialog.addEventListener("close", () => dialog.remove());
  document.body.append(dialog);
  dialog.showModal();
}

// Lights up the way one customer went, and lists every step with its detail.
async function showRun(id) {
  const r = await attempt(() => api("GET", "/v1/executions/" + id));
  if (!r) return;
  const steps = (r.steps || []).filter((s) => s.phase === "done");
  const pairs = new Set();
  const order = steps.map((s) => s.node_id);
  if (order.length) pairs.add(START + ">" + order[0]);
  for (let i = 1; i < order.length; i++) pairs.add(order[i - 1] + ">" + order[i]);
  J.run = { steps: r.steps || [], pairs };
  drawBoard();
  // The run's own fields are at the top level.
  const e = r;
  const act = (a) => attempt(() => api("POST", "/v1/executions/" + id + "/" + a), "Done").then((x) => x && (dialog.close(), showRun(id)));
  const dialog = h("dialog", {},
    h("h1", {}, e.customer_id + ": " + e.status),
    h("p", { class: "note" }, "Version " + e.version + ", started " + when(e.created_at) + (e.last_error ? ". " + e.last_error : "")),
    h("table", { class: "list" }, h("tr", {}, ["Step", "", "When", "Detail"].map((t) => h("th", {}, t))),
      (r.steps || []).map((s) => h("tr", {}, h("td", {}, s.node_id), h("td", {}, s.phase), h("td", {}, when(s.created_at)),
        h("td", {}, h("code", { style: "font-size:11px;white-space:pre-wrap" }, JSON.stringify(s.detail)))))),
    (r.messages || []).length ? h("div", {}, h("h3", {}, "Messages"), r.messages.map((m) => h("div", {}, m.channel + " " + m.template + ": " + m.status + (m.detail && m.detail.reason ? " (" + m.detail.reason + ")" : "")))) : null,
    h("div", { class: "row", style: "margin-top:12px" },
      ["pending", "waiting", "running"].includes(e.status) ? h("button", { onclick: () => act("pause") }, "Pause") : null,
      e.status === "paused" ? h("button", { onclick: () => act("resume") }, "Resume") : null,
      e.status === "failed" ? h("button", { onclick: () => act("retry") }, "Retry") : null,
      !["completed", "exited", "cancelled", "failed"].includes(e.status) ? h("button", { class: "danger", onclick: () => confirm("Cancel this run?") && act("cancel") }, "Cancel") : null,
      h("span", { class: "grow" }),
      h("button", { onclick: () => dialog.close() }, "Close")));
  dialog.addEventListener("close", () => dialog.remove());
  document.body.append(dialog);
  dialog.showModal();
}

window.addEventListener("resize", () => { if (J) drawEdges(); });

PAGES.journeys = journeysPage;
PAGES.journey = journeyPage;
