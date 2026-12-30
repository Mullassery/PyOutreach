// PyOutreach Email Studio: the editor for designs the server compiles.
// Everything it shows comes from the API; it keeps no state of its own
// beyond the API key, which lives in this tab's session storage only.
"use strict";

const S = { key: sessionStorage.getItem("po-key") || "", schema: null, fields: null };
const $ = (sel, root = document) => root.querySelector(sel);
const main = () => $("#main");

// ---- Small helpers ----

function h(tag, attrs, ...children) {
  const el = document.createElement(tag);
  for (const [k, v] of Object.entries(attrs || {})) {
    if (v === undefined || v === null || v === false) continue;
    if (k.startsWith("on")) el.addEventListener(k.slice(2), v);
    else if (k === "class") el.className = v;
    else if (k === "value") el.value = v;
    else if (k === "checked") el.checked = !!v;
    else el.setAttribute(k, v === true ? "" : v);
  }
  for (const c of children.flat(Infinity)) {
    if (c === null || c === undefined || c === false) continue;
    el.append(c instanceof Node ? c : document.createTextNode(String(c)));
  }
  return el;
}

// replaceChildren takes nodes one by one; the pages build nested lists.
function kids(...list) {
  return list.flat(Infinity).filter((k) => k !== null && k !== undefined && k !== false);
}

function toast(text, bad) {
  const t = $("#toast");
  t.textContent = text;
  t.className = "on" + (bad ? " bad" : "");
  clearTimeout(toast.timer);
  toast.timer = setTimeout(() => (t.className = ""), bad ? 6000 : 2500);
}

function problem(e) {
  if (e && e.data && Array.isArray(e.data.issues)) {
    return e.data.issues.map((i) => (i.node ? i.node + ": " : "") + i.message).join("; ");
  }
  return (e && e.message) || String(e);
}

async function api(method, path, body, raw, headers) {
  const opt = { method, headers: Object.assign({ Authorization: "Bearer " + S.key }, headers) };
  if (body !== undefined) {
    if (raw) opt.body = body;
    else {
      opt.headers["Content-Type"] = "application/json";
      opt.body = JSON.stringify(body);
    }
  }
  const r = await fetch(path, opt);
  const text = await r.text();
  let data = null;
  try {
    data = text ? JSON.parse(text) : null;
  } catch {
    data = text;
  }
  if (r.status === 401) {
    signOut();
    throw new Error("The key was not accepted");
  }
  if (!r.ok) {
    const e = new Error((data && data.error) || "HTTP " + r.status);
    e.status = r.status;
    e.data = data;
    throw e;
  }
  return data;
}

// Runs an action and reports how it went.
async function attempt(fn, done) {
  try {
    const out = await fn();
    if (done) toast(done);
    return out;
  } catch (e) {
    toast(e.status === 403 ? "Your key may not do this" : problem(e), true);
    return undefined;
  }
}

function field(label, input, hint) {
  return h("label", { class: "field" }, h("span", {}, label), input, hint ? h("small", { class: "note" }, hint) : null);
}

function uid() {
  return "n" + Math.random().toString(36).slice(2, 10);
}

function clone(v) {
  return JSON.parse(JSON.stringify(v));
}

function when(t) {
  return t ? new Date(t).toLocaleString() : "";
}

// ---- Sign in and routing ----

function signOut() {
  S.key = "";
  S.me = null;
  sessionStorage.removeItem("po-key");
  route();
}

function login() {
  $("#out").hidden = true;
  const key = h("input", { type: "password", autocomplete: "off", placeholder: "API key" });
  const go = async (ev) => {
    ev.preventDefault();
    S.key = key.value.trim();
    try {
      S.me = await api("GET", "/v1/me");
      if (["ai_agent", "ingest"].includes(S.me.role)) throw new Error("This key is for software, not for people");
      sessionStorage.setItem("po-key", S.key);
      route();
    } catch (e) {
      S.key = "";
      toast(problem(e), true);
    }
  };
  main().className = "";
  main().replaceChildren(...kids(
    h("form", { class: "card login", onsubmit: go },
      h("h1", {}, "Sign in"),
      h("p", { class: "note" }, "Use a PyOutreach API key with the admin, designer, inbox or helpdesk role. It is kept in this tab only."),
      field("API key", key),
      h("button", { class: "primary" }, "Sign in"))
  ));
  key.focus();
}

const PAGES = {
  emails: emailsPage,
  email: editor,
  brands: brandsPage,
  components: componentsPage,
  media: mediaPage,
  products: productsPage,
  topics: topicsPage,
  settings: settingsPage,
};

async function route() {
  if (!S.key) return login();
  $("#out").hidden = false;
  if (!S.me) S.me = await api("GET", "/v1/me").catch(() => null);
  if (!S.key) return;
  const home = S.me && ["inbox", "helpdesk"].includes(S.me.role) ? "inbox" : "journeys";
  const [page, ...rest] = (location.hash.replace(/^#\/?/, "") || home).split("/");
  for (const a of document.querySelectorAll("#nav a")) {
    const href = a.getAttribute("href");
    a.classList.toggle("on", href === "#/" + page || (page === "email" && href === "#/emails") || (page === "journey" && href === "#/journeys") || (page === "campaign" && href === "#/campaigns"));
  }
  if (leaving() && !(page === "journey" && rest[0] === J.id) && !confirm("Leave without saving the journey?")) {
    history.replaceState(null, "", "#/journey/" + J.id);
    return;
  }
  if (E && E.dirty && !(page === "email" && decodeURIComponent(rest.join("/")) === E.key)) {
    if (!confirm("Leave without saving your changes?")) {
      history.replaceState(null, "", "#/email/" + encodeURIComponent(E.key));
      return;
    }
  }
  E = null;
  J = null;
  main().className = "";
  try {
    // People at the help desk see conversations with colleagues, and nothing else.
    const desk = S.me && S.me.role === "helpdesk";
    if (!S.schema && !desk) S.schema = await api("GET", "/v1/studio/schema");
    for (const l of document.querySelectorAll("#nav a")) l.hidden = !!desk && l.getAttribute("href") !== "#/inbox";
    if (desk && page !== "inbox") return void (location.hash = "#/inbox");
    await (PAGES[page] || PAGES.journeys || emailsPage)(...rest.map(decodeURIComponent));
  } catch (e) {
    main().replaceChildren(...kids(h("div", { class: "card" }, h("h1", {}, "Something went wrong"), h("p", {}, problem(e)))));
  }
}

// ---- Emails ----

async function emailsPage() {
  const q = h("input", { placeholder: "Search by name, key or subject" });
  const state = h("select", {}, ["", "draft", "in_review", "approved", "published"].map((s) => h("option", { value: s }, s ? s.replace("_", " ") : "Any state")));
  const archived = h("input", { type: "checkbox" });
  const list = h("div");
  const load = async () => {
    const params = new URLSearchParams();
    if (q.value) params.set("search", q.value);
    if (state.value) params.set("state", state.value);
    if (archived.checked) params.set("archived", "true");
    const emails = await api("GET", "/v1/studio/emails?" + params);
    list.replaceChildren(...kids(
      emails.length === 0
        ? h("p", { class: "note" }, "No emails yet. Make one from a starter.")
        : h("table", { class: "list" },
            h("tr", {}, h("th", {}, "Email"), h("th", {}, "Subject"), h("th", {}, "State"), h("th", {}, "Published"), h("th", {}, "Changed")),
            emails.map((e) =>
              h("tr", {},
                h("td", {}, h("a", { href: "#/email/" + encodeURIComponent(e.key) }, e.name), h("div", { class: "note code" }, e.key)),
                h("td", {}, e.design.subject),
                h("td", {}, h("span", { class: "tag " + e.state }, e.archived_at ? "archived" : e.state.replace("_", " "))),
                h("td", {}, e.published_version ? "version " + e.published_version : ""),
                h("td", {}, when(e.updated_at), h("div", { class: "note" }, e.updated_by))
              )
            ))
    ));
  };
  let timer;
  q.addEventListener("input", () => {
    clearTimeout(timer);
    timer = setTimeout(load, 250);
  });
  state.addEventListener("change", load);
  archived.addEventListener("change", load);
  main().replaceChildren(...kids(
    h("div", { class: "bar" }, h("h1", { class: "grow" }, "Emails"), h("button", { class: "primary", onclick: newEmail }, "New email")),
    h("div", { class: "bar" }, h("div", { class: "grow" }, q), state, h("label", { class: "row" }, archived, "Archived")),
    list
  ));
  await load();
}

async function newEmail() {
  const brands = await api("GET", "/v1/studio/brands");
  const name = h("input", { placeholder: "Spring sale" });
  const key = h("input", { placeholder: "spring-sale", class: "code" });
  name.addEventListener("input", () => {
    if (!key.dataset.touched) key.value = name.value.toLowerCase().replace(/[^a-z0-9]+/g, "-").replace(/^-|-$/g, "");
  });
  key.addEventListener("input", () => (key.dataset.touched = "1"));
  const brand = h("select", {}, h("option", { value: "" }, "No brand"), brands.map((b) => h("option", { value: b.key }, b.name || b.key)));
  let starter = "blank";
  const starters = h("div", { class: "starters" });
  const drawStarters = () =>
    starters.replaceChildren(...kids(
      S.schema.starters.map((s) =>
        h("button", { type: "button", class: s.key === starter ? "on" : "", onclick: () => ((starter = s.key), drawStarters()) },
          h("strong", {}, s.name), h("small", {}, s.description))
      )
    ));
  drawStarters();
  const copyOf = h("input", { placeholder: "Key of an email to copy (optional)", class: "code" });
  const template = h("input", { placeholder: "Key of an existing email template to take over (optional)", class: "code" });
  const dialog = h("dialog", {},
    h("h1", {}, "New email"),
    h("div", { class: "split" }, field("Name", name), field("Key, used by journeys", key)),
    field("Brand", brand),
    h("h3", {}, "Start from"),
    starters,
    field("Or copy an email", copyOf),
    field("Or take over a template made elsewhere", template),
    h("div", { class: "row" },
      h("span", { class: "grow" }),
      h("button", { onclick: () => dialog.close() }, "Cancel"),
      h("button", {
        class: "primary",
        onclick: async () => {
          const body = { key: key.value.trim(), name: name.value.trim(), brand: brand.value || undefined };
          if (copyOf.value.trim()) body.copy_of = copyOf.value.trim();
          else if (template.value.trim()) body.template = template.value.trim();
          else body.starter = starter;
          const e = await attempt(() => api("POST", "/v1/studio/emails", body));
          if (e) {
            dialog.close();
            location.hash = "#/email/" + encodeURIComponent(e.key);
          }
        },
      }, "Create"))
  );
  dialog.addEventListener("close", () => dialog.remove());
  document.body.append(dialog);
  dialog.showModal();
  name.focus();
}

// ---- The editor ----

let E = null;

function walkLists(d, fn) {
  const visit = (list, owner) => {
    fn(list, owner);
    for (const b of list) {
      (b.cases || []).forEach((c) => visit(c.blocks || (c.blocks = []), b));
      if (b.type === "choose") visit(b.otherwise || (b.otherwise = []), b);
      if (b.type === "repeat") visit(b.blocks || (b.blocks = []), b);
    }
  };
  for (const s of d.sections) for (const c of s.columns || []) visit(c.blocks, s);
}

function findBlock(id) {
  let found = null;
  walkLists(E.design, (list) => {
    const i = list.findIndex((b) => b.id === id);
    if (i >= 0 && !found) found = { list, index: i, block: list[i] };
  });
  return found;
}

function findSection(id) {
  const i = E.design.sections.findIndex((s) => s.id === id);
  return i < 0 ? null : { index: i, section: E.design.sections[i] };
}

function blockSchema(type) {
  return S.schema.blocks.find((b) => b.type === type);
}

function newBlock(type) {
  return Object.assign({ type, id: uid() }, clone(blockSchema(type).new || {}));
}

function newSection(columns) {
  return { id: uid(), columns: Array.from({ length: columns }, () => ({ blocks: [] })) };
}

async function editor(key) {
  const [email, brands, components] = await Promise.all([
    api("GET", "/v1/studio/emails/" + encodeURIComponent(key)),
    api("GET", "/v1/studio/brands"),
    api("GET", "/v1/studio/components"),
  ]);
  if (!S.fields) S.fields = await api("GET", "/v1/studio/fields").catch(() => ({ customer: [], events: {}, journey: [], links: [] }));
  E = {
    key,
    email,
    design: email.design,
    revision: email.revision,
    selected: null,
    mode: "visual",
    device: "desktop",
    dark: false,
    variant: "A",
    language: "",
    findings: [],
    dirty: false,
    brands,
    components,
  };
  main().className = "wide";
  main().replaceChildren(...kids(
    h("div", { class: "studio" },
      h("div", { class: "head", id: "head" }),
      h("div", { class: "palette", id: "palette" }),
      h("div", { class: "stage", id: "stage" }),
      h("div", { class: "props", id: "props" }))
  ));
  drawHead();
  drawPalette();
  drawProps();
  await refresh();
}

function drawHead() {
  const e = E.email;
  const mode = (m, label) => h("button", { class: E.mode === m ? "on" : "", onclick: () => setMode(m) }, label);
  const variants = ["A", ...((E.design.experiment && E.design.experiment.variants) || []).map((v) => v.name)];
  const languages = ["", ...Object.keys(E.design.translations || {})];
  const pick = (values, current, label, set) =>
    values.length > 1
      ? h("select", { onchange: (ev) => { set(ev.target.value); refresh(); }, style: "width:auto" },
          values.map((v) => h("option", { value: v, selected: v === current }, label(v))))
      : null;
  $("#head").replaceChildren(...kids(
    h("a", { href: "#/emails" }, "Emails"),
    h("span", { class: "title" }, e.name),
    h("span", { class: "tag " + e.state }, e.archived_at ? "archived" : e.state.replace("_", " ")),
    e.published_version ? h("span", { class: "note" }, "live: version " + e.published_version) : null,
    E.dirty ? h("span", { class: "note" }, "Unsaved changes") : null,
    h("span", { class: "grow" }),
    pick(variants, E.variant, (v) => "Variant " + v, (v) => (E.variant = v)),
    pick(languages, E.language, (l) => l || "Main language", (l) => (E.language = l)),
    h("div", { class: "tabs" }, mode("visual", "Design"), mode("code", "Code"), mode("preview", "Preview")),
    h("button", { onclick: save, disabled: !E.dirty }, "Save"),
    h("button", { onclick: () => lifecycle() }, "Review and publish")
  ));
}

function drawPalette() {
  const groups = {};
  for (const b of S.schema.blocks) (groups[b.group] = groups[b.group] || []).push(b);
  const drag = (payload) => (ev) => {
    ev.dataTransfer.setData("text/plain", JSON.stringify(payload));
    ev.dataTransfer.effectAllowed = "copy";
  };
  const item = (label, payload, add) =>
    h("button", { class: "item", draggable: "true", ondragstart: drag(payload), onclick: add, title: "Drag onto the email, or click to add" }, label);
  $("#palette").replaceChildren(...kids(
    h("h3", {}, "Sections"),
    [1, 2, 3, 4].map((n) => item(n === 1 ? "One column" : n + " columns", { section: n }, () => insertSection(newSection(n)))),
    E.components.length ? h("h3", {}, "Components") : null,
    E.components.map((c) =>
      item(c.name, { component: c.key }, () => insertSection({ id: uid(), component: c.key }))
    ),
    Object.entries(groups).map(([group, blocks]) => [
      h("h3", {}, group),
      blocks.map((b) => item(b.label, { block: b.type }, () => insertBlock(newBlock(b.type)))),
    ])
  ));
}

function insertSection(s, at) {
  const sel = E.selected && E.selected.kind === "section" ? findSection(E.selected.id) : null;
  const index = at !== undefined ? at : sel ? sel.index + 1 : E.design.sections.length;
  E.design.sections.splice(index, 0, s);
  select("section", s.id);
  changed();
}

// After the selected block, or at the end of the selected section, or in a new one.
function insertBlock(b, target) {
  if (target) target.list.splice(target.index, 0, b);
  else if (E.selected && E.selected.kind === "block" && findBlock(E.selected.id)) {
    const f = findBlock(E.selected.id);
    f.list.splice(f.index + 1, 0, b);
  } else {
    const sel = E.selected && E.selected.kind === "section" ? findSection(E.selected.id) : null;
    const s = sel && !sel.section.component ? sel.section : E.design.sections.slice().reverse().find((s) => !s.component && !s.locked);
    if (s) s.columns[0].blocks.push(b);
    else {
      const n = newSection(1);
      n.columns[0].blocks.push(b);
      E.design.sections.push(n);
    }
  }
  select("block", b.id);
  changed();
}

function setMode(m) {
  if (E.mode === "code" && m !== "code" && E.codeChanged) {
    if (!confirm("Leave code view without applying your changes?")) return;
  }
  E.mode = m;
  E.codeChanged = false;
  drawHead();
  refresh();
}

function changed() {
  E.dirty = true;
  drawHead();
  drawProps();
  clearTimeout(changed.timer);
  changed.timer = setTimeout(refresh, 200);
}

function select(kind, id) {
  const same = E.selected && kind && E.selected.id === id;
  E.selected = kind ? { kind, id } : null;
  drawProps();
  if (!same) $("#props").scrollTop = 0;
  highlight();
}

// What the stage shows: the canvas, the code, or a filled-in preview.
async function refresh() {
  const stage = $("#stage");
  if (!stage) return;
  if (E.mode === "code") return drawCode(stage);
  if (E.mode === "preview") return drawPreview(stage);
  const seq = (refresh.seq = (refresh.seq || 0) + 1);
  let r;
  try {
    r = await api("POST", "/v1/studio/render", { design: E.design, variant: E.variant, language: E.language, canvas: true });
  } catch (e) {
    toast(problem(e), true);
    return;
  }
  if (seq !== refresh.seq) return;
  // The design stays the editor's own: the panel holds references into it,
  // and new parts get their ids here, which the server keeps.
  E.findings = r.findings;
  E.size = r.bytes;
  drawFrame(stage, r.html, true);
  if (!E.selected) drawProps();
}

const CANVAS_STYLE =
  "[data-po]{cursor:pointer;outline-offset:-1px}[data-po]:hover{outline:1px dashed #2557d6}" +
  "[data-po].po-on{outline:2px solid #2557d6!important}[data-po-empty]{background:repeating-linear-gradient(45deg,#f3f4f6,#f3f4f6 6px,#fff 6px,#fff 12px)}" +
  ".po-drop{box-shadow:inset 0 -3px 0 #2557d6}";

function drawFrame(stage, html, editable) {
  stage.className = "stage";
  let frame = $("iframe", stage);
  if (!frame) {
    frame = h("iframe", { sandbox: "allow-same-origin", title: "The email" });
    stage.replaceChildren(...kids(frame));
  }
  frame.className = E.device === "phone" ? "phone" : "";
  let doc = html;
  if (E.dark) doc = doc.replace(/@media\s*\(prefers-color-scheme:\s*dark\)/g, "@media all");
  if (editable) doc = doc.replace(/<\/head>/i, "<style>" + CANVAS_STYLE + "</style></head>");
  const scroll = frame.contentWindow ? frame.contentWindow.scrollY : 0;
  frame.onload = () => {
    const d = frame.contentDocument;
    frame.style.height = Math.max(600, d.documentElement.scrollHeight + 20) + "px";
    frame.contentWindow.scrollTo(0, scroll);
    if (editable) wireCanvas(d);
    else for (const a of d.querySelectorAll("a")) a.addEventListener("click", (ev) => ev.preventDefault());
  };
  frame.srcdoc = doc;
}

function wireCanvas(d) {
  d.addEventListener("click", (ev) => {
    ev.preventDefault();
    const el = ev.target.closest("[data-po]");
    if (!el) return select(null);
    const id = el.getAttribute("data-po");
    select(findBlock(id) ? "block" : "section", id);
  });
  let over = null;
  const mark = (el) => {
    if (over) over.classList.remove("po-drop");
    over = el;
    if (el) el.classList.add("po-drop");
  };
  d.addEventListener("dragover", (ev) => {
    ev.preventDefault();
    mark(ev.target.closest("[data-po],[data-po-empty]"));
  });
  d.addEventListener("dragleave", () => mark(null));
  d.addEventListener("drop", (ev) => {
    ev.preventDefault();
    mark(null);
    let payload;
    try {
      payload = JSON.parse(ev.dataTransfer.getData("text/plain"));
    } catch {
      return;
    }
    dropAt(payload, ev.target);
  });
  highlight();
}

function dropAt(payload, target) {
  const empty = target.closest("[data-po-empty]");
  const at = target.closest("[data-po]");
  const sectionEl = target.closest("[data-po]") && findSection(target.closest("[data-po]").getAttribute("data-po"))
    ? target.closest("[data-po]")
    : null;
  const owner = (el) => {
    for (let n = el; n; n = n.parentElement && n.parentElement.closest("[data-po]")) {
      const s = findSection(n.getAttribute("data-po"));
      if (s) return s;
    }
    return null;
  };
  if (payload.section || payload.component) {
    const s = payload.section ? newSection(payload.section) : { id: uid(), component: payload.component };
    const after = at ? owner(at) : null;
    return insertSection(s, after ? after.index + 1 : undefined);
  }
  const b = newBlock(payload.block);
  if (empty) {
    const s = owner(empty);
    if (!s || s.section.locked) return toast("That section is locked", true);
    s.section.columns[Number(empty.getAttribute("data-po-empty")) || 0].blocks.push(b);
    select("block", b.id);
    return changed();
  }
  const f = at && findBlock(at.getAttribute("data-po"));
  if (f) return insertBlock(b, { list: f.list, index: f.index + 1 });
  if (sectionEl) {
    const s = findSection(sectionEl.getAttribute("data-po")).section;
    if (s.component || s.locked) return toast("Add blocks to a section of your own", true);
    s.columns[0].blocks.push(b);
    select("block", b.id);
    return changed();
  }
  insertBlock(b);
}

function highlight() {
  const frame = $("#stage iframe");
  const d = frame && frame.contentDocument;
  if (!d) return;
  for (const el of d.querySelectorAll(".po-on")) el.classList.remove("po-on");
  if (!E.selected) return;
  const el = d.querySelector('[data-po="' + CSS.escape(E.selected.id) + '"]');
  if (el) {
    el.classList.add("po-on");
    el.scrollIntoView({ block: "nearest" });
  }
}

async function drawCode(stage) {
  const r = await attempt(() => api("POST", "/v1/studio/convert", { design: E.design }));
  if (!r) return;
  stage.className = "stage code";
  const area = h("textarea", { class: "code", spellcheck: "false" });
  area.value = r.markup;
  area.addEventListener("input", () => (E.codeChanged = true));
  const apply = async () => {
    const out = await attempt(() => api("POST", "/v1/studio/convert", { design: E.design, markup: area.value }));
    if (!out) return;
    E.design = out.design;
    E.codeChanged = false;
    E.dirty = true;
    toast("Applied");
    drawHead();
    drawProps();
  };
  stage.replaceChildren(...kids(
    h("div", { style: "display:flex;flex-direction:column;height:100%" },
      h("div", { class: "bar", style: "padding:8px 12px;margin:0;background:#fff;border-bottom:1px solid var(--line)" },
        h("span", { class: "note grow" }, "The same email as markup. Plain HTML you paste becomes an HTML block."),
        h("button", { class: "primary", onclick: apply }, "Apply")),
      area)
  ));
}

async function drawPreview(stage) {
  const r = await attempt(() =>
    api("POST", "/v1/studio/emails/" + encodeURIComponent(E.key) + "/preview", {
      variant: E.variant === "A" ? undefined : E.variant,
      language: E.language || undefined,
      customer_id: E.previewCustomer || undefined,
    })
  );
  if (!r) return;
  E.preview = r;
  drawFrame(stage, r.html, false);
  drawProps();
}

async function save() {
  if (E.mode === "code" && E.codeChanged) return toast("Apply your code changes first", true);
  const saved = await attempt(() =>
    api("PUT", "/v1/studio/emails/" + encodeURIComponent(E.key), { design: E.design, expected_revision: E.revision })
  );
  if (!saved) return;
  E.email = saved;
  E.design = saved.design;
  E.revision = saved.revision;
  E.dirty = false;
  toast("Saved");
  drawHead();
  drawProps();
}

// ---- The properties panel ----

function drawProps() {
  const p = $("#props");
  if (!p) return;
  if (E.mode === "preview") return p.replaceChildren(...kids(...previewPanel()));
  if (!E.selected) return p.replaceChildren(...kids(...emailPanel()));
  if (E.selected.kind === "section") {
    const f = findSection(E.selected.id);
    return f ? p.replaceChildren(...kids(...sectionPanel(f))) : select(null);
  }
  const f = findBlock(E.selected.id);
  return f ? p.replaceChildren(...kids(...blockPanel(f))) : select(null);
}

function input(obj, name, kind, opts = {}) {
  const set = (v) => {
    if (v === "" || v === undefined || (kind === "number" && Number.isNaN(v))) delete obj[name];
    else obj[name] = v;
    E.dirty = true;
    drawHead();
    clearTimeout(changed.timer);
    changed.timer = setTimeout(refresh, 400);
  };
  const value = obj[name] === undefined ? "" : obj[name];
  switch (kind) {
    case "rich":
    case "code": {
      const t = h("textarea", { class: kind === "code" ? "code" : "", value });
      t.addEventListener("input", () => set(t.value));
      return h("div", {}, t, kind === "rich" ? insertField(t, set) : null);
    }
    case "number": {
      const i = h("input", { type: "number", value, min: opts.min, max: opts.max });
      i.addEventListener("input", () => set(i.value === "" ? "" : Number(i.value)));
      return i;
    }
    case "flag": {
      const i = h("input", { type: "checkbox", checked: !!value });
      i.addEventListener("change", () => set(i.checked || ""));
      return i;
    }
    case "color": {
      const text = h("input", { value, placeholder: "#000000" });
      const pick = h("input", { type: "color", value: /^#[0-9a-f]{6}$/i.test(value) ? value : "#000000" });
      text.addEventListener("input", () => set(text.value));
      pick.addEventListener("input", () => ((text.value = pick.value), set(pick.value)));
      return h("div", { class: "row" }, pick, text);
    }
    case "choice": {
      const s = h("select", {}, h("option", { value: "" }, "Default"), (opts.choices || []).map((c) => h("option", { value: c, selected: c === value }, c)));
      s.addEventListener("change", () => set(s.value));
      return s;
    }
    case "image": {
      const i = h("input", { value, placeholder: "https://" });
      i.addEventListener("input", () => set(i.value));
      return h("div", { class: "row" }, i, h("button", { type: "button", onclick: () => pickImage((url) => ((i.value = url), set(url))) }, "Library"));
    }
    case "field": {
      const listId = "fields-" + name;
      const i = h("input", { value, list: listId, class: "code" });
      i.addEventListener("input", () => set(i.value));
      return h("div", {}, i, h("datalist", { id: listId }, allFields().map((f) => h("option", { value: f }))));
    }
    default: {
      const i = h("input", { value, class: kind === "url" ? "code" : "" });
      i.addEventListener("input", () => set(i.value));
      return h("div", {}, i, kind === "line" ? insertField(i, set) : null);
    }
  }
}

function allFields() {
  const f = S.fields || {};
  return [...(f.customer || []), ...Object.values(f.events || {}).flat(), ...(f.journey || []), ...(f.links || [])].filter((v, i, a) => a.indexOf(v) === i);
}

// Puts `{{ customer.first_name | default: "" }}` where the cursor is.
function insertField(el, set) {
  const choose = h("select", { style: "width:auto;font-size:12px;margin-top:4px" },
    h("option", { value: "" }, "Insert personal data"),
    allFields().map((f) => h("option", { value: f }, f)));
  choose.addEventListener("change", () => {
    if (!choose.value) return;
    const link = choose.value.endsWith("_url");
    const tag = link ? "{{ " + choose.value + " }}" : "{{ " + choose.value + ' | default: "" }}';
    const at = el.selectionStart === undefined || el.selectionStart === null ? el.value.length : el.selectionStart;
    el.value = el.value.slice(0, at) + tag + el.value.slice(el.selectionEnd || at);
    set(el.value);
    choose.value = "";
  });
  return choose;
}

function props(obj, list) {
  return list.map((p) => {
    if (p.is === "items") return itemsEditor(obj, p);
    if (p.is === "condition") return conditionEditor(obj, p.name, p.label);
    if (p.is === "cases") return casesEditor(obj);
    if (p.is === "blocks") return h("p", { class: "note" }, p.label + ": select the blocks in the email to edit them, or add one here. ",
      h("button", { class: "small", onclick: () => addInside(obj, p.name) }, "Add a paragraph"));
    return field(p.label, input(obj, p.name, p.is, p));
  });
}

function addInside(obj, name) {
  const b = newBlock("text");
  (obj[name] = obj[name] || []).push(b);
  select("block", b.id);
  changed();
}

function itemsEditor(obj, p) {
  const items = (obj[p.name] = obj[p.name] || []);
  return h("div", { class: "items" },
    h("h3", {}, p.label),
    items.map((it, i) =>
      h("div", { class: "item" },
        props(it, p.props),
        h("button", { class: "small danger", onclick: () => (items.splice(i, 1), changed()) }, "Remove"))),
    h("button", { class: "small", onclick: () => (items.push({}), changed()) }, "Add"));
}

const OPS = [
  ["equals", "is"], ["not_equals", "is not"], ["contains", "contains"], ["not_contains", "does not contain"],
  ["greater", "is more than"], ["less", "is less than"], ["exists", "is known"], ["missing", "is not known"],
  ["in_audience", "is in audience"], ["not_in_audience", "is not in audience"],
];

function conditionEditor(obj, name, label) {
  const c = obj[name];
  const wrap = h("div", {}, h("h3", {}, label || "Show only if"));
  if (!c) {
    wrap.append(h("button", { class: "small", onclick: () => ((obj[name] = { match: "all", rules: [{ field: "customer.", op: "equals", value: "" }] }), changed()) }, "Add a condition"));
    return wrap;
  }
  const audiences = (S.fields && S.fields.audiences) || [];
  const match = h("select", {}, h("option", { value: "all", selected: c.match !== "any" }, "All of these"), h("option", { value: "any", selected: c.match === "any" }, "Any of these"));
  match.addEventListener("change", () => ((c.match = match.value), changed()));
  wrap.append(match);
  c.rules.forEach((r, i) => {
    const audience = r.op === "in_audience" || r.op === "not_in_audience";
    const f = h("input", { value: r.field || "", list: "rule-fields", class: "code", disabled: audience });
    f.addEventListener("change", () => ((r.field = f.value), changed()));
    const op = h("select", {}, OPS.map(([v, l]) => h("option", { value: v, selected: v === r.op }, l)));
    op.addEventListener("change", () => {
      r.op = op.value;
      if (r.op === "in_audience" || r.op === "not_in_audience") delete r.field;
      if (r.op === "exists" || r.op === "missing") delete r.value;
      changed();
    });
    const value = audience
      ? h("select", {}, audiences.map((a) => h("option", { value: a.id, selected: a.id === r.value }, a.name)))
      : h("input", { value: r.value === undefined ? "" : r.value, disabled: r.op === "exists" || r.op === "missing" });
    value.addEventListener("change", () => {
      const v = value.value;
      r.value = (r.op === "greater" || r.op === "less") && v !== "" && !Number.isNaN(Number(v)) ? Number(v) : v;
      changed();
    });
    wrap.append(h("div", { class: "rule" }, f, op, value,
      h("button", { class: "small", title: "Remove", onclick: () => { c.rules.splice(i, 1); if (!c.rules.length) delete obj[name]; changed(); } }, "x")));
  });
  wrap.append(
    h("datalist", { id: "rule-fields" }, allFields().map((f) => h("option", { value: f }))),
    h("div", { class: "row" },
      h("button", { class: "small", onclick: () => (c.rules.push({ field: "customer.", op: "equals", value: "" }), changed()) }, "Add a rule"),
      h("button", { class: "small danger", onclick: () => (delete obj[name], changed()) }, "Remove the condition"))
  );
  return wrap;
}

function casesEditor(b) {
  const cases = (b.cases = b.cases || []);
  return h("div", {},
    cases.map((c, i) =>
      h("div", { class: "card" },
        h("strong", {}, "Case " + (i + 1)),
        conditionEditor(c, "visible_if", "Shown if"),
        h("div", { class: "row" },
          h("button", { class: "small", onclick: () => addInside(c, "blocks") }, "Add a paragraph"),
          h("button", { class: "small danger", onclick: () => (cases.splice(i, 1), changed()) }, "Remove the case")))),
    h("button", { class: "small", onclick: () => (cases.push({ visible_if: { match: "all", rules: [{ field: "customer.", op: "equals", value: "" }] }, blocks: [] }), changed()) }, "Add a case"));
}

function common() {
  return S.schema.common.filter((p) => p.name !== "visible_if");
}

function blockPanel(f) {
  const b = f.block;
  const sc = blockSchema(b.type);
  const move = (by) => {
    const to = f.index + by;
    if (to < 0 || to >= f.list.length) return;
    f.list.splice(f.index, 1);
    f.list.splice(to, 0, b);
    changed();
  };
  const copy = () => {
    const c = clone(b);
    const renumber = (x) => {
      x.id = uid();
      (x.cases || []).forEach((k) => (k.blocks || []).forEach(renumber));
      (x.otherwise || []).forEach(renumber);
      (x.blocks || []).forEach(renumber);
    };
    renumber(c);
    f.list.splice(f.index + 1, 0, c);
    select("block", c.id);
    changed();
  };
  return [
    h("div", { class: "path" }, h("a", { href: "#", onclick: (ev) => (ev.preventDefault(), select(null)) }, "Email"), " / ", sc ? sc.label : b.type, " ", h("span", { class: "code" }, b.id)),
    h("div", { class: "actions" },
      h("button", { class: "small", onclick: () => move(-1) }, "Up"),
      h("button", { class: "small", onclick: () => move(1) }, "Down"),
      h("button", { class: "small", onclick: copy }, "Duplicate"),
      h("button", { class: "small danger", onclick: () => { f.list.splice(f.index, 1); select(null); changed(); } }, "Delete")),
    findingsFor(b.id),
    sc ? props(b, sc.props) : h("p", { class: "note" }, "Unknown block"),
    h("h3", {}, "Layout"),
    props(b, common()),
    conditionEditor(b, "visible_if"),
  ];
}

function sectionPanel(f) {
  const s = f.section;
  const list = E.design.sections;
  const move = (by) => {
    const to = f.index + by;
    if (to < 0 || to >= list.length) return;
    list.splice(f.index, 1);
    list.splice(to, 0, s);
    changed();
  };
  const columns = (n) => {
    const now = s.columns.length;
    if (n < now && s.columns.slice(n).some((c) => c.blocks.length) && !confirm("Move the blocks of the removed columns into the last one?")) return;
    if (n > now) for (let i = now; i < n; i++) s.columns.push({ blocks: [] });
    else {
      const moved = s.columns.splice(n).flatMap((c) => c.blocks);
      s.columns[n - 1].blocks.push(...moved);
    }
    s.columns.forEach((c) => delete c.width);
    changed();
  };
  const component = s.component ? E.components.find((c) => c.key === s.component) : null;
  const out = [
    h("div", { class: "path" }, h("a", { href: "#", onclick: (ev) => (ev.preventDefault(), select(null)) }, "Email"), " / Section ", h("span", { class: "code" }, s.id)),
    s.locked ? h("p", { class: "note" }, "Locked: only someone who may approve emails can change it.") : null,
    h("div", { class: "actions" },
      h("button", { class: "small", onclick: () => move(-1) }, "Up"),
      h("button", { class: "small", onclick: () => move(1) }, "Down"),
      h("button", { class: "small", onclick: () => { const c = clone(s); c.id = uid(); walkSection(c); list.splice(f.index + 1, 0, c); select("section", c.id); changed(); } }, "Duplicate"),
      h("button", { class: "small danger", onclick: () => { list.splice(f.index, 1); select(null); changed(); } }, "Delete"),
      s.component ? null : h("button", { class: "small", onclick: () => saveAsComponent(s) }, "Save as component")),
    findingsFor(s.id),
    field("Name, for people editing", input(s, "name", "line")),
  ];
  if (s.component) {
    out.push(
      h("p", {}, "Component: ", h("strong", {}, component ? component.name : s.component)),
      field("Version", (() => {
        const sel = h("select", {}, h("option", { value: "" }, "Always the newest when published"),
          component ? Array.from({ length: component.version }, (_, i) => h("option", { value: i + 1, selected: s.version === i + 1 }, "Version " + (i + 1))) : null);
        sel.addEventListener("change", () => { if (sel.value) s.version = Number(sel.value); else delete s.version; changed(); });
        return sel;
      })()),
      component && component.fields.length ? h("h3", {}, "Fields") : null,
      component ? component.fields.map((fd) => field(fd.label || fd.name, input((s.fields = s.fields || {}), fd.name, "line"), fd.default ? "Default: " + fd.default : null)) : null
    );
  } else {
    out.push(
      field("Columns", h("div", { class: "row" }, [1, 2, 3, 4].map((n) => h("button", { class: "small" + (s.columns.length === n ? " primary" : ""), onclick: () => columns(n) }, String(n))))),
      s.columns.length > 1
        ? h("div", {}, h("h3", {}, "Column widths, percent"), h("div", { class: "row" }, s.columns.map((c) => input(c, "width", "number", { min: 5, max: 95 }))))
        : null,
      field("Keep columns side by side on phones", input(s, "keep_columns", "flag"))
    );
  }
  out.push(
    h("h3", {}, "Look"),
    field("Background", input(s, "background", "color")),
    field("Background image", input(s, "background_image", "image")),
    field("Space above and below", input(s, "padding_y", "number", { min: 0, max: 200 })),
    field("Space at the sides", input(s, "padding_x", "number", { min: 0, max: 200 })),
    field("Show on", input(s, "show_on", "choice", { choices: ["all", "desktop", "mobile"] })),
    field("Locked", input(s, "locked", "flag"), "Approvers only"),
    conditionEditor(s, "visible_if")
  );
  return out;
}

function walkSection(s) {
  const renumber = (x) => {
    x.id = uid();
    (x.cases || []).forEach((k) => (k.blocks || []).forEach(renumber));
    (x.otherwise || []).forEach(renumber);
    (x.blocks || []).forEach(renumber);
  };
  for (const c of s.columns || []) c.blocks.forEach(renumber);
}

async function saveAsComponent(s) {
  const name = prompt("Name of the component");
  if (!name) return;
  const key = prompt("Key, letters, digits and dashes", name.toLowerCase().replace(/[^a-z0-9]+/g, "-").replace(/^-|-$/g, ""));
  if (!key) return;
  const section = clone(s);
  delete section.id;
  const saved = await attempt(
    () => api("PUT", "/v1/studio/components/" + encodeURIComponent(key), { name, brand: E.design.brand, fields: [], section }),
    "Saved as a component"
  );
  if (!saved) return;
  E.components = await api("GET", "/v1/studio/components");
  const at = E.design.sections.indexOf(s);
  E.design.sections[at] = { id: s.id, component: key };
  drawPalette();
  changed();
}

function findingsFor(id) {
  const list = E.findings.filter((x) => x.block === id);
  return list.length ? h("div", {}, list.map((x) => h("div", { class: "finding " + x.severity }, x.message))) : null;
}

function emailPanel() {
  const d = E.design;
  const brand = h("select", {}, h("option", { value: "" }, "No brand"), E.brands.map((b) => h("option", { value: b.key, selected: b.key === d.brand }, b.name || b.key)));
  brand.addEventListener("change", () => { if (brand.value) d.brand = brand.value; else delete d.brand; changed(); });
  const purpose = h("select", {}, ["marketing", "transactional"].map((p) => h("option", { value: p, selected: (d.purpose || "marketing") === p }, p)));
  purpose.addEventListener("change", () => ((d.purpose = purpose.value), changed()));
  const sample = h("textarea", { class: "code" });
  sample.value = JSON.stringify(d.sample || {}, null, 2);
  sample.addEventListener("change", () => {
    try {
      d.sample = JSON.parse(sample.value || "{}");
      changed();
    } catch {
      toast("The sample data is not valid JSON", true);
    }
  });
  const errors = E.findings.filter((f) => f.severity === "error").length;
  return [
    h("h3", {}, "Email"),
    field("Subject", input(d, "subject", "line")),
    field("Preheader, shown after the subject", input(d, "preheader", "line")),
    field("From", input(d, "from", "line"), "Name <address>. Empty uses the brand's, then the provider's."),
    field("Brand", brand),
    field("Purpose", purpose, "Marketing needs an unsubscribe link and an address."),
    field("Language of this text", input(d, "language", "line")),
    h("h3", {}, "Checks"),
    h("p", { class: "note" }, E.findings.length === 0 ? "Nothing to fix." : errors + " to fix before publishing, " + (E.findings.length - errors) + " to consider.",
      E.size ? " " + Math.round(E.size / 1024) + " KB of HTML." : ""),
    E.findings.map((f) =>
      h("div", { class: "finding " + f.severity, onclick: () => f.block && select(findBlock(f.block) ? "block" : "section", f.block) }, f.message)),
    h("h3", {}, "A/B test"),
    experimentEditor(d),
    h("h3", {}, "Translations"),
    h("p", { class: "note" }, Object.keys(d.translations || {}).length ? "Languages: " + Object.keys(d.translations).join(", ") : "None yet."),
    h("button", { class: "small", onclick: translations }, "Edit translations"),
    h("h3", {}, "Your own CSS"),
    input(d, "css", "code"),
    h("h3", {}, "Sample data for previews"),
    sample,
  ];
}

function experimentEditor(d) {
  if (!d.experiment) {
    return h("button", { class: "small", onclick: () => { d.experiment = { weight: 50, metric: "clicked", variants: [{ name: "B", weight: 50, subject: d.subject }] }; changed(); } }, "Test a variant");
  }
  const x = d.experiment;
  const metric = h("select", {}, [["opened", "Opens"], ["clicked", "Clicks"], ["converted", "Conversions"]].map(([v, l]) => h("option", { value: v, selected: (x.metric || "clicked") === v }, l)));
  metric.addEventListener("change", () => ((x.metric = metric.value), changed()));
  return h("div", {},
    field("Share of A, the email as designed", input(x, "weight", "number", { min: 0, max: 100 })),
    field("Decided by", metric),
    modeEditor(x),
    field("Confidence", input(x, "confidence", "number", { min: 0.5, max: 0.999 }), "For example 0.95"),
    field("People needed in each variant", input(x, "min_people", "number", { min: 50 })),
    x.variants.map((v, i) =>
      h("div", { class: "card" },
        h("div", { class: "split" }, field("Variant", input(v, "name", "line")), field("Share", input(v, "weight", "number", { min: 0, max: 100 }))),
        field("Subject", input(v, "subject", "line")),
        field("Preheader", input(v, "preheader", "line")),
        field("From", input(v, "from", "line")),
        h("div", { class: "row" },
          v.sections
            ? h("button", { class: "small", onclick: () => (delete v.sections, changed()) }, "Use A's content")
            : h("button", { class: "small", onclick: () => { v.sections = clone(d.sections); changed(); toast("Edit this variant's content in Code view"); } }, "Different content"),
          h("button", { class: "small danger", onclick: () => { x.variants.splice(i, 1); if (!x.variants.length) delete d.experiment; changed(); } }, "Remove")))),
    h("div", { class: "row" },
      h("button", { class: "small", onclick: () => { x.variants.push({ name: String.fromCharCode(66 + x.variants.length), weight: 50 }); changed(); } }, "Add a variant"),
      h("button", { class: "small", onclick: () => experimentReport() }, "Results")));
}

// Fixed weights, or shift people to the variant doing best.
function modeEditor(x) {
  const mode = h("select", {}, h("option", { value: "fixed", selected: (x.mode || "fixed") === "fixed" }, "Fixed: keep these shares"),
    h("option", { value: "adaptive", selected: x.mode === "adaptive" }, "Adaptive: send more people the variant doing best"));
  mode.addEventListener("change", () => {
    if (mode.value === "fixed") { delete x.mode; delete x.explore_percent; } else x.mode = "adaptive";
    changed();
  });
  return h("div", {},
    field("How people are split", mode, x.mode === "adaptive" ? "Starts with the shares below. Once every variant has 30 people with 12 hours to read, the variant most likely to be best gets more. By opens or clicks only: conversions come too late to steer by." : null),
    x.mode === "adaptive" ? field("Kept spread evenly over all variants (%)", input(x, "explore_percent", "number", { min: 0, max: 100 }), "So a variant that started badly can recover. 20 by default.") : null);
}

async function experimentReport() {
  const r = await attempt(() => api("GET", "/v1/analytics/experiment?template=" + encodeURIComponent(E.key)));
  if (!r) return;
  const pct = (v) => (v === null || v === undefined ? "" : (v * 100).toFixed(1) + "%");
  const dialog = h("dialog", {},
    h("h1", {}, "Results for version " + r.version),
    h("p", {}, r.winner ? "Winner: variant " + r.winner + ", " + r.reason + "." : r.reason + "."),
    r.adaptive ? h("p", { class: "note" }, (r.adaptive.phase === "adaptive" ? "New people now go: " + r.adaptive.arms.map((a) => a.variant + " " + pct(a.share)).join(", ") + ". " : "Still warming up: the shares hold until every variant has 30 people. ") + r.note) : null,
    h("table", { class: "list" },
      h("tr", {}, ["Variant", "People", "Opened", "Clicked", "Converted", "Unsubscribed"].map((t) => h("th", {}, t))),
      r.variants.map((v) => h("tr", {}, h("td", {}, v.variant), h("td", {}, v.people), h("td", {}, pct(v.open_rate)), h("td", {}, pct(v.click_rate)), h("td", {}, pct(v.conversion_rate)), h("td", {}, pct(v.unsubscribe_rate))))),
    h("div", { class: "row", style: "margin-top:12px" },
      h("span", { class: "grow" }),
      r.winner ? h("button", { class: "primary", onclick: async () => { const e = await attempt(() => api("POST", "/v1/studio/emails/" + encodeURIComponent(E.key) + "/keep-variant", { variant: r.winner }), "The winner is now the email"); if (e) { dialog.close(); route(); } } }, "Keep variant " + r.winner) : null,
      h("button", { onclick: () => dialog.close() }, "Close")));
  dialog.addEventListener("close", () => dialog.remove());
  document.body.append(dialog);
  dialog.showModal();
}

async function translations() {
  if (E.dirty) await save();
  const t = await attempt(() => api("GET", "/v1/studio/emails/" + encodeURIComponent(E.key) + "/translation"));
  if (!t) return;
  const d = E.design;
  const lang = h("select", {}, Object.keys(d.translations || {}).map((l) => h("option", { value: l }, l)));
  const body = h("div");
  const draw = () => {
    const l = lang.value;
    if (!l) return body.replaceChildren(...kids(h("p", { class: "note" }, "Add a language to start.")));
    const map = (d.translations[l] = d.translations[l] || {});
    body.replaceChildren(...kids(
      h("table", { class: "list" },
        h("tr", {}, h("th", {}, "Original"), h("th", {}, l)),
        Object.entries(t.texts).map(([k, original]) => {
          const area = h("textarea", { value: map[k] || "", style: "min-height:40px" });
          area.addEventListener("input", () => { if (area.value) map[k] = area.value; else delete map[k]; E.dirty = true; });
          return h("tr", {}, h("td", {}, h("div", { class: "note code" }, k), original), h("td", {}, area));
        }))));
  };
  lang.addEventListener("change", draw);
  const add = () => {
    const l = prompt("Language code, such as de or pt-BR");
    if (!l) return;
    d.translations = d.translations || {};
    d.translations[l] = d.translations[l] || {};
    lang.append(h("option", { value: l }, l));
    lang.value = l;
    draw();
  };
  const dialog = h("dialog", { style: "max-width:1000px" },
    h("div", { class: "bar" }, h("h1", { class: "grow" }, "Translations"), lang, h("button", { onclick: add }, "Add a language")),
    h("p", { class: "note" }, "Customers get the language of their profile's language, locale or preferred_language, else the main text. Leave a box empty to keep the original."),
    body,
    h("div", { class: "row", style: "margin-top:12px" }, h("span", { class: "grow" }), h("button", { class: "primary", onclick: () => dialog.close() }, "Done")));
  dialog.addEventListener("close", () => { dialog.remove(); drawHead(); changed(); });
  document.body.append(dialog);
  dialog.showModal();
  draw();
}

function previewPanel() {
  const who = h("input", { value: E.previewCustomer || "", placeholder: "Customer id, or empty for sample data", class: "code" });
  const r = E.preview || {};
  const to = h("input", { placeholder: "you@yourcompany.example" });
  const device = (v, label) => h("button", { class: "small" + (E.device === v ? " primary" : ""), onclick: () => { E.device = v; refresh(); } }, label);
  return [
    h("h3", {}, "Preview as"),
    field("Customer", h("div", { class: "row" }, who, h("button", { onclick: () => { E.previewCustomer = who.value.trim(); refresh(); } }, "Show"))),
    h("div", { class: "row" }, device("desktop", "Desktop"), device("phone", "Phone"),
      h("button", { class: "small" + (E.dark ? " primary" : ""), onclick: () => { E.dark = !E.dark; refresh(); } }, "Dark mode")),
    h("h3", {}, "Inbox"),
    h("div", { class: "card" }, h("div", { class: "note" }, r.from || "From the brand or provider"), h("strong", {}, r.subject || ""), h("div", { class: "note" }, r.preheader || "")),
    h("h3", {}, "Plain text"),
    h("pre", { class: "card code", style: "white-space:pre-wrap;max-height:300px;overflow:auto" }, r.text || ""),
    h("h3", {}, "Send a test"),
    h("p", { class: "note" }, "Only to addresses allowed in Settings. Uses the saved email."),
    h("div", { class: "row" }, to, h("button", {
      onclick: () => attempt(() => api("POST", "/v1/studio/emails/" + encodeURIComponent(E.key) + "/test", {
        to: to.value.split(/[,\s]+/).filter(Boolean),
        variant: E.variant === "A" ? undefined : E.variant,
        language: E.language || undefined,
        customer_id: E.previewCustomer || undefined,
      }), "Test sent"),
    }, "Send")),
    h("h3", {}, "Links"),
    h("button", { class: "small", onclick: checkLinks }, "Check every link"),
    h("div", { id: "links" }),
  ];
}

async function checkLinks() {
  const r = await attempt(() => api("POST", "/v1/studio/emails/" + encodeURIComponent(E.key) + "/check-links", {}));
  if (r) $("#links").replaceChildren(...kids(r.findings.length ? r.findings.map((f) => h("div", { class: "finding " + f.severity }, f.message)) : h("p", { class: "note" }, "Every link answered.")));
}

async function lifecycle() {
  if (E.dirty) {
    await save();
    if (E.dirty) return;
  }
  const e = (E.email = await api("GET", "/v1/studio/emails/" + encodeURIComponent(E.key)));
  const check = await attempt(() => api("POST", "/v1/studio/emails/" + encodeURIComponent(E.key) + "/check", {}));
  const versions = await api("GET", "/v1/studio/emails/" + encodeURIComponent(E.key) + "/versions").catch(() => []);
  const act = (action, label, body, cls) =>
    h("button", {
      class: cls || "",
      onclick: async () => {
        const out = await attempt(() => api("POST", "/v1/studio/emails/" + encodeURIComponent(E.key) + "/" + action, body ? body() : {}), label + ": done");
        if (out) {
          dialog.close();
          route();
        }
      },
    }, label);
  const note = h("input", { placeholder: "What to change, or a note for the record" });
  const dialog = h("dialog", {},
    h("h1", {}, "Review and publish"),
    h("p", {}, "State: ", h("span", { class: "tag " + e.state }, e.state.replace("_", " ")),
      e.submitted_by ? " Asked by " + e.submitted_by + "." : "", e.reviewed_by ? " Reviewed by " + e.reviewed_by + "." : ""),
    e.review_note ? h("p", { class: "card" }, e.review_note) : null,
    check && !check.publishable ? h("div", {}, h("h3", {}, "To fix first"), check.errors.map((i) => h("div", { class: "finding error" }, (i.node ? i.node + ": " : "") + i.message))) : null,
    check && check.publishable && check.warnings.length ? h("div", {}, h("h3", {}, "Worth a look"), check.warnings.map((f) => h("div", { class: "finding warning" }, f.message))) : null,
    field("Note", note),
    h("div", { class: "actions" },
      e.state === "draft" ? act("submit", "Ask for approval") : null,
      e.state === "in_review" ? act("approve", "Approve", () => ({ note: note.value || undefined }), "primary") : null,
      e.state === "in_review" || e.state === "approved" ? act("reject", "Send back", () => ({ note: note.value }), "danger") : null,
      act("publish", "Publish a new version", null, "primary"),
      e.archived_at ? act("unarchive", "Restore from the archive") : act("archive", "Archive", null, "danger")),
    h("p", { class: "note" }, "Publishing saves a new version. Journeys already live keep the version they were published with."),
    versions.length ? h("h3", {}, "Versions") : null,
    versions.length
      ? h("table", { class: "list" },
          versions.map((v) => h("tr", {},
            h("td", {}, "Version " + v.version), h("td", {}, when(v.created_at)), h("td", {}, v.created_by),
            h("td", {}, h("button", { class: "small", onclick: async () => { const r = await attempt(() => api("POST", "/v1/studio/emails/" + encodeURIComponent(E.key) + "/restore", { version: v.version }), "Restored as the working copy"); if (r) { dialog.close(); route(); } } }, "Edit from this")))))
      : null,
    h("div", { class: "row", style: "margin-top:12px" }, h("span", { class: "grow" }), h("button", { onclick: () => dialog.close() }, "Close")));
  dialog.addEventListener("close", () => dialog.remove());
  document.body.append(dialog);
  dialog.showModal();
}

// ---- Image library ----

async function pickImage(done) {
  const list = h("div", { class: "thumbs" });
  const load = async () => {
    const assets = await api("GET", "/v1/studio/assets");
    list.replaceChildren(...kids(
      assets.length ? assets.map((a) => h("figure", {},
        a.url ? h("img", { src: a.url, alt: a.name }) : null,
        h("figcaption", {}, a.name),
        a.url ? h("button", { class: "small primary", onclick: () => { done(a.url); dialog.close(); } }, "Use") : h("span", { class: "note" }, "Needs a public address"))) : h("p", { class: "note" }, "No images yet.")));
  };
  const file = h("input", { type: "file", accept: "image/png,image/jpeg,image/gif,image/webp" });
  file.addEventListener("change", async () => {
    const f = file.files[0];
    if (!f) return;
    const a = await attempt(() => api("POST", "/v1/studio/assets?name=" + encodeURIComponent(f.name), f, true), "Uploaded");
    if (a) await load();
  });
  const dialog = h("dialog", {}, h("h1", {}, "Images"), field("Upload, at most 5 MB", file), list,
    h("div", { class: "row", style: "margin-top:12px" }, h("span", { class: "grow" }), h("button", { onclick: () => dialog.close() }, "Close")));
  dialog.addEventListener("close", () => dialog.remove());
  document.body.append(dialog);
  dialog.showModal();
  await load();
}

async function mediaPage() {
  const list = h("div", { class: "thumbs" });
  const load = async () => {
    const assets = await api("GET", "/v1/studio/assets");
    list.replaceChildren(...kids(
      assets.length ? assets.map((a) => h("figure", {},
        a.url ? h("img", { src: a.url, alt: a.name }) : null,
        h("figcaption", {}, a.name, h("div", { class: "note" }, Math.round(a.size / 1024) + " KB")),
        h("div", { class: "row" },
          a.url ? h("button", { class: "small", onclick: () => navigator.clipboard.writeText(a.url).then(() => toast("Address copied")) }, "Copy address") : null,
          h("button", {
            class: "small danger",
            onclick: async () => {
              try {
                await api("DELETE", "/v1/studio/assets/" + a.id);
              } catch (e) {
                if (e.status !== 409 || !confirm(problem(e) + ". Delete anyway? Emails already sent would show a gap.")) return toast(problem(e), true);
                if (!(await attempt(() => api("DELETE", "/v1/studio/assets/" + a.id + "?force=true")))) return;
              }
              toast("Deleted");
              load();
            },
          }, "Delete")))) : h("p", { class: "note" }, "No images yet.")));
  };
  const file = h("input", { type: "file", accept: "image/png,image/jpeg,image/gif,image/webp", multiple: true });
  file.addEventListener("change", async () => {
    for (const f of file.files) await attempt(() => api("POST", "/v1/studio/assets?name=" + encodeURIComponent(f.name), f, true));
    file.value = "";
    toast("Uploaded");
    load();
  });
  main().replaceChildren(...kids(h("h1", {}, "Images"),
    h("p", { class: "note" }, "PNG, JPEG, GIF or WebP up to 5 MB, served from this server's public address."),
    field("Upload", file), list));
  await load();
}

// ---- Brands ----

const BRAND_FIELDS = [
  ["name", "Name", "line"], ["logo", "Logo", "image"], ["site", "Website", "url"], ["from", "From, Name <address>", "line"],
  ["address", "Postal address", "line"], ["primary", "Main colour", "color"], ["secondary", "Second colour", "color"],
  ["text", "Text", "color"], ["muted", "Quiet text", "color"], ["background", "Around the email", "color"], ["surface", "Behind the content", "color"],
  ["font", "Font", "line"], ["heading_font", "Heading font", "line"], ["button_text", "Button text", "color"],
  ["button_radius", "Button corners", "number"], ["width", "Width in pixels", "number"],
];

async function brandsPage() {
  const [brands, components] = await Promise.all([api("GET", "/v1/studio/brands"), api("GET", "/v1/studio/components")]);
  const edit = (b) => {
    const brand = clone(b || S.schema.brand);
    const key = h("input", { value: b ? b.key : "", disabled: !!b, class: "code" });
    const pick = (name) => {
      const s = h("select", {}, h("option", { value: "" }, "None"), components.map((c) => h("option", { value: c.key, selected: brand[name] === c.key }, c.name)));
      s.addEventListener("change", () => { if (s.value) brand[name] = s.value; else delete brand[name]; });
      return s;
    };
    const dark = brand.dark || {};
    const darkOn = h("input", { type: "checkbox", checked: !!brand.dark });
    const box = h("div", { class: "card" },
      h("h2", {}, b ? "Brand " + b.key : "New brand"),
      field("Key", key),
      h("div", { class: "split" }, BRAND_FIELDS.map(([n, l, k]) => field(l, plain(brand, n, k)))),
      h("div", { class: "split" }, field("Header every new email starts with", pick("header")), field("Footer every new email ends with", pick("footer"))),
      field("Dark mode colours", h("label", { class: "row" }, darkOn, "Set my own")),
      h("div", { class: "split" }, ["background", "surface", "text"].map((n) => field("Dark " + n, plain(dark, n, "color")))),
      field("Shared", plain(brand, "shared", "flag"), "Other brands may copy its emails and use its components"),
      h("div", { class: "row" },
        h("button", {
          class: "primary",
          onclick: async () => {
            const body = Object.assign({}, brand);
            delete body.key; delete body.updated_by; delete body.updated_at;
            if (darkOn.checked) body.dark = dark; else delete body.dark;
            const k = b ? b.key : key.value.trim();
            if (await attempt(() => api("PUT", "/v1/studio/brands/" + encodeURIComponent(k), body), "Saved")) brandsPage();
          },
        }, "Save"),
        b ? h("button", { class: "danger", onclick: async () => { if (confirm("Delete this brand?") && (await attempt(() => api("DELETE", "/v1/studio/brands/" + encodeURIComponent(b.key)), "Deleted"))) brandsPage(); } }, "Delete") : null,
        h("button", { onclick: brandsPage }, "Cancel")));
    main().replaceChildren(...kids(box));
  };
  main().replaceChildren(...kids(
    h("div", { class: "bar" }, h("h1", { class: "grow" }, "Brands"), h("button", { class: "primary", onclick: () => edit(null) }, "New brand")),
    h("p", { class: "note" }, "Changing a brand changes no published email: each keeps the brand as it was when it was published."),
    brands.length
      ? h("table", { class: "list" }, h("tr", {}, h("th", {}, "Brand"), h("th", {}, "Colours"), h("th", {}, "Shared"), h("th", {}, "Changed")),
          brands.map((b) => h("tr", {},
            h("td", {}, h("a", { href: "#", onclick: (ev) => (ev.preventDefault(), edit(b)) }, b.name || b.key), h("div", { class: "note code" }, b.key)),
            h("td", {}, [b.primary, b.secondary, b.text, b.background].map((c) => h("span", { class: "tag", style: "background:" + c + ";color:" + c, title: c }, "__"))),
            h("td", {}, b.shared ? "Yes" : "No"),
            h("td", {}, when(b.updated_at)))))
      : h("p", { class: "note" }, "No brands yet.")
  ));
}

// An input that writes straight into `obj`, for pages outside the editor.
function plain(obj, name, kind) {
  const value = obj[name] === undefined || obj[name] === null ? "" : obj[name];
  if (kind === "flag") {
    const i = h("input", { type: "checkbox", checked: !!value });
    i.addEventListener("change", () => (obj[name] = i.checked));
    return i;
  }
  if (kind === "color") {
    const text = h("input", { value });
    const pick = h("input", { type: "color", value: /^#[0-9a-f]{6}$/i.test(value) ? value : "#000000" });
    text.addEventListener("input", () => (obj[name] = text.value));
    pick.addEventListener("input", () => ((text.value = pick.value), (obj[name] = pick.value)));
    return h("div", { class: "row" }, pick, text);
  }
  const i = h("input", { value, type: kind === "number" ? "number" : "text" });
  i.addEventListener("input", () => {
    if (i.value === "") delete obj[name];
    else obj[name] = kind === "number" ? Number(i.value) : i.value;
  });
  if (kind === "image") return h("div", { class: "row" }, i, h("button", { type: "button", onclick: () => pickImage((u) => ((i.value = u), (obj[name] = u))) }, "Library"));
  return i;
}

// ---- Components ----

async function componentsPage(key) {
  if (key) return componentPage(key);
  const list = await api("GET", "/v1/studio/components");
  main().replaceChildren(...kids(
    h("h1", {}, "Components"),
    h("p", { class: "note" }, "Sections used in many emails. Make one with Save as component in the editor. Each save is a new version; emails take it when they are published again."),
    list.length
      ? h("table", { class: "list" }, h("tr", {}, h("th", {}, "Component"), h("th", {}, "Brand"), h("th", {}, "Version"), h("th", {}, "Saved")),
          list.map((c) => h("tr", {},
            h("td", {}, h("a", { href: "#/components/" + encodeURIComponent(c.key) }, c.name), h("div", { class: "note code" }, c.key)),
            h("td", {}, c.brand || "Any"), h("td", {}, c.version), h("td", {}, when(c.created_at), h("div", { class: "note" }, c.created_by)))))
      : h("p", { class: "note" }, "No components yet.")
  ));
}

async function componentPage(key) {
  const [c, versions, usage] = await Promise.all([
    api("GET", "/v1/studio/components/" + encodeURIComponent(key)),
    api("GET", "/v1/studio/components/" + encodeURIComponent(key) + "/versions"),
    api("GET", "/v1/studio/components/" + encodeURIComponent(key) + "/usage"),
  ]);
  const body = { name: c.name, brand: c.brand, fields: c.fields, section: c.section };
  const area = h("textarea", { class: "code", style: "min-height:360px" });
  area.value = JSON.stringify(body, null, 2);
  const preview = h("div", { class: "stage", style: "min-height:300px" });
  const show = async () => {
    let parsed;
    try {
      parsed = JSON.parse(area.value);
    } catch {
      return toast("Not valid JSON", true);
    }
    const fields = Object.fromEntries((parsed.fields || []).map((f) => [f.name, f.default || ""]));
    const section = Object.assign({}, parsed.section, { id: "s" });
    E = { device: "desktop", dark: false };
    const r = await attempt(() => api("POST", "/v1/studio/render", { design: { subject: "Preview", sections: [section] } }));
    E = null;
    if (r) drawFrame(preview, r.html.replace(/\[\[(\w+)\]\]/g, (_, n) => fields[n] || ""), false);
  };
  main().replaceChildren(...kids(
    h("p", {}, h("a", { href: "#/components" }, "Components")),
    h("h1", {}, c.name + ", version " + c.version),
    h("div", { class: "split" },
      h("div", {},
        h("p", { class: "note" }, "Fields are written [[name]] in the section's text and filled in by each email."),
        area,
        h("div", { class: "row", style: "margin-top:8px" },
          h("button", { onclick: show }, "Preview"),
          h("button", { class: "primary", onclick: async () => { let p; try { p = JSON.parse(area.value); } catch { return toast("Not valid JSON", true); } if (await attempt(() => api("PUT", "/v1/studio/components/" + encodeURIComponent(key), p), "Saved as a new version")) componentPage(key); } }, "Save as new version"))),
      h("div", {},
        h("h2", {}, "Used by"),
        usage.emails.length ? h("ul", {}, usage.emails.map((e) => h("li", {}, h("a", { href: "#/email/" + encodeURIComponent(e) }, e)))) : h("p", { class: "note" }, "No email uses it."),
        h("button", {
          onclick: async () => {
            const r = await attempt(() => api("POST", "/v1/studio/components/" + encodeURIComponent(key) + "/roll-out", {}));
            if (r) alert("Published again: " + (r.published.join(", ") || "none") + "\n" + Object.entries(r.skipped).map(([k, v]) => "Not " + k + ": " + v).join("\n"));
          },
        }, "Publish emails that follow the newest version"),
        h("h2", {}, "Versions"),
        h("table", { class: "list" }, versions.map((v) => h("tr", {}, h("td", {}, "Version " + v.version), h("td", {}, when(v.created_at)), h("td", {}, v.created_by)))))),
    h("h2", {}, "Preview"),
    preview
  ));
  show();
}

// ---- Products, topics, settings ----

async function productsPage() {
  const q = h("input", { placeholder: "Search" });
  const list = h("div");
  const load = async () => {
    const rows = await api("GET", "/v1/products?limit=200" + (q.value ? "&search=" + encodeURIComponent(q.value) : ""));
    list.replaceChildren(...kids(rows.length
      ? h("table", { class: "list" }, h("tr", {}, ["", "Product", "Price", "Categories", "Rank", "Available"].map((t) => h("th", {}, t))),
          rows.map((p) => h("tr", {},
            h("td", {}, p.image ? h("img", { src: p.image, alt: "", style: "width:48px;height:48px;object-fit:contain" }) : null),
            h("td", {}, p.url ? h("a", { href: p.url, target: "_blank", rel: "noopener" }, p.title) : p.title, h("div", { class: "note code" }, p.id)),
            h("td", {}, p.price === undefined ? "" : p.price + " " + (p.currency || "")),
            h("td", {}, (p.categories || []).join(", ")), h("td", {}, p.rank), h("td", {}, p.available ? "Yes" : "No"))))
      : h("p", { class: "note" }, "No products. Send them with PUT /v1/products, for example from your warehouse with the ingest key.")));
  };
  let t;
  q.addEventListener("input", () => { clearTimeout(t); t = setTimeout(load, 250); });
  main().replaceChildren(...kids(h("h1", {}, "Products"), h("p", { class: "note" }, "What product grids choose from: the customer's category first, then the email's, then the best ranked."), h("div", { class: "bar" }, q), list));
  await load();
}

async function topicsPage() {
  const topics = await api("GET", "/v1/topics?retired=true");
  const key = h("input", { class: "code", placeholder: "offers" });
  const name = h("input", { placeholder: "Offers and sales" });
  const description = h("input", { placeholder: "What people get" });
  const optIn = h("input", { type: "checkbox" });
  main().replaceChildren(...kids(
    h("h1", {}, "Topics"),
    h("p", { class: "note" }, "What customers choose on their preference page. A journey step names its topic; a customer who said no does not get it. Opt-in topics go only to those who said yes."),
    topics.length
      ? h("table", { class: "list" }, h("tr", {}, ["Topic", "Description", "Kind", ""].map((t) => h("th", {}, t))),
          topics.map((t) => h("tr", {},
            h("td", {}, t.name, h("div", { class: "note code" }, t.key)), h("td", {}, t.description),
            h("td", {}, t.retired_at ? "Retired" : t.opt_in ? "Opt in" : "Opt out"),
            h("td", {}, t.retired_at ? null : h("button", { class: "small danger", onclick: async () => { if (confirm("Retire it? Messages about it stop.") && (await attempt(() => api("DELETE", "/v1/topics/" + encodeURIComponent(t.key)), "Retired"))) topicsPage(); } }, "Retire")))))
      : h("p", { class: "note" }, "No topics yet."),
    h("div", { class: "card", style: "margin-top:16px" },
      h("h2", {}, "Add or change a topic"),
      h("div", { class: "split" }, field("Key", key), field("Name", name)),
      field("Description", description),
      field("Opt in", h("label", { class: "row" }, optIn, "Only for customers who say yes. This cannot be undone.")),
      h("button", { class: "primary", onclick: async () => { if (await attempt(() => api("PUT", "/v1/topics/" + encodeURIComponent(key.value.trim()), { name: name.value, description: description.value, opt_in: optIn.checked }), "Saved")) topicsPage(); } }, "Save"))
  ));
}

async function settingsPage() {
  const s = await api("GET", "/v1/settings");
  const approval = h("input", { type: "checkbox", checked: s.require_email_approval });
  const recipients = h("textarea", { value: (s.test_recipients || []).join("\n"), placeholder: "qa@yourcompany.example\n@yourcompany.example" });
  main().replaceChildren(...kids(
    h("h1", {}, "Settings"),
    h("div", { class: "card" },
      field("Approval", h("label", { class: "row" }, approval, "Email needs approval by a second person before it is published")),
      field("Test recipients", recipients, "One per line: an address, or @domain for a whole domain"),
      h("button", {
        class: "primary",
        onclick: () => attempt(() => api("PUT", "/v1/settings", Object.assign({}, s, {
          require_email_approval: approval.checked,
          test_recipients: recipients.value.split(/\s+/).filter(Boolean),
        })), "Saved"),
      }, "Save"))
  ));
}

// ---- Start ----

$("#out").addEventListener("click", signOut);
window.addEventListener("hashchange", route);
window.addEventListener("beforeunload", (ev) => {
  if ((E && E.dirty) || leaving()) ev.preventDefault();
});
// The other files add their pages first.
document.addEventListener("DOMContentLoaded", route);
