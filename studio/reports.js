// PyOutreach Studio: the analytics reports, drawn from GET /v1/analytics/:report.
// Charts are plain SVG; every chart has a table beside or under it.
"use strict";

const R = { days: 30, goal: "", goals: null, journeys: null };

const REPORTS = [
  ["overview", "Overview"],
  ["journeys", "Journeys"],
  ["funnel", "Funnel"],
  ["attribution", "Attribution"],
  ["paths", "Paths"],
  ["cohorts", "Cohorts"],
  ["retention", "Retention"],
  ["lift", "Lift"],
  ["overlap", "Overlap"],
  ["frequency", "Frequency"],
  ["experiments", "Experiments"],
  ["best-time", "Send times"],
  ["freshness", "Late data"],
  ["goals", "Goals"],
];

const pct = (v) => (v === null || v === undefined || Number.isNaN(v) ? "" : (v * 100).toFixed(1) + "%");
const num = (v) => (v === null || v === undefined ? "" : Number(v).toLocaleString(undefined, { maximumFractionDigits: 2 }));
const money = (m) => Object.entries(m || {}).map(([c, v]) => num(v) + " " + c).join(", ");
const secs = (s) => (s === null || s === undefined ? "" : s < 3600 ? Math.round(s / 60) + " min" : s < 172800 ? (s / 3600).toFixed(1) + " h" : (s / 86400).toFixed(1) + " days");

function period() {
  const to = new Date();
  const from = new Date(to.getTime() - R.days * 86400000);
  return "from=" + encodeURIComponent(from.toISOString()) + "&to=" + encodeURIComponent(to.toISOString());
}

async function report(name, params = {}) {
  const q = [period()];
  // The goal chosen above, unless the report is given its own or none.
  const all = Object.assign({ goal: R.goal }, params);
  for (const [k, v] of Object.entries(all)) if (v !== undefined && v !== "" && v !== false) q.push(k + "=" + encodeURIComponent(v));
  return api("GET", "/v1/analytics/" + name + "?" + q.join("&"));
}

function table(cols, rows) {
  return h("table", { class: "list" },
    h("tr", {}, cols.map((c) => h("th", { class: c.num ? "num" : "" }, c.label))),
    rows.length ? rows.map((r) => h("tr", {}, cols.map((c) => h("td", { class: c.num ? "num" : "" }, c.get(r))))) : h("tr", {}, h("td", { colspan: cols.length, class: "note" }, "Nothing here.")));
}

function sel(options, value, onchange) {
  const el = h("select", {}, options.map(([v, l]) => h("option", { value: v, selected: String(value) === String(v) }, l)));
  el.addEventListener("change", () => onchange(el.value));
  return el;
}

// ---- Charts ----

// One series over days: a 2px line, a hover crosshair and tooltip, and the
// days that stand out marked.
function lineChart(points, label, marks = []) {
  const W = 900, H = 260, L = 48, B = 26, T = 12, Rt = 12;
  const max = Math.max(1, ...points.map((p) => p.v));
  const step = niceStep(max);
  const top = Math.ceil(max / step) * step;
  const x = (i) => L + (points.length < 2 ? 0 : (i * (W - L - Rt)) / (points.length - 1));
  const y = (v) => T + (H - T - B) * (1 - v / top);
  const ns = "http://www.w3.org/2000/svg";
  const svg = document.createElementNS(ns, "svg");
  svg.setAttribute("viewBox", `0 0 ${W} ${H}`);
  svg.setAttribute("role", "img");
  svg.setAttribute("aria-label", label + " by day");
  let inner = "";
  for (let v = 0; v <= top + 1e-9; v += step) {
    inner += `<line x1="${L}" x2="${W - Rt}" y1="${y(v)}" y2="${y(v)}" stroke="var(--grid)"/>`;
    inner += `<text x="${L - 6}" y="${y(v) + 4}" text-anchor="end">${num(v)}</text>`;
  }
  const every = Math.max(1, Math.ceil(points.length / 8));
  points.forEach((p, i) => { if (i % every === 0) inner += `<text x="${x(i)}" y="${H - 6}" text-anchor="middle">${p.label.slice(5)}</text>`; });
  if (points.length) {
    inner += `<path d="${points.map((p, i) => (i ? "L" : "M") + x(i) + "," + y(p.v)).join(" ")}" fill="none" stroke="var(--series-1)" stroke-width="2" stroke-linejoin="round"/>`;
  }
  for (const m of marks) {
    const i = points.findIndex((p) => p.label === m.day);
    if (i >= 0) inner += `<circle cx="${x(i)}" cy="${y(points[i].v)}" r="5" fill="var(--series-2)" stroke="var(--surface-1)" stroke-width="2"><title>Unusual: ${num(m.value)} where about ${num(m.expected)} was usual</title></circle>`;
  }
  inner += `<line class="cross" x1="0" x2="0" y1="${T}" y2="${H - B}" stroke="var(--text-secondary)" stroke-dasharray="3 3" visibility="hidden"/><circle class="dot" r="4" fill="var(--series-1)" stroke="var(--surface-1)" stroke-width="2" visibility="hidden"/>`;
  svg.innerHTML = inner;
  const tip = h("div", { class: "tip" });
  const box = h("div", { class: "chart viz-root" }, svg, tip);
  svg.addEventListener("mousemove", (ev) => {
    if (!points.length) return;
    const r = svg.getBoundingClientRect();
    const sx = ((ev.clientX - r.left) / r.width) * W;
    const i = Math.max(0, Math.min(points.length - 1, Math.round(((sx - L) / (W - L - Rt)) * (points.length - 1))));
    const p = points[i];
    const cross = svg.querySelector(".cross"), dot = svg.querySelector(".dot");
    cross.setAttribute("x1", x(i)); cross.setAttribute("x2", x(i)); cross.setAttribute("visibility", "visible");
    dot.setAttribute("cx", x(i)); dot.setAttribute("cy", y(p.v)); dot.setAttribute("visibility", "visible");
    tip.textContent = p.label + ": " + num(p.v) + " " + label;
    tip.style.display = "block";
    tip.style.left = (x(i) / W) * r.width + 12 + "px";
    tip.style.top = (y(p.v) / H) * r.height + 12 + "px";
  });
  svg.addEventListener("mouseleave", () => {
    tip.style.display = "none";
    for (const c of svg.querySelectorAll(".cross, .dot")) c.setAttribute("visibility", "hidden");
  });
  return box;
}

function niceStep(max) {
  const raw = max / 4;
  const p = Math.pow(10, Math.floor(Math.log10(raw)));
  return [1, 2, 5, 10].map((m) => m * p).find((s) => s >= raw) || p * 10;
}

// Vertical bars, one per item: anchored at zero, rounded at the data end,
// a 2px gap between them, a tooltip on each.
function barChart(items, label, highlight) {
  const W = 900, H = 220, L = 40, B = 24, T = 10;
  const max = Math.max(1e-9, ...items.map((i) => i.v));
  const step = niceStep(max);
  const top = Math.ceil(max / step) * step;
  const bw = (W - L) / items.length;
  const y = (v) => T + (H - T - B) * (1 - v / top);
  let inner = "";
  for (let v = 0; v <= top + 1e-12; v += step) {
    inner += `<line x1="${L}" x2="${W}" y1="${y(v)}" y2="${y(v)}" stroke="var(--grid)"/><text x="${L - 6}" y="${y(v) + 4}" text-anchor="end">${label === "%" ? Math.round(v * 100) + "%" : num(v)}</text>`;
  }
  items.forEach((it, i) => {
    const x = L + i * bw + 1, w = Math.max(1, bw - 2), y0 = y(0), y1 = y(it.v), r = Math.min(4, w / 2, y0 - y1);
    const fill = highlight === i ? "var(--series-2)" : "var(--series-1)";
    inner += `<path d="M${x},${y0} V${y1 + r} Q${x},${y1} ${x + r},${y1} H${x + w - r} Q${x + w},${y1} ${x + w},${y1 + r} V${y0} Z" fill="${fill}"><title>${it.label}: ${it.tip || num(it.v)}</title></path>`;
    if (items.length <= 24 || i % 2 === 0) inner += `<text x="${x + w / 2}" y="${H - 6}" text-anchor="middle">${it.label}</text>`;
  });
  const svg = document.createElementNS("http://www.w3.org/2000/svg", "svg");
  svg.setAttribute("viewBox", `0 0 ${W} ${H}`);
  svg.setAttribute("role", "img");
  svg.innerHTML = inner;
  return h("div", { class: "chart viz-root" }, svg);
}

// A horizontal meter in a table cell, for comparing rows at a glance.
function meter(share, text) {
  return h("span", {}, h("span", { class: "meter", style: `width:${Math.max(2, Math.round(share * 160))}px` }), text);
}

function heatColor(v) {
  const steps = ["var(--seq-0)", "var(--seq-1)", "var(--seq-2)", "var(--seq-3)", "var(--seq-4)"];
  return steps[Math.min(4, Math.floor(v * 5))];
}

// ---- The page ----

async function reportsPage(which = "overview") {
  if (!R.goals) R.goals = await api("GET", "/v1/analytics/goals").catch(() => []);
  const tabs = h("nav", { class: "rtabs" }, REPORTS.map(([k, l]) => h("a", { href: "#/reports/" + k, class: k === which ? "on" : "" }, l)));
  const goal = sel([["", R.goals.length ? "No goal" : "No goals yet"]].concat(R.goals.map((g) => [g.key, g.name])), R.goal, (v) => { R.goal = v; reportsPage(which); });
  const days = sel([[7, "Last 7 days"], [30, "Last 30 days"], [90, "Last 90 days"], [365, "Last year"]], R.days, (v) => { R.days = +v; reportsPage(which); });
  const body = h("div", {}, h("p", { class: "note" }, "Working it out."));
  main().replaceChildren(...kids(
    h("div", { class: "bar" }, h("h1", { class: "grow", style: "margin:0" }, "Reports"), field("Period", days), field("Conversion goal", goal)),
    tabs, body));
  try {
    const draw = REPORT_PAGES[which] || REPORT_PAGES.overview;
    body.replaceChildren(...kids(await draw()));
  } catch (e) {
    body.replaceChildren(h("div", { class: "card" }, h("p", {}, problem(e))));
  }
}

function needGoal() {
  return h("div", { class: "card" }, h("p", {}, "This report counts conversions: choose a goal above, or make one under Goals."), h("a", { class: "button", href: "#/reports/goals" }, "Goals"));
}

async function journeyList() {
  if (!R.journeys) R.journeys = await api("GET", "/v1/journeys");
  return R.journeys;
}

const METRICS = [
  ["entries", "Entered journeys"],
  ["completed", "Completed"],
  ["messages_sent", "Messages sent"],
  ["messages_failed", "Messages failed"],
  ["unsubscribed", "Unsubscribed"],
  ["failed_runs", "Runs failed"],
  ["conversions", "Conversions"],
];

const REPORT_PAGES = {
  async overview() {
    const r = await report("overview");
    const metrics = METRICS.filter(([k]) => r.days.length && k in r.days[0]);
    R.metric = metrics.some(([k]) => k === R.metric) ? R.metric : "entries";
    const totals = Object.fromEntries(metrics.map(([k]) => [k, r.days.reduce((a, d) => a + (d[k] || 0), 0)]));
    const name = metrics.find(([k]) => k === R.metric)[1];
    const holder = h("div", {});
    const draw = () => {
      const pts = r.days.map((d) => ({ label: d.day, v: d[R.metric] || 0 }));
      const marks = r.unusual.filter((u) => u.metric === R.metric);
      holder.replaceChildren(
        h("div", { class: "tiles" }, metrics.map(([k, l]) => h("button", { class: "tile" + (k === R.metric ? " on" : ""), onclick: () => { R.metric = k; draw(); } }, h("div", { class: "v" }, num(totals[k])), h("div", { class: "l" }, l)))),
        h("h2", {}, metrics.find(([k]) => k === R.metric)[1] + " by day"),
        lineChart(pts, name.toLowerCase(), marks),
        r.provisional_since ? h("p", { class: "note" }, "Data is still coming in: numbers from " + when(r.provisional_since) + " on may still grow, as 95% of events reach us within " + secs(r.p95_late_seconds) + " of happening. Those days are not judged to stand out yet. See Late data.") : null,
        r.unusual.length ? h("div", {}, h("h3", {}, "Days that stand out"), table([
          { label: "Day", get: (u) => u.day }, { label: "Measure", get: (u) => (METRICS.find((m) => m[0] === u.metric) || [0, u.metric])[1] },
          { label: "Was", num: true, get: (u) => num(u.value) }, { label: "Usual", num: true, get: (u) => num(u.expected) }], r.unusual)) : h("p", { class: "note" }, "No day stands out from the four weeks before it."),
        h("details", {}, h("summary", {}, "As a table"), table([{ label: "Day", get: (d) => d.day }].concat(metrics.map(([k, l]) => ({ label: l, num: true, get: (d) => num(d[k]) }))), r.days)));
    };
    draw();
    return holder;
  },

  async journeys() {
    R.byVersion = R.byVersion || false;
    const r = await report("journeys", { by: R.byVersion ? "version" : undefined });
    // One row per journey, one channel at a time: rates of two channels do not add up.
    const used = ["email", "whatsapp", "push", "sms"].filter((c) => r.journeys.some((j) => j.messages[c]));
    if (!used.includes(R.channel)) R.channel = used[0] || "email";
    const sent = (j) => j.messages[R.channel] || {};
    const names = { email: "Email", whatsapp: "WhatsApp", push: "Push", sms: "SMS" };
    const maxEntries = Math.max(1, ...r.journeys.map((j) => j.entries));
    return h("div", {},
      h("div", { class: "filters" }, h("label", { class: "row" }, (() => { const b = h("input", { type: "checkbox", checked: R.byVersion }); b.addEventListener("change", () => { R.byVersion = b.checked; reportsPage("journeys"); }); return b; })(), "Each version apart"),
        used.length > 1 ? field("Messages by", sel(used.map((c) => [c, names[c]]), R.channel, (v) => { R.channel = v; reportsPage("journeys"); })) : null),
      table([
        { label: "Journey", get: (j) => h("a", { href: "#/journey/" + j.journey_id }, j.journey + (j.version ? " v" + j.version : "")) },
        { label: "Entered", get: (j) => meter(j.entries / maxEntries, num(j.entries)) },
        { label: "In it now", num: true, get: (j) => num(j.active) },
        { label: "Completed", num: true, get: (j) => pct(j.completion_rate) },
        { label: "Failed", num: true, get: (j) => num(j.failed) },
        { label: "Time to complete", num: true, get: (j) => secs(j.average_seconds_to_complete) },
        { label: names[R.channel] + " sent", num: true, get: (j) => num(sent(j).sent) },
        { label: "Opened", num: true, get: (j) => pct(sent(j).open_rate) },
        { label: "Clicked", num: true, get: (j) => pct(sent(j).click_rate) },
        R.channel === "whatsapp" ? { label: "Replied", num: true, get: (j) => pct(sent(j).reply_rate) } : null,
        { label: "Unsubscribed", num: true, get: (j) => pct(sent(j).unsubscribe_rate) },
        R.goal ? { label: "Converted", num: true, get: (j) => pct(j.conversion && j.conversion.conversion_rate) } : null,
      ].filter(Boolean), r.journeys),
      h("p", { class: "note" }, R.channel === "whatsapp" ? "Only people who share read receipts count as opened. Replied: they wrote back within a day." : "Opens are counted from images, which mail scanners and privacy features load: treat open rates as high."));
  },

  async funnel() {
    R.steps = R.steps || "journey.entered,message.clicked";
    const names = await report("event-names", { goal: false }).catch(() => ({ events: [] }));
    const input = h("input", { value: R.steps, list: "event-names" });
    const window = h("input", { type: "number", value: R.window || 30, min: 1, max: 366 });
    const go = () => { R.steps = input.value; R.window = +window.value; reportsPage("funnel"); };
    const r = await report("funnel", { steps: R.steps, window_days: R.window || 30, goal: false });
    return h("div", {},
      h("datalist", { id: "event-names" }, (names.events || []).map((e) => h("option", { value: e.event_name || e.name || e[0] }))),
      h("div", { class: "filters" }, field("Events in order, separated by commas", input), field("Within (days of the first)", window), h("button", { onclick: go }, "Show")),
      table([
        { label: "Step", get: (s) => s.event },
        { label: "People", get: (s) => meter(s.share_of_first, num(s.people)) },
        { label: "Of the first", num: true, get: (s) => pct(s.share_of_first) },
        { label: "Of the step before", num: true, get: (s) => pct(s.share_of_previous) },
        { label: "Lost", num: true, get: (s) => num(s.lost) },
        { label: "Typical time from the step before", num: true, get: (s) => secs(s.median_seconds_from_previous) },
      ], r.steps));
  },

  async attribution() {
    if (!R.goal) return needGoal();
    R.touch = R.touch || "engaged";
    R.attrBy = R.attrBy || "source";
    const r = await report("attribution", { touch: R.touch, by: R.attrBy });
    const models = r.groups.length ? Object.keys(r.groups[0].models) : [];
    return h("div", {},
      h("div", { class: "filters" },
        field("Touches that count", sel([["engaged", "Clicks and replies"], ["seen", "Also opens"], ["sent", "Every message sent"], ["visit", "Visits only"]], R.touch, (v) => { R.touch = v; reportsPage("attribution"); })),
        field("By", sel(["source", "medium", "campaign", "channel", "journey", "step", "touchpoint"].map((x) => [x, x]), R.attrBy, (v) => { R.attrBy = v; reportsPage("attribution"); }))),
      h("p", {}, num(r.attributed.conversions) + " of " + num(r.total.conversions) + " conversions had a touch in the " + r.lookback_days + " days before."),
      table([{ label: R.attrBy, get: (g) => Object.values(g.group).join(" / ") }, { label: "Conversions it was part of", num: true, get: (g) => num(g.conversions_involved) }]
        .concat(models.map((m) => ({ label: m.replace("_", " "), num: true, get: (g) => num(g.models[m].conversions) }))), r.groups),
      h("p", { class: "note" }, r.note));
  },

  async paths() {
    if (!R.goal) return needGoal();
    const r = await report("paths");
    return table([
      { label: "Route", get: (p) => p.path.join(" > ") },
      { label: "Conversions", num: true, get: (p) => num(p.conversions) },
      { label: "Revenue", num: true, get: (p) => money(p.revenue) },
      { label: "Typical time", num: true, get: (p) => secs(p.average_seconds) },
    ], r.paths || []);
  },

  async cohorts() {
    if (!R.goal) return needGoal();
    R.cohortBy = R.cohortBy || "week";
    R.start = R.start || "first_touch";
    const r = await report("cohorts", { by: R.cohortBy, start: R.start });
    const o = r.overall;
    const cols = [
      { label: "Group", get: (c) => Object.values(c.group || {}).join(" / ") || "Everyone" },
      { label: "People", num: true, get: (c) => num(c.members) },
      { label: "Converted", get: (c) => meter(c.conversion_rate, pct(c.conversion_rate)) },
      { label: "Expected once time is up", num: true, get: (c) => pct(c.expected_rate) },
      { label: "Still have time", num: true, get: (c) => num(c.still_open) },
      { label: "Revenue per person", num: true, get: (c) => money(c.revenue_per_member) },
      { label: "Typical time to convert", num: true, get: (c) => c.time_to_convert ? secs(c.time_to_convert.median_seconds) : "" },
    ];
    return h("div", {},
      h("div", { class: "filters" },
        field("Clock starts at", sel([["first_touch", "First visit"], ["journey_entry", "Entering a journey"], ["first_interaction", "First interaction"], ["last_interaction", "Last interaction"]], R.start, (v) => { R.start = v; reportsPage("cohorts"); })),
        field("Group by", sel(["week", "month", "day", "source", "medium", "campaign", "journey", "version"].map((x) => [x, x]), R.cohortBy, (v) => { R.cohortBy = v; reportsPage("cohorts"); }))),
      h("div", { class: "tiles" },
        h("div", { class: "tile" }, h("div", { class: "v" }, num(o.members)), h("div", { class: "l" }, "People")),
        h("div", { class: "tile" }, h("div", { class: "v" }, pct(o.conversion_rate)), h("div", { class: "l" }, "Converted in " + r.window_days + " days")),
        h("div", { class: "tile" }, h("div", { class: "v" }, money(o.revenue_per_member) || "0"), h("div", { class: "l" }, "Revenue per person"))),
      table(cols, r.groups));
  },

  async retention() {
    R.event = R.event || "message.clicked";
    const input = h("input", { value: R.event });
    const r = await report("retention", { event: R.event, goal: false });
    const weeks = Math.max(0, ...r.cohorts.map((c) => c.weeks.length));
    return h("div", {},
      h("div", { class: "filters" }, field("Coming back means", input), h("button", { onclick: () => { R.event = input.value; reportsPage("retention"); } }, "Show")),
      h("table", { class: "list heat" },
        h("tr", {}, h("th", {}, "Started in week"), h("th", { class: "num" }, "People"), Array.from({ length: weeks }, (_, i) => h("th", { class: "num" }, "Week " + i))),
        r.cohorts.map((c) => h("tr", {}, h("td", {}, c.cohort), h("td", { class: "num" }, num(c.members)),
          Array.from({ length: weeks }, (_, i) => { const w = c.weeks[i]; return h("td", { class: "cell", title: w ? w.returned + " of " + w.members : "", style: w ? `background:${heatColor(w.rate)};color:${w.rate > 0.6 ? "#fff" : "inherit"}` : "" }, w ? pct(w.rate) : ""); })))),
      h("p", { class: "note" }, "Darker is more people coming back."));
  },

  async lift() {
    if (!R.goal) return needGoal();
    const list = (await journeyList()).filter((j) => j.published_version);
    if (!list.length) return h("p", { class: "note" }, "No published journey yet.");
    R.liftJourney = R.liftJourney || list[0].id;
    const r = await report("lift", { journey_id: R.liftJourney });
    return h("div", {},
      h("div", { class: "filters" }, field("Journey", sel(list.map((j) => [j.id, j.name]), R.liftJourney, (v) => { R.liftJourney = v; reportsPage("lift"); }))),
      r.holdout_percent ? null : h("p", { class: "note" }, "This journey holds nobody out, so there is nothing to compare with. Set a holdout on its start step."),
      table([
        { label: "Group", get: (a) => a.arm },
        { label: "People", num: true, get: (a) => num(a.customers) },
        { label: "Converted", num: true, get: (a) => pct(a.conversion_rate) },
        { label: "Difference", num: true, get: (a) => a.lift ? pct(a.lift.rate_difference) + " (" + pct(a.lift.low) + " to " + pct(a.lift.high) + ")" : "" },
        { label: "Extra conversions", num: true, get: (a) => num(a.incremental_conversions) },
        { label: "Extra revenue", num: true, get: (a) => money(a.incremental_revenue) },
      ], [r.baseline].concat(r.compared)));
  },

  async overlap() {
    const r = await report("overlap", { goal: false });
    return h("div", {}, h("p", { class: "note" }, "Journeys that reach the same people, most shared first."),
      table([
        { label: "Journeys", get: (p) => p.journeys.join(" and ") },
        { label: "Shared people", num: true, get: (p) => num(p.customers) },
        { label: "Of the first", get: (p) => meter(p.share_of_first, pct(p.share_of_first)) },
        { label: "Of the second", num: true, get: (p) => pct(p.share_of_second) },
      ], r.pairs));
  },

  async frequency() {
    if (!R.goal) return needGoal();
    const r = await report("frequency");
    return h("div", {},
      barChart(r.groups.map((g) => ({ label: g.messages + " msgs", v: g.conversion_rate, tip: pct(g.conversion_rate) + " converted, " + num(g.customers) + " people" })), "%"),
      table([
        { label: "Messages each", get: (g) => g.messages }, { label: "People", num: true, get: (g) => num(g.customers) },
        { label: "Converted", num: true, get: (g) => pct(g.conversion_rate) }, { label: "Clicks per message", num: true, get: (g) => pct(g.clicks_per_message) },
        { label: "Unsubscribed", num: true, get: (g) => pct(g.unsubscribe_rate) },
      ], r.groups),
      h("p", { class: "note" }, r.note));
  },

  async experiments() {
    const emails = await api("GET", "/v1/studio/emails");
    const tested = emails.filter((e) => e.has_experiment || (e.design && e.design.experiment) || e.experiment);
    const list = tested;
    if (!list.length) return h("p", { class: "note" }, "No email tests a variant yet. In the Email Studio, open an email and choose Test a variant.");
    R.template = R.template && list.some((e) => e.key === R.template) ? R.template : list[0].key;
    const picker = field("Email", sel(list.map((e) => [e.key, e.name || e.key]), R.template, (v) => { R.template = v; reportsPage("experiments"); }));
    let r;
    try {
      r = await report("experiment", { template: R.template, goal: R.goal || false });
    } catch (e) {
      return h("div", {}, h("div", { class: "filters" }, picker), h("p", { class: "note" }, problem(e)));
    }
    const a = r.adaptive;
    return h("div", {},
      h("div", { class: "filters" }, picker),
      h("p", {}, r.winner ? "Winner: variant " + r.winner + ", " + r.reason + "." : r.reason + "."),
      table([
        { label: "Variant", get: (v) => v.variant }, { label: "People", num: true, get: (v) => num(v.people) },
        { label: "Opened", num: true, get: (v) => pct(v.open_rate) }, { label: "Clicked", num: true, get: (v) => pct(v.click_rate) },
        { label: "Converted", num: true, get: (v) => pct(v.conversion_rate) }, { label: "Unsubscribed", num: true, get: (v) => pct(v.unsubscribe_rate) },
        { label: "Versus A", num: true, get: (v) => v.compared_with_a ? pct(v.compared_with_a.rate_difference) + " (" + pct(v.compared_with_a.low) + " to " + pct(v.compared_with_a.high) + ")" : "" },
      ], r.variants),
      a ? h("div", {},
        h("h2", {}, "Adaptive split"),
        h("p", {}, a.phase === "adaptive" ? "New people go to each variant by its chance of being best, with some kept spread evenly." : "Warming up: the set shares hold until every variant has 30 people with 12 hours to read."),
        table([
          { label: "Variant", get: (x) => x.variant }, { label: "Counted", num: true, get: (x) => num(x.people) },
          { label: "Rate", num: true, get: (x) => pct(x.rate) }, { label: "Chance it is best", num: true, get: (x) => pct(x.chance_best) },
          { label: "Share of new people", get: (x) => meter(x.share, pct(x.share)) },
        ], a.arms),
        h("p", { class: "note" }, r.note)) : null,
      h("a", { class: "button", href: "#/email/" + encodeURIComponent(R.template) }, "Open the email"));
  },

  async "best-time"() {
    const input = h("input", { value: R.customer || "", placeholder: "Customer id" });
    const out = h("div", {});
    const show = async () => {
      R.customer = input.value.trim();
      if (!R.customer) return;
      const r = await attempt(() => api("GET", "/v1/customers/" + encodeURIComponent(R.customer) + "/best-time"));
      if (!r) return;
      const top = (v) => v.indexOf(Math.max(...v));
      const hh = (i) => String(i).padStart(2, "0");
      const [wd, we] = [r.weekday.shares, r.weekend.shares];
      const day = (kind, shares) => h("div", {},
        h("h3", {}, kind === "weekday" ? "Weekdays" : "Weekends"),
        barChart(shares.map((v, i) => ({ label: hh(i), v, tip: pct(v) + " of their " + kind + " reading" })), "%", top(shares)));
      out.replaceChildren(
        h("p", {}, r.basis === "none" ? "No opens, clicks or answers yet, from anyone: a best-time wait keeps its planned time."
          : "Usually reads around " + hh(top(wd)) + ":00 on weekdays and " + hh(top(we)) + ":00 at weekends (" + r.zone + "), from " + (r.basis === "own" ? num(r.why.own_engagements) + " of their own opens, clicks and answers, blended with everyone's" : "everyone's pattern: they have none of their own yet") + ". A best-time wait starting now would send at " + when(r.next_send) + "."),
        day("weekday", wd), day("weekend", we),
        h("details", {}, h("summary", {}, "As a table"), table([
          { label: "Hour", get: (x) => x.h },
          { label: "Their weekday reactions", num: true, get: (x) => num(x.ownWd) }, { label: "Their weekend", num: true, get: (x) => num(x.ownWe) },
          { label: "Everyone's weekday", num: true, get: (x) => num(x.allWd) }, { label: "Everyone's weekend", num: true, get: (x) => num(x.allWe) },
          { label: "Weekday share", num: true, get: (x) => pct(x.wd) }, { label: "Weekend share", num: true, get: (x) => pct(x.we) },
        ], wd.map((v, i) => ({ h: hh(i) + ":00", ownWd: r.weekday.own[i], ownWe: r.weekend.own[i], allWd: r.weekday.everyone[i], allWe: r.weekend.everyone[i], wd: v, we: we[i] })))));
    };
    if (R.customer) show();
    return h("div", {},
      h("p", { class: "note" }, "Any step's wait can send at the hour each customer usually reacts, learned apart for weekdays and weekends. Look one up to see what it learned."),
      h("div", { class: "filters" }, field("Customer", input), h("button", { onclick: show }, "Look up")),
      out);
  },

  async freshness() {
    const r = await report("freshness", { goal: undefined });
    return h("div", {},
      h("p", {}, r.provisional_since
        ? "95% of events reach us within " + secs(r.p95_late_seconds) + " of happening, so numbers from " + when(r.provisional_since) + " on are still filling in. Reports count by when things happened: late events change the past, and every report includes them as they come."
        : "No events from outside arrived in the last " + r.window_days + " days."),
      table([
        { label: "Event", get: (e) => e.event_name },
        { label: "Arrived", num: true, get: (e) => num(e.count) },
        { label: "Typically late", num: true, get: (e) => secs(e.p50_late_seconds) },
        { label: "95% within", num: true, get: (e) => secs(e.p95_late_seconds) },
        { label: "Latest", num: true, get: (e) => secs(e.max_late_seconds) },
        { label: "Over an hour late", get: (e) => meter(e.late_over_1h_share, pct(e.late_over_1h_share)) },
        { label: "History loaded", num: true, get: (e) => num(e.history_loaded) },
      ], r.events),
      h("p", { class: "note" }, "Arrivals in the last " + r.window_days + " days. Events more than " + r.window_days + " days late are history being loaded, counted apart. Load history or late data with POST /v1/analytics/backfill (JSON, NDJSON or CSV), under a batch id so it can be taken back."));
  },

  async goals() {
    const list = R.goals = await api("GET", "/v1/analytics/goals");
    const key = h("input", { placeholder: "purchase" });
    const name = h("input", { placeholder: "Purchase" });
    const event = h("input", { placeholder: "order.paid" });
    const match = h("input", { placeholder: '{"stage": "CUSTOMER"}' });
    const unique = h("input", { placeholder: "order_id" });
    const fill = (g) => { key.value = g.key; name.value = g.name; event.value = g.event; match.value = g.match ? JSON.stringify(g.match) : ""; unique.value = (g.unique_by || []).join("."); };
    const save = async () => {
      let m;
      try { m = match.value.trim() ? JSON.parse(match.value) : undefined; } catch { return toast("The match is not valid JSON", true); }
      const body = { name: name.value.trim(), event: event.value.trim() };
      if (m) body.match = m;
      if (unique.value.trim()) body.unique_by = unique.value.trim().split(".");
      if (await attempt(() => api("PUT", "/v1/analytics/goals/" + encodeURIComponent(key.value.trim()), body), "Saved")) { R.goals = null; reportsPage("goals"); }
    };
    return h("div", {},
      table([
        { label: "Key", get: (g) => g.key }, { label: "Name", get: (g) => g.name }, { label: "Event", get: (g) => g.event },
        { label: "Must match", get: (g) => g.match ? JSON.stringify(g.match) : "" },
        { label: "", get: (g) => h("div", { class: "row" }, h("button", { class: "small", onclick: () => fill(g) }, "Edit"),
          h("button", { class: "small danger", onclick: async () => { if (confirm("Delete the goal " + g.key + "?") && await attempt(() => api("DELETE", "/v1/analytics/goals/" + encodeURIComponent(g.key)), "Deleted")) { R.goals = null; R.goal = R.goal === g.key ? "" : R.goal; reportsPage("goals"); } } }, "Delete")) },
      ], list),
      h("div", { class: "card", style: "margin-top:16px" },
        h("h2", { style: "margin-top:0" }, "A goal"),
        h("div", { class: "split" }, field("Key", key), field("Name", name)),
        h("div", { class: "split" }, field("Event that shows it", event), field("Fields it must have (JSON)", match)),
        field("Counted once per", unique, "Optional: a field such as order_id"),
        h("button", { class: "primary", onclick: save }, "Save")));
  },
};

PAGES.reports = reportsPage;
