// PyOutreach Studio: the inbox. Conversations with customers, answers, and
// the drafts agents leave for a person to decide on.
"use strict";

// Set while the page shows; `shown` tells whether it still does.
let I = null;

const may = (...roles) => !!S.me && (S.me.role === "admin" || roles.includes(S.me.role));
const talkPath = (id, rest = "") => "/v1/conversations/" + encodeURIComponent(id) + rest;
const whoIs = (c) => c.contact_name || (c.contact ? "+" + c.contact : c.contact_user_id) || "Unknown";
const canWrite = (c) => !!c.window_until && new Date(c.window_until) > new Date();

async function inboxPage(id) {
  const me = {};
  I = me;
  const shown = () => I === me && document.contains(people);
  const q = h("input", { type: "search", placeholder: "Search names, numbers and messages", "aria-label": "Search" });
  const state = sel([["open", "Open"], ["pending", "Pending"], ["closed", "Closed"], ["", "All"]], "open", () => load());
  const whose = sel([["", "Everyone's"], ["mine", "Mine"], ["none", "Nobody's"], ["handover", "Waiting for a person"], ["unread", "Unread"]], "", () => load());
  state.setAttribute("aria-label", "Status");
  whose.setAttribute("aria-label", "Whose");
  const rows = h("div");
  const people = h("div", { class: "people" }, h("div", { class: "search" }, q, h("div", { class: "row" }, state, whose)), rows);
  const talk = h("div", { class: "talk" });
  const side = h("div", { class: "side" });
  main().className = "wide";
  main().replaceChildren(h("div", { class: "inbox" }, people, talk, side));

  const load = async () => {
    const p = new URLSearchParams();
    if (state.value) p.set("status", state.value);
    if (whose.value === "mine") p.set("assigned_to", S.me.name);
    if (whose.value === "none") p.set("assigned_to", "none");
    if (whose.value === "handover") p.set("handover", "true");
    if (whose.value === "unread") p.set("unread", "true");
    if (q.value.trim()) p.set("q", q.value.trim());
    const asked = p.toString();
    me.asked = asked;
    const list = await api("GET", "/v1/conversations?" + asked);
    if (!shown() || me.asked !== asked) return;
    rows.replaceChildren(...kids(list.length ? list.map((c) =>
      h("button", { class: "person" + (c.id === id ? " on" : ""), onclick: () => (location.hash = "#/inbox/" + c.id) },
        h("div", { class: "who" }, h("strong", { class: "grow" }, whoIs(c)), c.unread ? h("span", { class: "pill", title: "Unread" }, c.unread) : null),
        h("div", { class: "note" }, c.summary || c.intent || (c.assigned_to ? "With " + c.assigned_to : "")),
        h("div", { class: "row" }, c.handover_reason ? h("span", { class: "tag in_review" }, "Needs a person") : null, h("small", { class: "note" }, when(c.last_message_at))))
    ) : h("p", { class: "note", style: "padding:12px" }, "No conversations here.")));
  };
  let timer;
  q.addEventListener("input", () => { clearTimeout(timer); timer = setTimeout(() => attempt(load), 250); });

  await load();
  const open = id ? await conversationView(id, talk, side, shown, load) : null;
  if (!id) talk.replaceChildren(h("p", { class: "note", style: "padding:16px" }, "Choose a conversation."));

  // New messages come in while people look at it.
  const again = async () => {
    if (!shown()) return;
    if (!document.hidden) {
      try { await load(); if (open) await open(); } catch { /* the next round tries again */ }
    }
    setTimeout(again, 5000);
  };
  setTimeout(again, 5000);
}

async function conversationView(id, talk, side, shown, reload) {
  let [c, account] = await Promise.all([api("GET", talkPath(id)), api("GET", "/v1/channels/whatsapp")]);
  const thread = h("div", { class: "thread", role: "log", "aria-label": "Messages" });
  const drafts = h("div");
  const composer = h("div", { class: "composer" });
  const head = h("div", { class: "bar", style: "margin:0;padding:8px 16px;background:#fff;border-bottom:1px solid var(--line)" });
  talk.replaceChildren(head, thread, composer);
  const pictures = {};
  let last = "", older = [], more = true, writable = null;

  const file = async (m, name) => {
    const r = await fetch(talkPath(id, "/messages/" + m.id + "/file"), { headers: { Authorization: "Bearer " + S.key } });
    if (!r.ok) throw new Error(((await r.json().catch(() => null)) || {}).error || "The file could not be fetched");
    const blob = await r.blob();
    const url = URL.createObjectURL(blob);
    if (/^image\/(png|jpeg|webp)$/.test(blob.type) && !name) {
      pictures[m.id] = url;
      last = "";
      await draw();
    } else {
      const a = h("a", { href: url, download: name || m.kind });
      a.click();
      setTimeout(() => URL.revokeObjectURL(url), 10000);
    }
  };

  const bubble = (m) => {
    const data = m.content.data || m.content;
    const hasFile = ["image", "video", "audio", "document", "sticker", "media"].includes(m.kind) && (data.id || data.media_id);
    const kind = m.kind === "media" ? data.media : m.kind;
    const failed = ["failed", "unknown"].includes(m.status);
    const state = { queued: "Waiting", sending: "Sending", sent: "Sent", delivered: "Delivered", read: "Read", failed: "Not sent", unknown: "May not have arrived" }[m.status];
    return h("div", { class: "bubble " + m.direction },
      pictures[m.id] ? h("img", { src: pictures[m.id], alt: "Picture in the conversation" }) : null,
      hasFile && !pictures[m.id] ? h("button", { class: "small", onclick: () => attempt(() => file(m, ["image", "sticker"].includes(kind) ? "" : data.filename || kind)) }, ["image", "sticker"].includes(kind) ? "Show picture" : "Download " + (data.filename || kind)) : null,
      m.body || (hasFile ? "" : "(" + m.kind + ")"),
      (m.content.buttons || m.content.rows || []).map((b) => h("div", { class: "tag" }, b.title || b.value || "")),
      h("small", {}, [m.direction === "note" ? "Note by " + m.author : m.author || (m.outbox_message_id ? "Journey" : ""), when(m.created_at), state].filter(Boolean).join(" · ")),
      failed && m.error ? h("small", { class: "bad" }, m.error) : null);
  };

  const draw = async () => {
    const latest = await api("GET", talkPath(id, "/messages?limit=50"));
    if (!shown()) return;
    if (latest.length < 50 && !older.length) more = false;
    const seen = new Set(latest.map((m) => m.id));
    const all = [...latest, ...older.filter((m) => !seen.has(m.id))];
    const now = JSON.stringify([all.map((m) => [m.id, m.status]), Object.keys(pictures)]);
    if (now === last) return;
    const bottom = thread.scrollHeight - thread.scrollTop - thread.clientHeight < 60 || !last;
    last = now;
    const back = more ? h("button", { class: "small", style: "align-self:center", onclick: () => attempt(async () => {
      const page = await api("GET", talkPath(id, "/messages?limit=50&before=" + all[all.length - 1].id));
      older = [...all, ...page];
      more = page.length === 50;
      last = "x";
      await draw();
    }) }, "Earlier messages") : null;
    thread.replaceChildren(...kids(back, all.slice().reverse().map(bubble)));
    if (bottom) thread.scrollTop = thread.scrollHeight;
  };

  const change = async (body, done) => {
    const now = await attempt(() => api("PATCH", talkPath(id), body), done);
    if (now) { c = now; drawAround(); attempt(reload); }
  };

  const drawAround = () => {
    const answers = may("inbox");
    head.replaceChildren(...kids(
      h("strong", { class: "grow" }, whoIs(c)),
      c.handover_reason ? h("span", { class: "tag in_review" }, "Needs a person: " + c.handover_reason) : null,
      answers ? [
        c.assigned_to !== S.me.name ? h("button", { class: "small", onclick: () => change({ assigned_to: S.me.name }, "It is yours") }, "Take it") : null,
        c.status === "closed" ? h("button", { class: "small", onclick: () => change({ status: "open" }, "Opened") }, "Open again")
          : [c.status !== "pending" ? h("button", { class: "small", onclick: () => change({ status: "pending" }, "Pending") }, "Pending") : null,
             h("button", { class: "small", onclick: () => change({ status: "closed" }, "Closed") }, "Close")],
      ] : null));
    const team = (S.me && S.me.team) || [];
    const customer = h("input", { value: c.customer_id || "", placeholder: "Customer id", class: "code" });
    side.replaceChildren(...kids(
      h("h3", {}, "Contact"),
      h("p", {}, whoIs(c), h("br"), h("span", { class: "note" }, c.contact ? "+" + c.contact : "Number hidden by WhatsApp")),
      h("p", { class: "note" }, canWrite(c) ? "You can write freely until " + when(c.window_until) + "." : "More than a day since they last wrote: only approved templates can be sent."),
      c.marketing_stopped_at ? h("p", {}, h("span", { class: "tag bad" }, "No marketing"), " since " + when(c.marketing_stopped_at)) : null,
      c.summary ? [h("h3", {}, "Summary"), h("p", {}, c.summary)] : null,
      c.intent ? h("p", {}, h("span", { class: "tag draft" }, c.intent)) : null,
      h("h3", {}, "Customer"),
      answers ? h("div", { class: "row" }, customer, h("button", { class: "small", onclick: () => change({ customer_id: customer.value.trim() || null }, "Saved") }, "Link")) : c.customer_id || h("span", { class: "note" }, "Not linked"),
      h("h3", {}, "Assigned to"),
      answers ? sel([["", "Nobody"], ...[...new Set([...team, ...(c.assigned_to ? [c.assigned_to] : [])])].map((n) => [n, n])], c.assigned_to || "", (v) => change({ assigned_to: v || null }, "Assigned")) : c.assigned_to || h("span", { class: "note" }, "Nobody")));
    if (answers && writable !== canWrite(c)) {
      writable = canWrite(c);
      composer.replaceChildren(drafts, writer(id, c, account, async () => { await draw(); await drawDrafts(); }));
    }
  };

  const drawDrafts = async () => {
    if (!may("inbox")) return;
    const waiting = await api("GET", "/v1/proposals?status=pending&conversation_id=" + id);
    if (!shown() || drafts.dataset.for === JSON.stringify(waiting.map((p) => p.id))) return;
    drafts.dataset.for = JSON.stringify(waiting.map((p) => p.id));
    const decide = async (p, how, body) => {
      if (await attempt(() => api("POST", "/v1/proposals/" + p.id + "/" + how, body), how === "approve" ? "Sent" : "Discarded")) { await drawDrafts(); await draw(); }
    };
    drafts.replaceChildren(...waiting.map((p) => {
      const words = h("textarea", { value: p.body.content.body, "aria-label": "Draft" });
      return h("div", { class: "proposed" }, h("strong", {}, "Draft by " + p.proposed_by), p.reason ? h("span", { class: "note" }, " " + p.reason) : null, words,
        h("div", { class: "row", style: "margin-top:8px" },
          h("button", { class: "primary small", onclick: () => decide(p, "approve", { reply: Object.assign({}, p.body, { content: { type: "text", body: words.value } }) }) }, "Send this"),
          h("button", { class: "small", onclick: () => decide(p, "reject") }, "Discard")));
    }));
  };

  drawAround();
  await Promise.all([draw(), drawDrafts()]);
  const read = async () => { if (c.unread && may("inbox")) { await api("POST", talkPath(id, "/read")).catch(() => {}); c.unread = 0; } };
  await read();
  return async () => {
    const now = await api("GET", talkPath(id));
    if (!shown()) return;
    const changed = JSON.stringify(now) !== JSON.stringify(c);
    c = now;
    // Not while somebody types in one of its fields.
    if (changed && !side.contains(document.activeElement)) drawAround();
    await Promise.all([draw(), drawDrafts()]);
    await read();
  };
}

// Text, a file, buttons, a template or a note.
function writer(id, c, account, sent) {
  const box = h("div");
  const free = canWrite(c);
  let mode = free ? "text" : "template";
  const send = async (content, clear) => {
    // The same key for a repeated click or a lost answer: one message.
    const body = { content };
    const same = JSON.stringify(body);
    if (!send.key || send.same !== same) { send.key = crypto.randomUUID(); send.same = same; }
    if (await attempt(() => api("POST", talkPath(id, "/messages"), body, false, { "Idempotency-Key": send.key }), "Sending")) {
      send.key = null;
      clear();
      await sent();
    }
  };
  const once = (fn) => async (ev) => { const b = ev.currentTarget; b.disabled = true; try { await fn(); } finally { b.disabled = false; } };

  const forms = {
    text() {
      const words = h("textarea", { maxlength: "4096", placeholder: "Write an answer", "aria-label": "Answer" });
      const go = () => words.value.trim() && send({ type: "text", body: words.value }, () => (words.value = ""));
      words.addEventListener("keydown", (ev) => { if (ev.key === "Enter" && (ev.metaKey || ev.ctrlKey)) go(); });
      const advise = account.account && account.account.config.assistant
        ? h("button", { onclick: once(async () => { const a = await attempt(() => api("POST", talkPath(id, "/assist"), {})); if (a) { toast(a.proposal ? "A draft is ready" : "Summary saved"); await sent(); } }) }, "Suggest an answer") : null;
      return [words, h("div", { class: "row", style: "margin-top:8px" }, h("button", { class: "primary", onclick: once(go) }, "Send"), advise)];
    },
    file() {
      const pick = h("input", { type: "file", "aria-label": "File" });
      const caption = h("input", { placeholder: "Caption (optional)", "aria-label": "Caption" });
      return [h("div", { class: "row" }, pick, caption), h("div", { class: "row", style: "margin-top:8px" }, h("button", { class: "primary", onclick: once(async () => {
        const f = pick.files[0];
        if (!f) return toast("Choose a file", true);
        const up = await attempt(() => api("POST", "/v1/channels/whatsapp/media?filename=" + encodeURIComponent(f.name), f, true));
        if (!up) return;
        const m = Object.assign({ type: "media" }, up);
        if (caption.value.trim() && up.media !== "audio") m.caption = caption.value.trim();
        if (up.media === "document") m.filename = f.name;
        await send(m, () => { pick.value = ""; caption.value = ""; });
      }) }, "Send file"))];
    },
    buttons() {
      const words = h("textarea", { maxlength: "1024", placeholder: "Question", "aria-label": "Question" });
      const titles = [1, 2, 3].map((n) => h("input", { maxlength: "20", placeholder: "Button " + n, "aria-label": "Button " + n }));
      return [words, h("div", { class: "row", style: "margin-top:8px" }, titles), h("div", { class: "row", style: "margin-top:8px" }, h("button", { class: "primary", onclick: once(() =>
        send({ type: "buttons", body: words.value, buttons: titles.map((t) => t.value.trim()).filter(Boolean).map((title, i) => ({ id: "b" + (i + 1), title })) }, () => { words.value = ""; titles.forEach((t) => (t.value = "")); })) }, "Send"))];
    },
    template() {
      const out = h("div", {}, h("p", { class: "note" }, "Loading templates."));
      attempt(async () => {
        const all = (await api("GET", "/v1/channels/whatsapp/templates")).filter((t) => t.status === "APPROVED" && t.slots && !(t.slots.header && t.slots.header.media));
        if (!all.length) return out.replaceChildren(h("p", { class: "note" }, "No approved templates that can be sent from here."));
        const form = h("div");
        const draw = (i) => {
          const t = all[i], s = t.slots;
          const make = (label) => h("input", { placeholder: label, "aria-label": label });
          const head = s.header ? make("Header: " + s.header.text) : null;
          const body = s.body.map((n) => make("{{" + n + "}}"));
          const buttons = s.buttons.map(([n, kind]) => [n, kind, make(kind === "url" ? "End of the button's address" : "Code")]);
          form.replaceChildren(...kids(h("p", { style: "white-space:pre-wrap" }, t.body), h("div", { class: "split" }, head, body, buttons.map((b) => b[2])),
            h("div", { class: "row", style: "margin-top:8px" }, h("button", { class: "primary", onclick: once(() => {
              const m = { type: "template", name: t.name, language: t.language, body: body.map((b, n) => (s.named ? { name: s.body[n], text: b.value } : { text: b.value })) };
              if (head) m.header = { text: { text: head.value } };
              if (buttons.length) m.buttons = buttons.map(([index, kind, el]) => ({ index, kind, value: el.value }));
              return send(m, () => draw(i));
            }) }, "Send template"))));
        };
        out.replaceChildren(sel(all.map((t, i) => [i, t.name + " (" + t.language + ", " + t.category.toLowerCase() + ")"]), 0, (v) => draw(Number(v))), form);
        draw(0);
      });
      return out;
    },
    note() {
      const words = h("textarea", { placeholder: "Only your team sees this", "aria-label": "Note" });
      return [words, h("div", { class: "row", style: "margin-top:8px" }, h("button", { class: "primary", onclick: once(async () => {
        if (words.value.trim() && (await attempt(() => api("POST", talkPath(id, "/notes"), { body: words.value }), "Noted"))) { words.value = ""; await sent(); }
      }) }, "Save note"))];
    },
  };
  const names = [["text", "Text"], ["file", "File"], ["buttons", "Buttons"], ["template", "Template"], ["note", "Note"]].filter(([m]) => free || ["template", "note"].includes(m));
  const area = h("div", { style: "margin-top:8px" });
  const tabs = h("div", { class: "tabs" });
  const draw = () => {
    tabs.replaceChildren(...names.map(([m, l]) => h("button", { class: m === mode ? "on" : "", "aria-pressed": String(m === mode), onclick: () => { mode = m; draw(); } }, l)));
    area.replaceChildren(...kids(forms[mode]()));
  };
  draw();
  box.append(tabs, area);
  return box;
}

PAGES.inbox = inboxPage;
