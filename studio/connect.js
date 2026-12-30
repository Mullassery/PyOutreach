// PyOutreach Studio: Connect. The other channels, the agents that may be
// asked, the colleagues who write to us, and what was used.
"use strict";

const CONNECT_TABS = [["", "Channels"], ["agents", "Agents"], ["people", "Colleagues"], ["usage", "Usage"], ["backlog", "Backlog"]];

async function connectPage(tab = "") {
  if (!may()) return main().replaceChildren(h("h1", {}, "Connect"), h("p", { class: "note" }, "An administrator looks after this."));
  const body = await ({ agents: agentsTab, people: peopleTab, usage: usageTab, backlog: backlogTab }[tab] || channelsTab)();
  main().replaceChildren(h("h1", {}, "Connect"),
    h("div", { class: "rtabs" }, CONNECT_TABS.map(([k, l]) => h("a", { href: "#/connect" + (k ? "/" + k : ""), class: k === tab ? "on" : "" }, l))), body);
}

const healthTag = (s) => h("span", { class: "tag " + (["connected", "ok"].includes(s) ? "approved" : s === "error" ? "bad" : "") }, s);

// A form in a dialog; `save` returns something when it worked.
function ask(title, parts, save, label = "Save") {
  const dialog = h("dialog", {}, h("h1", {}, title), parts, h("div", { class: "row", style: "margin-top:12px" }, h("span", { class: "grow" }),
    h("button", { onclick: () => dialog.close() }, "Cancel"), h("button", { class: "primary", onclick: async (ev) => {
      const b = ev.currentTarget;
      b.disabled = true;
      if (await attempt(save)) dialog.close();
      b.disabled = false;
    } }, label)));
  dialog.addEventListener("close", () => dialog.remove());
  document.body.append(dialog);
  dialog.showModal();
}

// ---- Channels ----

const secretHint = "The name of a variable on the server, PYOUTREACH_SECRET_…, never the secret itself";
// What each needs, as the API names it.
const CHANNEL_KINDS = {
  web_chat: { name: "Web chat", address: ["Name of your own", "website"], fields: [] },
  slack: { name: "Slack", address: ["Workspace ID", "T024BE7LD"], fields: [["token_env", "Bot token variable"], ["secret_env", "Signing secret variable"]] },
  teams: { name: "Microsoft Teams", address: ["App ID", "00000000-0000-…"], fields: [["secret_env", "Client secret variable"], ["microsoft_tenant", "Your Microsoft tenant's ID"]] },
  instagram: { name: "Instagram", address: ["Account ID", "17841405822304914"], fields: [["token_env", "Access token variable"], ["secret_env", "App secret variable"], ["verify_token_env", "Verify token variable"]] },
  tiktok: { name: "TikTok", address: ["Business account ID", ""], fields: [["token_env", "Refresh token variable"], ["secret_env", "App secret variable"], ["app_id", "App ID"]] },
};

async function channelsTab() {
  const all = await api("GET", "/v1/channels/accounts");
  return h("div", {},
    h("div", { class: "bar" }, h("p", { class: "grow note" }, "Customers write on web chat, Instagram and TikTok, colleagues on Slack and Teams. WhatsApp has its own page."),
      h("button", { class: "primary", onclick: () => attempt(() => channelForm()) }, "Add a channel")),
    table([
      { label: "Channel", get: (a) => [h("strong", {}, a.name), h("div", { class: "note" }, CHANNEL_KINDS[a.channel].name + ", " + a.address)] },
      { label: "State", get: (a) => [healthTag(a.status), a.issue ? h("div", { class: "note bad" }, a.issue) : null] },
      { label: "Last heard from", get: (a) => when(a.last_webhook_at) },
      { label: "Address to enter there", get: (a) => h("div", { class: "code", style: "max-width:340px;overflow-wrap:anywhere" }, a.webhook_path ? location.origin + a.webhook_path : "Account " + a.id) },
      { label: "", get: (a) => h("div", { class: "row" },
        h("button", { class: "small", onclick: async () => { if (await attempt(() => api("POST", "/v1/channels/accounts/" + a.id + "/check"), "Checked")) connectPage(); } }, "Check"),
        h("button", { class: "small", onclick: () => attempt(() => channelForm(a)) }, "Change"),
        h("button", { class: "small danger", onclick: async () => { if (confirm("Remove " + a.name + "? Its conversations stay, but nothing is sent or received.") && (await attempt(async () => { await api("DELETE", "/v1/channels/accounts/" + a.id); return true; }, "Removed"))) connectPage(); } }, "Remove")) },
    ], all));
}

async function channelForm(a) {
  const agents = await api("GET", "/v1/agents");
  const old = (a && a.config) || {};
  const name = h("input", { value: a ? a.name : "" }), rest = h("div"), address = h("input", { class: "code", value: a ? a.address : "" });
  const anonymous = h("input", { type: "checkbox", checked: old.anonymous });
  let inputs = {}, answers;
  const draw = (k) => {
    const kind = CHANNEL_KINDS[k];
    address.placeholder = kind.address[1];
    inputs = Object.fromEntries(kind.fields.map(([f]) => [f, h("input", { class: "code", value: old[f] || "" })]));
    answers = assistantForm(old.assistant, agents, ["slack", "teams"].includes(k));
    rest.replaceChildren(...kids(field(kind.address[0], address), kind.fields.map(([f, l]) => field(l, inputs[f], f.endsWith("_env") ? secretHint : null)),
      k === "web_chat" ? h("label", { class: "row" }, anonymous, "Visitors nobody knows may write") : null, answers.view));
  };
  const kind = sel(Object.entries(CHANNEL_KINDS).map(([k, v]) => [k, v.name]), a ? a.channel : "web_chat", draw);
  kind.disabled = !!a;
  draw(kind.value);
  ask(a ? "Change " + a.name : "Add a channel", [h("div", { class: "split" }, field("Channel", kind), field("Name", name)), rest], async () => {
    const b = Object.assign({}, old, { channel: kind.value, name: name.value.trim(), address: address.value.trim() });
    for (const [f, el] of Object.entries(inputs)) { if (el.value.trim()) b[f] = el.value.trim(); else delete b[f]; }
    if (kind.value === "web_chat") b.anonymous = anonymous.checked;
    const assistant = answers.read();
    if (assistant) b.assistant = assistant; else delete b.assistant;
    const saved = await api(a ? "PUT" : "POST", "/v1/channels/accounts" + (a ? "/" + a.id : ""), b);
    toast(saved.status === "error" ? "Saved, but it does not work yet" : "Saved", saved.status === "error");
    connectPage();
    return saved;
  });
}

// Who answers: nobody, Claude, or a registered agent. Used for WhatsApp too.
function assistantForm(old, agents, employees) {
  old = old || {};
  const auto = old.auto || {};
  const party = employees ? "employee" : "customer";
  const usable = agents.filter((g) => g.active && g.parties.includes(party));
  const who = sel([["", "Nobody"], ["*", "Claude"], ...usable.map((g) => [g.key, "Agent " + g.name])], auto.agent || (old.key_env ? "*" : ""), () => draw());
  const key = h("input", { class: "code", value: old.key_env || "", placeholder: "PYOUTREACH_SECRET_CLAUDE" });
  const notes = h("textarea", { value: old.instructions || "", placeholder: "We sell tea. Be brief and friendly. Orders ship within two days." });
  const files = h("input", { type: "checkbox", checked: old.reads_files });
  const alone = h("input", { type: "checkbox", checked: !!old.auto });
  const topics = h("input", { value: (auto.topics || []).join(", "), placeholder: "opening hours, delivery times" });
  const day = h("input", { type: "number", min: "1", value: auto.answers_a_day || 10 });
  const notice = h("input", { value: auto.notice || 'This is an automatic answer. Write "person" to talk to someone.' });
  const strangers = h("input", { type: "checkbox", checked: auto.strangers });
  const box = h("div"), rules = h("div");
  const byItself = () => alone.checked || who.value !== "*";
  const drawRules = () => rules.replaceChildren(...kids(byItself() ? [
    field("What it may answer by itself", topics, "With commas between them. Everything else waits for a person. An agent can do without"),
    h("div", { class: "split" }, field("Answers to one person a day", day), field("Said before the first one", notice)),
    employees ? h("label", { class: "row" }, strangers, "People who are not known as employees get answers too") : null] : null));
  const draw = () => {
    box.replaceChildren(...kids(who.value ? [
      who.value === "*" ? [h("p", { class: "note" }, "What is written goes to Anthropic, without name or number."), field("Claude API key variable", key, secretHint), field("What it should know", notes), h("label", { class: "row" }, files, "It may look at pictures and PDFs people send")] : h("p", { class: "note" }, "What is written goes to this agent, without name or number. It answers without a person only if that is allowed for the agent."),
      who.value === "*" ? h("label", { class: "row" }, alone, "It may answer without a person") : null, rules] : null));
    drawRules();
  };
  alone.addEventListener("change", drawRules);
  draw();
  return {
    view: h("div", {}, h("h2", {}, "Answers"), field("Who suggests or gives them", who), box),
    read() {
      if (!who.value) return null;
      const b = Object.assign({}, old, { instructions: notes.value, reads_files: files.checked });
      if (key.value.trim()) b.key_env = key.value.trim(); else delete b.key_env;
      delete b.auto;
      if (byItself()) {
        b.auto = Object.assign({}, auto, { topics: topics.value.split(",").map((t) => t.trim()).filter(Boolean), answers_a_day: Number(day.value) || 10, notice: notice.value });
        delete b.auto.agent;
        if (employees) b.auto.strangers = strangers.checked;
      }
      if (who.value !== "*") b.auto.agent = who.value;
      return b;
    },
  };
}

// ---- Agents ----

// How each is spoken to, and what its settings look like.
const PROTOCOLS = {
  a2a: ["A2A", {}], mcp: ["MCP tool", { tool: "ask", argument: "question" }], langgraph: ["LangGraph", { assistant_id: "agent" }], crewai: ["CrewAI", { input: "question" }],
  chat_completions: ["Chat completions, also OpenBSP agents", { model: "agent" }], http: ["Plain HTTP", {}],
  lookup: ["Fixed lookups, without AI", { lookups: [{ words: ["sync", "pipeline"], get: "/api/v1/transport/sync-jobs", answer: "{{ body.data | size }} pipelines" }] }],
};

async function agentsTab() {
  const [all, tasks] = await Promise.all([api("GET", "/v1/agents"), api("GET", "/v1/agent-tasks?limit=50")]);
  const names = Object.fromEntries(all.map((g) => [g.key, g.name]));
  return h("div", {},
    h("div", { class: "bar" }, h("p", { class: "grow note" }, "Agents that run elsewhere. They see only what they are allowed to, and never send anything themselves."),
      h("button", { class: "primary", onclick: () => agentForm() }, "Add an agent")),
    table([
      { label: "Agent", get: (g) => [h("strong", {}, g.name), h("div", { class: "note code" }, g.key), g.description ? h("div", { class: "note" }, g.description) : null] },
      { label: "Speaks", get: (g) => PROTOCOLS[g.protocol][0] },
      { label: "State", get: (g) => [g.active ? healthTag(g.status) : h("span", { class: "tag" }, "off"), g.issue ? h("div", { class: "note bad" }, g.issue) : null] },
      { label: "May", get: (g) => [g.parties.length ? "see questions of " + g.parties.map((p) => p + "s").join(" and ") : "", g.may_answer ? "answer without a person" : "", g.sees_history ? "see the last messages" : "", g.open_to_agents ? "be asked by agents" : ""].filter(Boolean).join(", ") || "be tried out here" },
      { label: "", get: (g) => h("div", { class: "row" },
        h("button", { class: "small", onclick: () => tryAgent(g) }, "Try"),
        h("button", { class: "small", onclick: async () => { if (await attempt(() => api("POST", "/v1/agents/" + encodeURIComponent(g.key) + "/check"), "Checked")) connectPage("agents"); } }, "Check"),
        h("button", { class: "small", onclick: () => agentForm(g) }, "Change"),
        h("button", { class: "small danger", onclick: async () => { if (confirm("Remove " + g.name + "?") && (await attempt(async () => { await api("DELETE", "/v1/agents/" + encodeURIComponent(g.key)); return true; }, "Removed"))) connectPage("agents"); } }, "Remove")) },
    ], all),
    h("h2", {}, "Last questions"),
    table([
      { label: "Asked", get: (t) => [when(t.created_at), h("div", { class: "note" }, t.asked_as + (t.asked_by ? ", " + t.asked_by : ""))] },
      { label: "Agent", get: (t) => names[t.agent] || t.agent },
      { label: "Question", get: (t) => h("div", { style: "max-width:320px;white-space:pre-wrap" }, t.question) },
      { label: "Answer", get: (t) => [h("div", { style: "max-width:320px;white-space:pre-wrap" }, t.answer || t.error || ""), t.needs_person ? h("span", { class: "tag in_review" }, t.reason || "needs a person") : null] },
      { label: "State", get: (t) => h("span", { class: "tag " + ({ done: "approved", failed: "bad" }[t.state] || "") }, t.state) },
      { label: "", get: (t) => (["queued", "working"].includes(t.state) ? h("button", { class: "small", onclick: async () => { if (await attempt(() => api("POST", "/v1/agent-tasks/" + t.id + "/cancel"), "Cancelled")) connectPage("agents"); } }, "Cancel") : null) },
    ], tasks));
}

function agentForm(g) {
  g = g || { key: "", name: "", description: "", protocol: "a2a", url: "", config: {}, parties: [], active: true };
  const isNew = !g.key;
  const input = (v, placeholder, code) => h("input", { value: v || "", placeholder, class: code ? "code" : "" });
  const box = (on) => h("input", { type: "checkbox", checked: on });
  const key = input(g.key, "data-pipelines", true), name = input(g.name, "Data pipelines"), about = input(g.description, "Knows how the data syncs are doing"), url = input(g.url, "https://agents.example.com", true), secret = input(g.secret_env, "PYOUTREACH_SECRET_AGENT", true);
  key.disabled = !isNew;
  const config = h("textarea", { class: "code", value: JSON.stringify(g.config, null, 2) });
  const protocol = sel(Object.entries(PROTOCOLS).map(([k, v]) => [k, v[0]]), g.protocol, (k) => (config.value = JSON.stringify(PROTOCOLS[k][1], null, 2)));
  const customers = box(g.parties.includes("customer")), employees = box(g.parties.includes("employee")), answer = box(g.may_answer), history = box(g.sees_history), open = box(g.open_to_agents), active = box(g.active);
  ask(isNew ? "Add an agent" : "Change " + g.name, [
    h("div", { class: "split" }, field("Name", name), field("Key", key)), field("What it knows", about),
    h("div", { class: "split" }, field("How it is spoken to", protocol), field("Address", url)),
    field("Its key's variable", secret, secretHint), field("Settings", config, "What this way of speaking needs. See docs/CONNECT.md"),
    h("h3", {}, "It may"),
    [[customers, "See customers' questions"], [employees, "See colleagues' questions"], [answer, "Answer without a person, where the channel allows it"], [history, "See the last messages too"], [open, "Be asked by other agents"], [active, "Be used at all"]].map(([el, l]) => h("label", { class: "row" }, el, l)),
  ], async () => {
    let settings;
    try { settings = JSON.parse(config.value || "{}"); } catch { throw new Error("The settings are not valid JSON"); }
    const b = { name: name.value.trim(), description: about.value.trim(), protocol: protocol.value, url: url.value.trim(), config: settings, parties: [customers.checked && "customer", employees.checked && "employee"].filter(Boolean),
      may_answer: answer.checked, sees_history: history.checked, open_to_agents: open.checked, active: active.checked };
    if (secret.value.trim()) b.secret_env = secret.value.trim();
    const saved = await api("PUT", "/v1/agents/" + encodeURIComponent(key.value.trim()), b);
    toast(saved.status === "error" ? "Saved, but it does not answer yet" : "Saved", saved.status === "error");
    connectPage("agents");
    return saved;
  });
}

function tryAgent(g) {
  const question = h("textarea", { "aria-label": "Question" }), out = h("div", { style: "white-space:pre-wrap" });
  const show = async (t) => {
    while (["queued", "working"].includes(t.state) && document.contains(out)) {
      out.replaceChildren(h("p", { class: "note" }, "It is thinking."));
      await new Promise((r) => setTimeout(r, 1500));
      t = await api("GET", "/v1/agent-tasks/" + t.id);
    }
    out.replaceChildren(...kids(h("p", {}, t.answer || t.error || "No answer"), t.needs_person ? h("p", { class: "note" }, "It wants a person: " + (t.reason || "")) : null));
  };
  let key = crypto.randomUUID();
  question.addEventListener("input", () => (key = crypto.randomUUID()));
  ask("Ask " + g.name, [question, out], async () => {
    await show(await api("POST", "/v1/agents/" + encodeURIComponent(g.key) + "/ask", { question: question.value }, false, { "Idempotency-Key": key }));
    return false;
  }, "Ask");
}

// ---- Colleagues ----

async function peopleTab() {
  const [all, links, accounts, talks] = await Promise.all([api("GET", "/v1/employees"), api("GET", "/v1/employees/links"), api("GET", "/v1/channels/accounts"), api("GET", "/v1/conversations?party=employee&limit=200")]);
  const strangers = talks.filter((c) => !c.employee_id);
  const link = async (account, person, employee_id) => { if (await attempt(async () => { await api("PUT", "/v1/channels/accounts/" + account + "/people/" + encodeURIComponent(person), { employee_id }); return true; }, "Saved")) connectPage("people"); };
  const form = (p) => {
    const id = h("input", { class: "code", value: p ? p.employee_id : "" }), name = h("input", { value: p ? p.name : "" }), email = h("input", { type: "email", value: (p && p.email) || "" }), active = h("input", { type: "checkbox", checked: p ? p.active : true });
    id.disabled = !!p;
    ask(p ? "Change " + p.name : "Add a colleague", [field("Name", name), field("Employee ID", id), field("Work email", email, "Slack recognises them by it"), h("label", { class: "row" }, active, "Works here")], async () => {
      const b = { name: name.value.trim(), active: active.checked };
      if (email.value.trim()) b.email = email.value.trim();
      const saved = await api("PUT", "/v1/employees/" + encodeURIComponent(id.value.trim()), b);
      connectPage("people");
      return saved;
    });
  };
  return h("div", {},
    h("div", { class: "bar" }, h("p", { class: "grow note" }, "Kept apart from customers. An answer meant for employees goes only to people listed here."), h("button", { class: "primary", onclick: () => form() }, "Add a colleague")),
    strangers.length ? [h("h2", {}, "Who is this?"), table([
      { label: "Writes on", get: (c) => (CHANNEL_KINDS[c.channel] || { name: c.channel }).name }, { label: "As", get: (c) => c.contact_name || c.contact_user_id },
      { label: "Is", get: (c) => sel([["", "Choose"], ...all.filter((p) => p.active).map((p) => [p.employee_id, p.name])], "", (v) => v && link(c.phone_number_id, c.contact_user_id, v)) },
    ], strangers), h("h2", {}, "Colleagues")] : null,
    table([
      { label: "Name", get: (p) => [p.name, h("div", { class: "note code" }, p.employee_id)] }, { label: "Email", get: (p) => p.email || "" }, { label: "", get: (p) => (p.active ? "" : h("span", { class: "tag" }, "left")) },
      { label: "Writes as", get: (p) => links.filter((l) => l.employee_id === p.employee_id).map((l) => h("div", { class: "row" }, (accounts.find((a) => a.id === l.account_id) || {}).name + ": " + l.person, h("button", { class: "small", onclick: () => link(l.account_id, l.person, null) }, "Not them"))) },
      { label: "", get: (p) => h("div", { class: "row" }, h("button", { class: "small", onclick: () => form(p) }, "Change"),
        h("button", { class: "small danger", onclick: async () => { if (confirm("Erase " + p.name + " with every conversation? This cannot be undone.") && (await attempt(async () => { await api("DELETE", "/v1/employees/" + encodeURIComponent(p.employee_id)); return true; }, "Erased"))) connectPage("people"); } }, "Erase")) },
    ], all));
}

// ---- Usage and backlog ----

async function usageTab() {
  const { usage, monthly_limits: limits } = await api("GET", "/v1/usage");
  const now = new Date().toISOString().slice(0, 7);
  const said = (k) => k.replace(/_/g, " ");
  const used = (k) => usage.filter((u) => u.kind === k && u.month.startsWith(now)).reduce((n, u) => n + u.n, 0);
  return h("div", {},
    h("p", { class: "note" }, "Counted by month, in UTC. Limits are set on the server."),
    table([{ label: "This month", get: ([k]) => said(k) }, { label: "Used", num: true, get: ([k]) => num(used(k)) }, { label: "Limit", get: ([k, l]) => (l === null ? "None" : meter(l ? Math.min(1, used(k) / l) : 1, num(l))) }], Object.entries(limits)),
    h("h2", {}, "By month"),
    table([{ label: "Month", get: (u) => u.month.slice(0, 7) }, { label: "What", get: (u) => said(u.kind) }, { label: "By", get: (u) => u.what }, { label: "Number", num: true, get: (u) => num(u.n) }], usage));
}

async function backlogTab() {
  const b = await api("GET", "/v1/backlog");
  const again = async (path, body, sure) => {
    if (sure && !confirm(sure)) return;
    const r = await attempt(() => api("POST", path, body));
    if (r) { toast(num(Object.values(r).find((v) => typeof v === "number")) + " will be tried again"); connectPage("backlog"); }
  };
  const why = (r) => (r.reason || "").replace(/_/g, " ");
  return h("div", {},
    h("p", { class: "note" }, "What waits, what was given up in the last seven days, and where to go on from."),
    h("h2", {}, "Waiting"),
    table([{ label: "Channel", get: (r) => r.channel }, { label: "From", get: (r) => r.from }, { label: "Why", get: why }, { label: "Messages", num: true, get: (r) => num(r.messages) }, { label: "Since", get: (r) => when(r.oldest) }, { label: "Next try", get: (r) => when(r.next_try) }], b.waiting),
    h("h2", {}, "Given up"),
    table([{ label: "Channel", get: (r) => r.channel }, { label: "", get: (r) => ({ unknown: "may have arrived" }[r.status] || r.status) }, { label: "Why", get: why }, { label: "Messages", num: true, get: (r) => num(r.messages) }, { label: "Last", get: (r) => when(r.last) }], b.gave_up),
    h("h2", {}, "Journeys with problems"),
    table([{ label: "Journey", get: (j) => h("a", { href: "#/journey/" + j.journey_id }, j.name) }, { label: "Trying again", num: true, get: (j) => num(j.retrying) }, { label: "Stopped", num: true, get: (j) => num(j.failed) }, { label: "Last problem", get: (j) => j.last_error },
      { label: "", get: (j) => h("div", { class: "row" }, j.failed ? h("button", { class: "small", onclick: () => again("/v1/executions/retry", { journey_id: j.journey_id }) }, "Go on where they stopped") : null) }], b.journeys),
    h("h2", {}, "Send expired messages again"),
    h("div", { class: "row" }, h("p", { class: "note grow" }, "Those of one journey that were too late, for example after an outage. Consent and limits are checked again."), h("button", { onclick: async () => {
      const list = await attempt(() => api("GET", "/v1/journeys"));
      if (!list) return;
      const which = sel(list.map((j) => [j.id, j.name]), "", () => {});
      ask("Send expired messages again", field("Journey", which), async () => { await again("/v1/messages/resend", { journey_id: which.value }); return true; }, "Send again");
    } }, "Choose a journey")),
    h("h2", {}, "Schedules"),
    table([{ label: "Journey", get: (s) => h("a", { href: "#/journey/" + s.journey_id }, s.name) }, { label: "Running since", get: (s) => when(s.run_at) }, { label: "Let in so far", num: true, get: (s) => num(s.entered) }, { label: "Last", get: (s) => when(s.last_run_at) }, { label: "Next", get: (s) => when(s.next_run_at) }], b.schedules),
    b.incoming.waiting || b.incoming.gave_up ? h("p", {}, num(b.incoming.waiting) + " reports from Meta wait, " + num(b.incoming.gave_up) + " need attention. ", h("a", { href: "#/whatsapp/events" }, "Look")) : null);
}

PAGES.connect = connectPage;
