// PyOutreach Studio: WhatsApp campaigns, and the setup of the number, its
// templates and what Meta reports.
"use strict";

const CAMPAIGN_TAGS = { scheduled: "draft", sending: "in_review", paused: "bad", done: "approved", cancelled: "" };
const stateTag = (s) => h("span", { class: "tag " + (CAMPAIGN_TAGS[s] || "") }, s);
const share = (n, of) => (of ? pct(n / of) : "");

// ---- Campaigns ----

async function campaignsPage() {
  const [all, proposals] = await Promise.all([api("GET", "/v1/campaigns"), api("GET", "/v1/proposals?status=pending")]);
  const waiting = proposals.filter((p) => p.kind === "campaign");
  const decide = async (p, how) => {
    if (how === "approve" && !confirm("Run this campaign? It sends messages to real people.")) return;
    if (await attempt(() => api("POST", "/v1/proposals/" + p.id + "/" + how), how === "approve" ? "Approved" : "Discarded")) campaignsPage();
  };
  main().replaceChildren(...kids(
    h("div", { class: "bar" }, h("h1", { class: "grow" }, "Campaigns"), may() ? h("button", { class: "primary", onclick: () => attempt(newCampaign) }, "New campaign") : null),
    h("p", { class: "note" }, "One WhatsApp template to many people, once each. Consent, opt-outs, quiet hours and Meta's limits are checked again for every message."),
    waiting.map((p) => h("div", { class: "proposed" },
      h("strong", {}, "Proposed by " + p.proposed_by + ": " + p.body.name), p.reason ? h("p", {}, p.reason) : null,
      campaignFacts(p.body),
      may() ? h("div", { class: "row", style: "margin-top:8px" }, h("button", { class: "primary small", onclick: () => decide(p, "approve") }, "Approve and run"), h("button", { class: "small", onclick: () => decide(p, "reject") }, "Discard")) : h("p", { class: "note" }, "An administrator decides."))),
    table([
      { label: "Campaign", get: (c) => h("a", { href: "#/campaign/" + c.id }, c.name) },
      { label: "State", get: (c) => stateTag(c.state) },
      { label: "To", get: (c) => (c.request.everyone ? "Everyone" : c.request.audience_id) },
      { label: "Template", get: (c) => c.request.template },
      { label: "Starts", get: (c) => when(c.starts_at || c.created_at) },
      { label: "By", get: (c) => c.created_by },
    ], all)));
}

function campaignFacts(b) {
  return h("div", { class: "note" }, [
    "Template " + b.template, b.everyone ? "to everyone" : "to the audience " + b.audience_id, b.segment ? "limited to a segment" : "",
    b.start ? "from " + when(b.start) : "at once", b.purpose === "transactional" ? "transactional" : "marketing", b.topic ? "topic " + b.topic : "",
    b.holdout_percent ? b.holdout_percent + "% held back" : ""].filter(Boolean).join(", ") + ".");
}

async function newCampaign() {
  const [templates, audiences, topics] = await Promise.all([api("GET", "/v1/templates"), api("GET", "/v1/audiences"), api("GET", "/v1/topics")]);
  const usable = templates.filter((t) => t.whatsapp);
  if (!usable.length) return toast("First connect a template to one of Meta's, under WhatsApp", true);
  const name = h("input", { placeholder: "Spring sale" });
  const text = h("p", { class: "card", style: "white-space:pre-wrap" });
  const template = sel(usable.map((t) => [t.key, t.key]), usable[0].key, (k) => show(k));
  const show = (k) => (text.textContent = usable.find((t) => t.key === k).body);
  show(usable[0].key);
  const who = sel([["", "Choose who gets it"], ["*", "Everyone"], ...audiences.filter((a) => !a.retired_at && !a.archived_at).map((a) => [a.audience_id, a.name + " (" + num(a.members) + ")"])], "", () => {});
  // One comparison covers most; the API takes any condition.
  const path = h("input", { placeholder: "city", class: "code", "aria-label": "Profile field" });
  const op = sel([["eq", "is"], ["ne", "is not"], ["exists", "is known"], ["gt", "is more than"], ["lt", "is less than"], ["contains", "contains"]], "eq", () => {});
  const value = h("input", { placeholder: "Berlin", "aria-label": "Value" });
  const start = h("input", { type: "datetime-local" });
  const purpose = sel([["marketing", "Marketing"], ["transactional", "Transactional"]], "marketing", () => {});
  const topic = sel([["", "No topic"], ...topics.map((t) => [t.key, t.name])], "", () => {});
  const holdout = h("input", { type: "number", min: "0", max: "50", placeholder: "0" });
  const found = h("div");
  const key = crypto.randomUUID();
  const body = () => {
    const b = { name: name.value.trim(), template: template.value, purpose: purpose.value };
    if (who.value === "*") b.everyone = true;
    else if (who.value) b.audience_id = who.value;
    if (path.value.trim()) {
      b.segment = { compare: { source: "profile", path: path.value.trim().split("."), op: op.value } };
      if (op.value !== "exists") b.segment.compare.value = value.value.trim() !== "" && !Number.isNaN(Number(value.value)) ? Number(value.value) : value.value;
    }
    if (start.value) b.start = new Date(start.value).toISOString();
    if (topic.value) b.topic = topic.value;
    if (Number(holdout.value) > 0) b.holdout_percent = Number(holdout.value);
    return b;
  };
  let checked = null;
  const run = h("button", { class: "primary", disabled: true, onclick: async () => {
    run.disabled = true;
    const c = await attempt(() => api("POST", "/v1/campaigns", checked, false, { "Idempotency-Key": key }), "Started");
    if (c) { dialog.close(); location.hash = "#/campaign/" + c.id; }
  } }, "Start campaign");
  const check = async () => {
    const b = body();
    const r = await attempt(() => api("POST", "/v1/campaigns/check", b));
    if (!r) return;
    checked = b;
    run.disabled = r.issues.length > 0;
    found.replaceChildren(...kids(
      r.issues.map((i) => h("div", { class: "finding error" }, i.message)), r.warnings.map((i) => h("div", { class: "finding warning" }, i.message || String(i))),
      h("p", {}, h("strong", {}, num(r.people) + " people"), " are in it" + (b.segment ? " before the segment is applied" : "") + ". Whoever has not agreed, or has no number, gets nothing.")));
  };
  const dialog = h("dialog", { oninput: () => { run.disabled = true; }, onchange: () => { run.disabled = true; } },
    h("h1", {}, "New WhatsApp campaign"),
    field("Name", name),
    h("div", { class: "split" }, field("Template", template), field("To", who)),
    text,
    h("h3", {}, "Only customers whose profile field"),
    h("div", { class: "row" }, path, op, value),
    h("div", { class: "split" }, field("Start", start, "Now, if empty. In your time zone"), field("Purpose", purpose, "Marketing needs their agreement")),
    h("div", { class: "split" }, field("Topic", topic), field("Hold back, in %", holdout, "They get nothing, to measure the effect")),
    found,
    h("div", { class: "row" }, h("span", { class: "grow" }), h("button", { onclick: () => dialog.close() }, "Cancel"), h("button", { onclick: check }, "Check"), run));
  dialog.addEventListener("close", () => dialog.remove());
  document.body.append(dialog);
  dialog.showModal();
}

async function campaignPage(id) {
  const c = await api("GET", "/v1/campaigns/" + encodeURIComponent(id));
  const r = c.results;
  const act = async (what, done) => { if (await attempt(() => api("POST", "/v1/campaigns/" + c.id + "/" + what), done)) campaignPage(id); };
  const row = (label, n, of, hint) => ({ label, n, of, hint });
  main().replaceChildren(...kids(
    h("div", { class: "bar" }, h("a", { href: "#/campaigns" }, "Campaigns"), h("h1", { class: "grow", style: "margin:0" }, c.name), stateTag(c.state),
      may() ? [
        ["scheduled", "sending"].includes(c.state) ? h("button", { onclick: () => act("pause", "Paused") }, "Pause") : null,
        c.state === "paused" ? h("button", { class: "primary", onclick: () => act("resume", "Going on") }, "Resume") : null,
        ["scheduled", "sending", "paused"].includes(c.state) ? h("button", { class: "danger", onclick: () => confirm("Stop it for good? What has gone out stays sent.") && act("cancel", "Cancelled") }, "Cancel") : null,
      ] : null,
      h("button", { onclick: () => campaignPage(id) }, "Refresh")),
    c.pause_reason ? h("div", { class: "finding warning" }, "Paused: " + c.pause_reason) : null,
    campaignFacts(c.request),
    h("h2", {}, "Results"),
    table([
      { label: "", get: (x) => [x.label, x.hint ? h("div", { class: "note" }, x.hint) : null] },
      { label: "People", num: true, get: (x) => num(x.n) },
      { label: "Share", get: (x) => (x.of ? meter(x.n / x.of, share(x.n, x.of)) : "") },
    ], [
      row("Messages", r.messages), row("Waiting", r.waiting, r.messages), row("Sent", r.sent, r.messages), row("Delivered", r.delivered, r.sent),
      row("Read", r.read, r.sent, "Only from people who show read receipts"), row("Pressed a button", r.clicked, r.sent), row("Replied", r.replied, r.sent),
      row("Not delivered", r.failed, r.messages), row("Held back by a rule", r.suppressed, r.messages, "No agreement, stopped, no number, quiet hours or limits"), row("Expired, stopped or unclear", r.other, r.messages),
    ]),
    r.reasons.length ? [h("h2", {}, "Why some did not arrive"), table([{ label: "Reason", get: (x) => x.reason.replace(/_/g, " ") }, { label: "Messages", num: true, get: (x) => num(x.messages) }], r.reasons)] : null,
    h("p", {}, h("a", { href: "#/journey/" + c.journey_id }, "The journey behind it"), ", with every step and its lift in Reports.")));
}

// ---- The number ----

const WA_TABS = [["", "Connection"], ["templates", "Templates"], ["events", "Events"]];

async function whatsappPage(tab = "") {
  const draw = { "": connection, templates: waTemplates, events: waEvents }[tab] || connection;
  const body = await draw();
  main().replaceChildren(h("h1", {}, "WhatsApp"),
    h("div", { class: "rtabs" }, WA_TABS.map(([k, l]) => h("a", { href: "#/whatsapp" + (k ? "/" + k : ""), class: k === tab ? "on" : "" }, l))), body);
}

async function connection() {
  const r = await api("GET", "/v1/channels/whatsapp");
  const a = r.account, c = (a && a.config) || {}, edit = may();
  const input = (value, placeholder) => h("input", { value: value || "", placeholder, disabled: !edit });
  const env = (value, name) => { const el = input(value, "PYOUTREACH_SECRET_" + name); el.className = "code"; return el; };
  const phone = input(a && a.phone_number_id, "106540352242922"), waba = input(a && a.waba_id, "102290129340398");
  const token = env(c.token_env, "WA_TOKEN"), app = env(c.app_secret_env, "WA_APP"), verify = env(c.verify_token_env, "WA_VERIFY");
  const path = input((c.phone_path || ["core/contact@1.0", "phone"]).join(" > ")), country = input(c.country_code, "49");
  const rate = h("input", { type: "number", min: "1", value: c.messages_per_minute || 600, disabled: !edit });
  const stop = input((c.stop_words || []).join(", "), "stop, unsubscribe");
  const receipts = h("input", { type: "checkbox", checked: c.read_receipts, disabled: !edit });
  const keep = h("input", { type: "number", min: "1", value: c.keep_days || "", placeholder: "For ever", disabled: !edit });
  const ai = c.assistant || {};
  const aiKey = env(ai.key_env, "CLAUDE"), notes = h("textarea", { value: ai.instructions || "", disabled: !edit, placeholder: "We sell tea. Be brief and friendly. Orders ship within two days." });
  const save = async () => {
    const b = { phone_number_id: phone.value.trim(), waba_id: waba.value.trim(), token_env: token.value.trim(), app_secret_env: app.value.trim(), verify_token_env: verify.value.trim(),
      phone_path: path.value.split(">").map((s) => s.trim()).filter(Boolean), messages_per_minute: Number(rate.value), read_receipts: receipts.checked };
    if (stop.value.trim()) b.stop_words = stop.value.split(",").map((s) => s.trim()).filter(Boolean);
    if (country.value.trim()) b.country_code = country.value.trim().replace(/^\+/, "");
    if (Number(keep.value) > 0) b.keep_days = Number(keep.value);
    if (aiKey.value.trim()) b.assistant = Object.assign({}, ai, { key_env: aiKey.value.trim(), instructions: notes.value });
    const saved = await attempt(() => api("PUT", "/v1/channels/whatsapp", b));
    if (saved) { toast(saved.status === "connected" ? "Connected" : "Saved, but not connected", saved.status !== "connected"); whatsappPage(); }
  };
  const e = r.events || {};
  return h("div", {},
    a ? h("div", { class: "card" },
      h("div", { class: "row" }, h("span", { class: "tag " + (a.status === "connected" ? "approved" : a.status === "error" ? "bad" : "") }, a.status), h("strong", { class: "grow" }, [a.verified_name, a.display_phone].filter(Boolean).join(" ") || a.phone_number_id),
        edit ? h("button", { onclick: async () => { if (await attempt(() => api("POST", "/v1/channels/whatsapp/check"), "Checked")) whatsappPage(); } }, "Check now") : null),
      a.issue ? h("div", { class: "finding error", style: "margin-top:8px" }, a.issue) : null,
      r.problems.map((p) => h("div", { class: "finding error", style: "margin-top:8px" }, p)),
      a.held_until && new Date(a.held_until) > new Date() ? h("div", { class: "finding warning" }, "Sending waits until " + when(a.held_until)) : null,
      h("p", { class: "note" }, [
        a.quality ? "Quality at Meta: " + a.quality.toLowerCase() : "", a.daily_limit ? "up to " + num(a.daily_limit) + " new conversations a day" : "",
        a.checked_at ? "checked " + when(a.checked_at) : "", a.last_webhook_at ? "last heard from Meta " + when(a.last_webhook_at) : "nothing received from Meta yet",
        e.queued ? num(e.queued) + " events waiting" : "", e.dead ? num(e.dead) + " events need attention" : ""].filter(Boolean).join(", ") + "."))
      : h("p", {}, "No number yet. Until there is one, WhatsApp messages of journeys go to the delivery webhook as before."),
    h("div", { class: "card" }, h("h2", { style: "margin-top:0" }, "Webhook"),
      h("p", {}, "Enter this address in the Meta app, with the verify token, and subscribe to messages:"),
      h("p", { class: "code" }, location.origin + r.webhook_path)),
    h("div", { class: "card" }, h("h2", { style: "margin-top:0" }, "Settings"),
      h("p", { class: "note" }, "Secrets are never entered here. They are environment variables on the server, given to this tenant; enter their names."),
      h("div", { class: "split" }, field("Phone number ID", phone), field("WhatsApp Business Account ID", waba)),
      h("div", { class: "split" }, field("Access token variable", token), field("App secret variable", app)),
      h("div", { class: "split" }, field("Verify token variable", verify), field("Messages a minute", rate)),
      h("div", { class: "split" }, field("Where the number is in the profile", path), field("Country code for short numbers", country)),
      h("div", { class: "split" }, field("Words that stop marketing", stop), field("Days to keep messages", keep)),
      h("label", { class: "row" }, receipts, "Show people that their message was read"),
      h("h2", {}, "Assistant"),
      h("p", { class: "note" }, "Optional. When somebody asks for a suggestion, the conversation goes to Anthropic's Claude, without name or number. Nothing is sent to a customer by itself."),
      field("Claude API key variable", aiKey), field("What it should know", notes),
      edit ? h("div", { class: "row" }, h("button", { class: "primary", onclick: save }, "Save and check"),
        a ? h("button", { class: "danger", onclick: async () => { if (confirm("Remove the number? Conversations stay, but nothing is sent or received.") && (await attempt(async () => { await api("DELETE", "/v1/channels/whatsapp"); return true; }, "Removed"))) whatsappPage(); } }, "Remove") : null) : null));
}

async function waTemplates() {
  const [all, ours] = await Promise.all([api("GET", "/v1/channels/whatsapp/templates"), api("GET", "/v1/templates")]);
  const tied = ours.filter((t) => t.whatsapp);
  const tag = (s) => h("span", { class: "tag " + (s === "APPROVED" ? "approved" : s === "PENDING" ? "in_review" : "bad") }, s.toLowerCase());
  return h("div", {},
    h("div", { class: "bar" }, h("p", { class: "grow note" }, "Templates are written and approved at Meta. Connect one to use it in journeys and campaigns."),
      may() ? h("button", { onclick: async () => { const r = await attempt(() => api("POST", "/v1/channels/whatsapp/templates/sync")); if (r) { toast(r.templates + " templates"); whatsappPage("templates"); } } }, "Fetch from Meta") : null),
    table([
      { label: "Template", get: (t) => [t.name, h("div", { class: "note" }, t.language + ", " + t.category.toLowerCase())] },
      { label: "State", get: (t) => tag(t.status) },
      { label: "Text", get: (t) => h("div", { style: "white-space:pre-wrap;max-width:420px" }, t.body) },
      { label: "Used as", get: (t) => tied.filter((o) => o.whatsapp.name === t.name).map((o) => h("div", { class: "code" }, o.key)) },
      { label: "", get: (t) => (t.unsupported ? h("span", { class: "note" }, t.unsupported) : may() ? h("button", { class: "small", onclick: () => connectTemplate(t, tied.find((o) => o.whatsapp.name === t.name)) }, "Connect") : null) },
    ], all));
}

function connectTemplate(t, known) {
  const old = (known && known.whatsapp) || {};
  const s = t.slots;
  const key = h("input", { class: "code", value: known ? known.key : t.name });
  const liquid = (value, placeholder) => h("input", { class: "code", value: value || "", placeholder });
  const head = s.header ? liquid(old.header && old.header.value, s.header.media ? "https://example.com/picture.jpg" : "{{ event.title }}") : null;
  const body = s.body.map((n, i) => [n, liquid(new Map(old.body || []).get(n), i ? "{{ event.item }}" : "{{ customer.first_name | default: 'there' }}")]);
  const buttons = s.buttons.map(([n, kind]) => [n, kind, liquid(((old.buttons || []).find((b) => b.index === n) || {}).value, "{{ event.id }}")]);
  const sample = h("textarea", { class: "code", value: '{"profile": {"first_name": "Ann"}, "event": {"item": "Green tea"}}' });
  const out = h("div", { class: "card", style: "white-space:pre-wrap" }, t.body);
  const binding = () => {
    const b = { name: t.name, language: t.language, body: Object.fromEntries(body.map(([n, el]) => [n, el.value])) };
    if (head) b.header = head.value;
    if (buttons.length) b.buttons = Object.fromEntries(buttons.map(([n, , el]) => [n, el.value]));
    return b;
  };
  const preview = async () => {
    let data;
    try { data = JSON.parse(sample.value || "{}"); } catch { return toast("The sample is not valid JSON", true); }
    const r = await attempt(() => api("POST", "/v1/channels/whatsapp/templates/preview", Object.assign({}, data, { template: binding() })));
    if (r) out.textContent = r.body;
  };
  const dialog = h("dialog", {},
    h("h1", {}, "Connect " + t.name),
    field("Key, used by journeys", key), out,
    head ? field(s.header.media ? "Address of the header's " + s.header.media : "Header {{" + s.header.text + "}}", head) : null,
    body.map(([n, el]) => field("{{" + n + "}}", el)),
    buttons.map(([n, kind, el]) => field("Button " + (n + 1) + (kind === "url" ? ", end of its address" : ", its code"), el)),
    h("details", {}, h("summary", {}, "Try it with sample data"), sample, h("button", { class: "small", onclick: preview }, "Preview")),
    h("div", { class: "row", style: "margin-top:12px" }, h("span", { class: "grow" }), h("button", { onclick: () => dialog.close() }, "Cancel"),
      h("button", { class: "primary", onclick: async () => { if (await attempt(() => api("PUT", "/v1/channels/whatsapp/templates/" + encodeURIComponent(key.value.trim()), binding()), "Connected")) { dialog.close(); whatsappPage("templates"); } } }, "Save")));
  dialog.addEventListener("close", () => dialog.remove());
  document.body.append(dialog);
  dialog.showModal();
}

async function waEvents() {
  const out = h("div");
  const load = async (status) => {
    const list = await api("GET", "/v1/channels/whatsapp/events?limit=100" + (status ? "&status=" + status : ""));
    out.replaceChildren(table([
      { label: "Received", get: (e) => when(e.received_at) }, { label: "What", get: (e) => e.kind },
      { label: "State", get: (e) => h("span", { class: "tag " + (e.status === "done" ? "approved" : e.status === "dead" ? "bad" : "") }, { queued: "waiting", dead: "needs attention" }[e.status] || e.status) },
      { label: "Tries", num: true, get: (e) => num(e.attempts) }, { label: "Problem", get: (e) => e.error || "" },
    ], list));
  };
  await load("");
  return h("div", {},
    h("p", { class: "note" }, "What Meta reported: messages, delivery, templates and the number. The contents of handled events are deleted at once."),
    h("div", { class: "bar" }, h("div", { style: "width:200px" }, sel([["", "All"], ["queued", "Waiting"], ["dead", "Need attention"], ["ignored", "Ignored"], ["done", "Done"]], "", (v) => attempt(() => load(v)))),
      may() ? h("button", { onclick: async () => { const r = await attempt(() => api("POST", "/v1/channels/whatsapp/events/retry")); if (r) { toast(r.queued + " will be tried again"); whatsappPage("events"); } } }, "Try failed ones again") : null),
    out);
}

PAGES.campaigns = campaignsPage;
PAGES.campaign = campaignPage;
PAGES.whatsapp = whatsappPage;
