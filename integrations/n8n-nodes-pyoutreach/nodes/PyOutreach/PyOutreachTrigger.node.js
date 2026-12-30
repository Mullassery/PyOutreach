"use strict";

const { call } = require("./call.js");

const EVENTS = [
  ["Conversation Handed to Sales", "engagement.conversation.handed_over"], ["Message Clicked", "engagement.message.clicked"],
  ["Message Delivered", "engagement.message.delivered"], ["Message Failed", "engagement.message.failed"],
  ["Message Opened", "engagement.message.opened"], ["Message Received", "engagement.conversation.received"],
  ["Message Sent", "engagement.message.sent"], ["Opted Out", "engagement.message.unsubscribed"],
];

/** Reads what happened since the last time. n8n keeps the place, so nothing is lost while either side is down. */
class PyOutreachTrigger {
  description = {
    displayName: "PyOutreach Trigger",
    name: "pyOutreachTrigger",
    icon: "file:pyoutreach.svg",
    group: ["trigger"],
    version: 1,
    polling: true,
    description: "Starts when a message was received, delivered, read, clicked or failed",
    defaults: { name: "PyOutreach Trigger" },
    inputs: [],
    outputs: ["main"],
    credentials: [{ name: "pyOutreachApi", required: true }],
    properties: [
      {
        displayName: "Events", name: "events", type: "multiOptions", required: true, default: ["engagement.conversation.received"],
        options: EVENTS.map(([name, value]) => ({ name, value })),
        description: "Only about people PyOutreach knows as customers, and who allow their data to be passed on",
      },
      {
        displayName: "Load the Conversation", name: "load", type: "boolean", default: false,
        description: "Whether to add the conversation and its last ten messages. The event alone never holds what was written.",
      },
    ],
  };

  async poll() {
    const kept = this.getWorkflowStaticData("node");
    const wanted = new Set(this.getNodeParameter("events"));
    if (this.getMode() === "manual") {
      // A look at what is there, without moving on.
      const page = await call(this, "GET", "/v1/message-outcomes", { qs: { limit: 1000 } });
      const found = page.items.filter((e) => wanted.has(e.event_type)).slice(-3);
      return found.length ? [await full(this, found)] : null;
    }
    const first = kept.cursor === undefined;
    const found = [];
    let after = kept.cursor || undefined;
    // The first time only finds the place: nobody wants three months at once.
    for (let pages = 0; pages < (first ? 1000 : 10); pages++) {
      const page = await call(this, "GET", "/v1/message-outcomes", { qs: { limit: 1000, ...(after && { after }) } });
      if (!first) found.push(...page.items.filter((e) => wanted.has(e.event_type)));
      after = page.cursor ?? after;
      if (!page.more) break;
    }
    const items = found.length ? await full(this, found) : null;
    // Only once everything was read. n8n saves it together with the run.
    kept.cursor = after ?? "";
    return items && [items];
  }
}

async function full(node, events) {
  if (!node.getNodeParameter("load")) return events.map((json) => ({ json }));
  const known = new Map();
  const out = [];
  for (const event of events) {
    const id = event.conversation_id;
    if (id && !known.has(id)) {
      const path = `/v1/conversations/${encodeURIComponent(id)}`;
      const [conversation, messages] = await Promise.all([call(node, "GET", path), call(node, "GET", `${path}/messages`, { qs: { limit: 10 } })]);
      known.set(id, { conversation, messages });
    }
    out.push({ json: { ...event, ...known.get(id) } });
  }
  return out;
}

module.exports = { PyOutreachTrigger };
