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
    b.best_time ? "to each at their best hour, within " + b.best_time.within_hours + " h" + (b.best_time.goal ? " for a " + b.best_time.goal : "") : "",
    b.daily ? num(b.daily.first) + " people the first day" + (b.daily.grow_percent ? ", then up to " + b.daily.grow_percent + "% more each day" : " and every day") : "",
    b.watch ? "stops above " + b.watch.opt_out_percent + "% opt-outs" + (b.watch.by && b.watch.by.length ? ", for each " + b.watch.by.join(" > ") + " alone" : "") : "",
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
  const best = sel([["", "At the start"], ["any", "When each usually reacts"], ["read", "When each usually reads"], ["click", "When each usually clicks"], ["reply", "When each usually answers"]], "", () => {});
  const within = h("input", { type: "number", min: "1", max: "168", value: "24" });
  const first = h("input", { type: "number", min: "1", placeholder: "Everyone at once" }), grow = h("input", { type: "number", min: "0", value: "50" });
  const stopAt = h("input", { type: "number", min: "0.1", step: "0.1", placeholder: "Never" }), by = h("input", { class: "code", placeholder: "country" });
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
    if (Number(first.value) > 0) b.daily = { first: Number(first.value), grow_percent: Number(grow.value) || 0 };
    if (Number(stopAt.value) > 0) b.watch = { opt_out_percent: Number(stopAt.value), by: by.value.split(".").map((s) => s.trim()).filter(Boolean) };
    if (best.value) {
      b.best_time = { within_hours: Number(within.value) || 24, avoid_hours: [22, 23, 0, 1, 2, 3, 4, 5, 6] };
      if (best.value !== "any") b.best_time.goal = best.value;
      b.timezone = Intl.DateTimeFormat().resolvedOptions().timeZone;
    }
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
    h("div", { class: "split" }, field("Send", best, "Learned from what each did before. Never between 22:00 and 07:00, nor in quiet hours"), field("Within, in hours", within)),
    h("div", { class: "split" }, field("People on the first day", first, "Going slowly protects the number's quality"), field("Then more each day, in %", grow, "Only after a day that went well")),
    h("div", { class: "split" }, field("Stop when more than this % opt out", stopAt), field("Judge each value of this profile field alone", by, "Optional")),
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
      row("Read", r.read, r.sent, "Only from people who show read receipts"), row("Pressed a button", r.clicked, r.sent), row("Replied", r.replied, r.sent), row("Wanted no more marketing", r.unsubscribed, r.sent),
      row("Not delivered", r.failed, r.messages), row("Held back by a rule", r.suppressed, r.messages, "No agreement, stopped, no number, quiet hours or limits"), row("Expired, stopped or unclear", r.other, r.messages),
    ]),
    r.reasons.length ? [h("h2", {}, "Why some did not arrive"), table([{ label: "Reason", get: (x) => x.reason.replace(/_/g, " ") }, { label: "Messages", num: true, get: (x) => num(x.messages) }], r.reasons)] : null,
    (c.paused_groups || []).length ? [h("h2", {}, "Groups that were stopped"), table([{ label: "Group", get: (g) => g.group }, { label: "Why", get: (g) => g.reason }, { label: "When", get: (g) => when(g.at) }], c.paused_groups)] : null,
    (c.days || []).length ? [h("h2", {}, "Day by day"), table([{ label: "Day", num: true, get: (d) => num(d.day) }, { label: "Messages", num: true, get: (d) => num(d.messages) }, { label: "At most", num: true, get: (d) => num(d.limit) }, { label: "Why", get: (d) => d.why || "" }], c.days)] : null,
    h("p", {}, h("a", { href: "#/journey/" + c.journey_id }, "The journey behind it"), ", with every step and its lift in Reports.")));
}

// ---- The number ----

const WA_TABS = [["", "Connection"], ["numbers", "Numbers and profile"], ["templates", "Templates"], ["quick", "Quick replies"], ["events", "Events"]];

async function whatsappPage(tab = "") {
  const draw = { "": connection, numbers: waNumbers, templates: waTemplates, quick: waQuick, events: waEvents }[tab] || connection;
  const body = await draw();
  main().replaceChildren(h("h1", {}, "WhatsApp"),
    h("div", { class: "rtabs" }, WA_TABS.map(([k, l]) => h("a", { href: "#/whatsapp" + (k ? "/" + k : ""), class: k === tab ? "on" : "" }, l))), body);
}

async function connection() {
  const [r, agents] = await Promise.all([api("GET", "/v1/channels/whatsapp"), api("GET", "/v1/agents").catch(() => [])]);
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
  const appId = input(c.app_id, "Only to upload samples for templates");
  const files = h("input", { type: "checkbox", checked: c.keep_files, disabled: !edit });
  const answers = assistantForm(c.assistant, agents, false);
  const save = async () => {
    // What this page does not show stays as it is.
    const b = Object.assign({}, c, { phone_number_id: phone.value.trim(), waba_id: waba.value.trim(), keep_files: files.checked,
      phone_path: path.value.split(">").map((s) => s.trim()).filter(Boolean), messages_per_minute: Number(rate.value), read_receipts: receipts.checked });
    for (const [k, el] of [["token_env", token], ["app_secret_env", app], ["verify_token_env", verify], ["app_id", appId]]) { if (el.value.trim()) b[k] = el.value.trim(); else delete b[k]; }
    delete b.country_code;
    delete b.keep_days;
    delete b.assistant;
    if (stop.value.trim()) b.stop_words = stop.value.split(",").map((s) => s.trim()).filter(Boolean);
    if (country.value.trim()) b.country_code = country.value.trim().replace(/^\+/, "");
    if (Number(keep.value) > 0) b.keep_days = Number(keep.value);
    const assistant = answers.read();
    if (assistant) b.assistant = assistant;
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
      field("Meta app ID", appId),
      h("label", { class: "row" }, receipts, "Show people that their message was read"),
      h("label", { class: "row" }, files, "Keep the files people send. Otherwise they stay at Meta, which deletes them after a while"),
      edit ? answers.view : null,
      edit ? h("div", { class: "row" }, h("button", { class: "primary", onclick: save }, "Save and check"),
        a ? h("button", { class: "danger", onclick: async () => { if (confirm("Remove the number? Conversations stay, but nothing is sent or received.") && (await attempt(async () => { await api("DELETE", "/v1/channels/whatsapp"); return true; }, "Removed"))) whatsappPage(); } }, "Remove") : null) : null));
}

async function waTemplates() {
  const [all, ours] = await Promise.all([api("GET", "/v1/channels/whatsapp/templates"), api("GET", "/v1/templates")]);
  const tied = ours.filter((t) => t.whatsapp);
  const tag = (s) => h("span", { class: "tag " + (s === "APPROVED" ? "approved" : s === "PENDING" ? "in_review" : "bad") }, s.toLowerCase());
  return h("div", {},
    h("div", { class: "bar" }, h("p", { class: "grow note" }, "Meta approves each template. Connect one to use it in journeys and campaigns."),
      may() ? h("button", { class: "primary", onclick: () => writeTemplate() }, "New template") : null,
      may() ? h("button", { onclick: async () => { const r = await attempt(() => api("POST", "/v1/channels/whatsapp/templates/sync")); if (r) { toast(r.templates + " templates"); whatsappPage("templates"); } } }, "Fetch from Meta") : null),
    table([
      { label: "Template", get: (t) => [t.name, h("div", { class: "note" }, t.language + ", " + t.category.toLowerCase())] },
      { label: "State", get: (t) => tag(t.status) },
      { label: "Text", get: (t) => h("div", { style: "white-space:pre-wrap;max-width:420px" }, t.body) },
      { label: "Used as", get: (t) => tied.filter((o) => o.whatsapp.name === t.name).map((o) => h("div", { class: "code" }, o.key)) },
      { label: "", get: (t) => h("div", { class: "row" }, t.unsupported ? h("span", { class: "note" }, t.unsupported) : may() ? h("button", { class: "small", onclick: () => connectTemplate(t, tied.find((o) => o.whatsapp.name === t.name)) }, "Connect") : null,
        may() ? h("button", { class: "small danger", onclick: async () => { if (confirm("Delete " + t.name + " (" + t.language + ") at Meta? What still uses it fails, and the name cannot be used again for a while.") && (await attempt(async () => { await api("DELETE", "/v1/channels/whatsapp/templates/" + encodeURIComponent(t.name) + "/" + encodeURIComponent(t.language)); return true; }, "Deleted"))) whatsappPage("templates"); } }, "Delete") : null) },
    ], all));
}

function writeTemplate() {
  const name = h("input", { class: "code", placeholder: "order_shipped" }), language = h("input", { class: "code", value: "en_US" });
  const category = sel([["UTILITY", "About something they did"], ["MARKETING", "Marketing"], ["AUTHENTICATION", "A code to sign in"]], "UTILITY", () => draw());
  const header = h("input", { maxlength: "60" }), footer = h("input", { maxlength: "60" });
  const body = h("textarea", { maxlength: "1024", placeholder: "Hello {{1}}, your order {{2}} is on its way." });
  const examples = h("div"), rest = h("div");
  const minutes = h("input", { type: "number", min: "1", max: "90", value: "10" });
  const kind = [["", "No button"], ["quick_reply", "Answers with its text"], ["url", "Opens a page"], ["phone_number", "Calls a number"], ["copy_code", "Copies a code"]];
  const buttons = [0, 1, 2].map(() => ({ kind: sel(kind, "", () => {}), text: h("input", { maxlength: "25", placeholder: "On the button" }), value: h("input", { placeholder: "Address, number or code" }), example: h("input", { placeholder: "Example address, if it ends in {{1}}" }) }));
  const inputs = {};
  const variables = () => [...new Set([...(header.value + " " + body.value).matchAll(/\{\{\s*(\w+)\s*\}\}/g)].map((m) => m[1]))];
  const drawExamples = () => examples.replaceChildren(...kids(variables().map((v) => field("Example for {{" + v + "}}", (inputs[v] = inputs[v] || h("input", {}))))));
  header.addEventListener("input", drawExamples);
  body.addEventListener("input", drawExamples);
  const draw = () => rest.replaceChildren(...kids(category.value === "AUTHENTICATION" ? [h("p", { class: "note" }, "Meta writes the text of these."), field("The code is good for, in minutes", minutes)] : [
    field("Headline", header), field("Text", body, "{{1}}, {{2}} or {{name}} for what differs"), examples, field("Small print", footer),
    h("h3", {}, "Buttons"), buttons.map((b) => h("div", { class: "row", style: "margin-bottom:6px" }, b.kind, b.text, b.value, b.example))]));
  draw();
  ask("New template", [h("div", { class: "split" }, field("Name", name, "Small letters, digits and _"), field("Language", language)), field("Kind", category, "Meta may decide otherwise"), rest], async () => {
    const b = { name: name.value.trim(), language: language.value.trim(), category: category.value };
    if (b.category === "AUTHENTICATION") b.code_minutes = Number(minutes.value) || 10;
    else {
      b.body = body.value;
      b.examples = Object.fromEntries(variables().map((v) => [v, inputs[v].value]));
      if (header.value.trim()) b.header = { text: header.value };
      if (footer.value.trim()) b.footer = footer.value;
      b.buttons = buttons.filter((x) => x.kind.value).map((x) => {
        const text = x.text.value.trim(), value = x.value.value.trim();
        return { quick_reply: { type: "quick_reply", text }, url: { type: "url", text, url: value, ...(x.example.value.trim() && { example: x.example.value.trim() }) }, phone_number: { type: "phone_number", text, phone_number: value }, copy_code: { type: "copy_code", example: value } }[x.kind.value];
      });
    }
    const t = await api("POST", "/v1/channels/whatsapp/templates", b);
    toast("Handed in to Meta: " + t.status.toLowerCase());
    whatsappPage("templates");
    return t;
  }, "Hand in to Meta");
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

async function waNumbers() {
  const all = await api("GET", "/v1/channels/whatsapp/numbers");
  if (!may()) return table([{ label: "Number", get: (a) => a.display_phone || a.phone_number_id }, { label: "State", get: (a) => a.status }], all);
  const act = async (call, done) => { if (await attempt(async () => { await call(); return true; }, done)) whatsappPage("numbers"); };
  const link = () => {
    const another = h("input", { type: "checkbox", checked: all.length > 0 }), phone = h("input", { type: "checkbox" }), out = h("div");
    ask("Connect a number on a page", [h("p", {}, "Whoever owns the number opens the link, signs in at Meta and chooses it. Nobody has to copy a token: it is kept on the server, encrypted."),
      h("label", { class: "row" }, another, "One more number, next to the main one"), h("label", { class: "row" }, phone, "It stays in the WhatsApp Business app on a phone as well"), out], async () => {
      const l = await api("POST", "/v1/channels/whatsapp/signup", { another: another.checked, phone_app: phone.checked });
      out.replaceChildren(h("p", { class: "code", style: "overflow-wrap:anywhere" }, l.url), h("p", { class: "note" }, "Works once, until " + when(l.expires_at) + "."));
      return false;
    }, "Make a link");
  };
  const add = () => {
    const main = all.find((a) => a.main) || { config: {}, waba_id: "" };
    const id = h("input", { class: "code" }), waba = h("input", { class: "code", value: main.waba_id }), token = h("input", { class: "code", value: main.config.token_env || "" });
    ask("Add a number", [field("Phone number ID", id), field("WhatsApp Business Account ID", waba), field("Access token variable", token, "The other settings are taken from the main number")], async () => {
      const saved = await api("POST", "/v1/channels/whatsapp/numbers", Object.assign({}, main.config, { phone_number_id: id.value.trim(), waba_id: waba.value.trim(), token_env: token.value.trim() }));
      whatsappPage("numbers");
      return saved;
    });
  };
  const profile = async (a) => {
    const now = await attempt(() => api("GET", "/v1/channels/whatsapp/profile?number=" + encodeURIComponent(a.phone_number_id)));
    if (!now) return;
    const parts = [["about", "About", 139], ["description", "Description", 512], ["address", "Address", 256], ["email", "Email", 128]].map(([k, l, max]) => [k, l, h("input", { maxlength: String(max), value: now[k] || "" })]);
    const sites = h("input", { value: (now.websites || []).join(" "), placeholder: "https://example.com" });
    ask("What customers see of " + (a.verified_name || a.phone_number_id), [parts.map(([, l, el]) => field(l, el)), field("Websites, up to two", sites)], async () => {
      const b = Object.fromEntries(parts.filter(([k, , el]) => el.value !== (now[k] || "")).map(([k, , el]) => [k, el.value]));
      if (sites.value.trim() !== (now.websites || []).join(" ")) b.websites = sites.value.split(/\s+/).filter(Boolean);
      await api("PUT", "/v1/channels/whatsapp/profile?number=" + encodeURIComponent(a.phone_number_id), b);
      toast("Saved at Meta");
      return true;
    });
  };
  const at = (a) => "/v1/channels/whatsapp/numbers/" + encodeURIComponent(a.phone_number_id);
  return h("div", {},
    h("div", { class: "bar" }, h("p", { class: "grow note" }, "Answers go from the number somebody wrote to. Everything else goes from the main one."), h("button", { onclick: link }, "Connect on a page"), all.length ? h("button", { onclick: add }, "Add a number") : null),
    table([
      { label: "Number", get: (a) => [h("strong", {}, a.verified_name || ""), " ", a.display_phone || a.phone_number_id, a.main ? h("span", { class: "tag approved", style: "margin-left:6px" }, "main") : null] },
      { label: "State", get: (a) => [healthTag(a.status), a.issue ? h("div", { class: "note bad" }, a.issue) : null] },
      { label: "Quality", get: (a) => (a.quality || "").toLowerCase() }, { label: "New conversations a day", num: true, get: (a) => (a.daily_limit ? num(a.daily_limit) : "") },
      { label: "", get: (a) => h("div", { class: "row" }, h("button", { class: "small", onclick: () => profile(a) }, "Profile"),
        h("button", { class: "small", onclick: () => confirm("Ask Meta for the contacts and conversations of the phone app? It only works in the first day after connecting it.") && act(() => api("POST", "/v1/channels/whatsapp/import?number=" + encodeURIComponent(a.phone_number_id)), "Asked. They come in over the next hours") }, "Bring in history"),
        a.main ? null : [h("button", { class: "small", onclick: () => confirm("Send journeys and campaigns from this number from now on?") && act(() => api("POST", at(a) + "/main"), "It is the main number") }, "Make main"),
          h("button", { class: "small danger", onclick: () => confirm("Remove this number? Conversations stay.") && act(() => api("DELETE", at(a)), "Removed") }, "Remove")]) },
    ], all));
}

async function waQuick() {
  const all = await api("GET", "/v1/quick-replies");
  const edit = (q) => {
    const name = h("input", { maxlength: "60", value: q ? q.name : "" }), words = h("textarea", { value: q ? q.content.body : "" });
    name.disabled = !!q;
    ask(q ? "Change " + q.name : "New quick reply", [field("Name", name), field("Text", words, "{{name}} becomes their first name")], async () => {
      await api("PUT", "/v1/quick-replies/" + encodeURIComponent(name.value.trim()), { content: { type: "text", body: words.value } });
      whatsappPage("quick");
      return true;
    });
  };
  return h("div", {}, h("div", { class: "bar" }, h("p", { class: "grow note" }, "For answers people write again and again. Choosing one in the inbox only fills in the text."), h("button", { class: "primary", onclick: () => edit() }, "New quick reply")),
    table([{ label: "Name", get: (q) => q.name }, { label: "Text", get: (q) => h("div", { style: "white-space:pre-wrap;max-width:480px" }, q.content.body || "(" + q.content.type + ")") }, { label: "Changed", get: (q) => [when(q.updated_at), h("div", { class: "note" }, q.updated_by)] },
      { label: "", get: (q) => h("div", { class: "row" }, q.content.type === "text" ? h("button", { class: "small", onclick: () => edit(q) }, "Change") : null,
        h("button", { class: "small danger", onclick: async () => { if (confirm("Delete " + q.name + "?") && (await attempt(async () => { await api("DELETE", "/v1/quick-replies/" + encodeURIComponent(q.name)); return true; }, "Deleted"))) whatsappPage("quick"); } }, "Delete")) }], all));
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
