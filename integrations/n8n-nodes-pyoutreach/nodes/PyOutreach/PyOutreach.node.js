"use strict";

const { NodeOperationError } = require("n8n-workflow");
const { call } = require("./call.js");

const id = encodeURIComponent;
const show = (resource, operation) => ({ show: { resource: [resource].flat(), ...(operation && { operation: [operation].flat() }) } });
const text = (displayName, name, display, more = {}) => ({ displayName, name, type: "string", default: "", displayOptions: display, required: true, ...more });
const operations = (resource, options) => ({
  displayName: "Operation", name: "operation", type: "options", noDataExpression: true, displayOptions: show(resource),
  options: options.map(([name, value, action]) => ({ name, value, action })), default: options[0][1],
});

class PyOutreach {
  description = {
    displayName: "PyOutreach",
    name: "pyOutreach",
    icon: "file:pyoutreach.svg",
    group: ["output"],
    version: 1,
    subtitle: '={{$parameter["operation"] + ": " + $parameter["resource"]}}',
    description: "Answer conversations, start journeys and ask agents",
    defaults: { name: "PyOutreach" },
    inputs: ["main"],
    outputs: ["main"],
    credentials: [{ name: "pyOutreachApi", required: true }],
    properties: [
      {
        displayName: "Resource", name: "resource", type: "options", noDataExpression: true, default: "conversation",
        options: [
          { name: "Agent", value: "agent" }, { name: "Campaign", value: "campaign" }, { name: "Conversation", value: "conversation" },
          { name: "Event", value: "event" }, { name: "Message", value: "message" },
        ],
      },
      operations("agent", [["Ask", "ask", "Ask an agent"], ["Get Many", "getAll", "Get many agents"]]),
      operations("campaign", [["Get", "get", "Get a campaign with its results"], ["Get Many", "getAll", "Get many campaigns"]]),
      operations("conversation", [
        ["Get", "get", "Get a conversation"], ["Get Many", "getAll", "Get many conversations"],
        ["Hand Over", "handOver", "Hand a conversation to a person"], ["Update", "update", "Assign or close a conversation"],
      ]),
      operations("event", [["Send", "send", "Tell what a customer did, which can start journeys"]]),
      operations("message", [
        ["Get Many", "getAll", "Get the messages of a conversation"], ["Send Buttons", "sendButtons", "Send a question with buttons"],
        ["Send File", "sendFile", "Send a file by its address"], ["Send Template", "sendTemplate", "Send an approved template"],
        ["Send Text", "sendText", "Send a text"],
      ]),

      text("Conversation ID", "conversation", { show: { resource: ["conversation", "message"] }, hide: { operation: ["getAll"], resource: ["conversation"] } }),
      text("Campaign ID", "campaign", show("campaign", "get")),

      text("Text", "text", show("message", ["sendText", "sendButtons"]), { typeOptions: { rows: 3 } }),
      text("Buttons", "buttons", show("message", "sendButtons"), { placeholder: "Yes, No", description: "One to three, with commas between them" }),
      {
        displayName: "Kind", name: "media", type: "options", default: "image", displayOptions: show("message", "sendFile"),
        options: ["Audio", "Document", "Image", "Video"].map((name) => ({ name, value: name.toLowerCase() })),
      },
      text("Address of the File", "link", show("message", "sendFile"), { placeholder: "https://…" }),
      text("Caption", "caption", show("message", "sendFile"), { required: false }),
      text("Template", "template", show("message", "sendTemplate"), { description: "Its name at Meta" }),
      text("Language", "language", show("message", "sendTemplate"), { default: "en_US" }),
      {
        displayName: "Values", name: "values", type: "string", default: [], displayOptions: show("message", "sendTemplate"),
        typeOptions: { multipleValues: true }, description: "For {{1}}, {{2}} and so on, in order",
      },

      text("Note", "note", show("conversation", "handOver"), { description: "What whoever takes it should know" }),
      {
        displayName: "To", name: "to", type: "options", default: "inbox", displayOptions: show("conversation", "handOver"),
        options: [{ name: "Inbox", value: "inbox" }, { name: "Sales, in the CRM", value: "sales" }],
      },
      {
        displayName: "Change", name: "change", type: "collection", default: {}, displayOptions: show("conversation", "update"), placeholder: "Add Field",
        options: [
          { displayName: "Assigned To", name: "assigned_to", type: "string", default: "", description: "A name from your keys; empty for nobody" },
          { displayName: "Status", name: "status", type: "options", default: "closed", options: ["Closed", "Open", "Pending"].map((name) => ({ name, value: name.toLowerCase() })) },
        ],
      },
      {
        displayName: "Only", name: "filter", type: "collection", default: {}, displayOptions: show("conversation", "getAll"), placeholder: "Add Filter",
        options: [
          { displayName: "Channel", name: "channel", type: "options", default: "whatsapp", options: [["Instagram", "instagram"], ["TikTok", "tiktok"], ["Web Chat", "web_chat"], ["WhatsApp", "whatsapp"]].map(([name, value]) => ({ name, value })) },
          { displayName: "Customer ID", name: "customer_id", type: "string", default: "" },
          { displayName: "Status", name: "status", type: "options", default: "open", options: ["Closed", "Open", "Pending"].map((name) => ({ name, value: name.toLowerCase() })) },
          { displayName: "Waiting for a Person", name: "handover", type: "boolean", default: true },
        ],
      },
      {
        displayName: "Limit", name: "limit", type: "number", default: 50, typeOptions: { minValue: 1, maxValue: 100 },
        displayOptions: show(["conversation", "message"], "getAll"), description: "Max number of results to return",
      },

      text("Customer ID", "customer", show("event")),
      text("Event", "type", show("event"), { placeholder: "order.completed" }),
      { displayName: "Data", name: "data", type: "json", default: "{}", displayOptions: show("event") },
      text("Event ID", "eventId", show("event"), { required: false, description: "The id it has where it comes from, as a UUID. The same id twice is one event. Left empty, only a retry within the same run is recognised." }),

      text("Agent", "agent", show("agent", "ask"), { description: "Its key in PyOutreach" }),
      text("Question", "question", show("agent", "ask"), { typeOptions: { rows: 3 } }),
    ],
  };

  async execute() {
    const items = this.getInputData();
    const out = [];
    for (let i = 0; i < items.length; i++) {
      try {
        const found = await one(this, i);
        for (const json of [found].flat()) out.push({ json: json ?? { done: true }, pairedItem: { item: i } });
      } catch (error) {
        if (!this.continueOnFail()) throw error;
        out.push({ json: { error: error.message }, pairedItem: { item: i } });
      }
    }
    return [out];
  }
}

async function one(node, i) {
  const get = (name) => node.getNodeParameter(name, i);
  const what = get("resource") + "." + get("operation");
  // "Retry on Fail" sends the same key, so nobody gets a message twice.
  const key = ["n8n", node.getWorkflow().id, node.getExecutionId(), node.getNode().id, i].join(":");
  const send = (content) => call(node, "POST", `/v1/conversations/${id(get("conversation"))}/messages`, { body: { content }, key });
  switch (what) {
    case "agent.getAll": return call(node, "GET", "/v1/agents");
    case "agent.ask": return call(node, "POST", `/v1/agents/${id(get("agent"))}/ask`, { body: { question: get("question") }, key });
    case "campaign.getAll": return call(node, "GET", "/v1/campaigns");
    case "campaign.get": return call(node, "GET", `/v1/campaigns/${id(get("campaign"))}`);
    case "conversation.getAll": {
      const set = Object.entries(get("filter")).filter(([, v]) => v !== "");
      return call(node, "GET", "/v1/conversations", { qs: { ...Object.fromEntries(set), limit: get("limit") } });
    }
    case "conversation.get": return call(node, "GET", `/v1/conversations/${id(get("conversation"))}`);
    case "conversation.handOver": return call(node, "POST", `/v1/conversations/${id(get("conversation"))}/handover`, { body: { reason: get("note"), to: get("to") } });
    case "conversation.update": {
      const change = { ...get("change") };
      if (change.assigned_to === "") change.assigned_to = null;
      return call(node, "PATCH", `/v1/conversations/${id(get("conversation"))}`, { body: change });
    }
    case "event.send": {
      let data = get("data");
      if (typeof data === "string") {
        try { data = JSON.parse(data || "{}"); } catch { throw new NodeOperationError(node.getNode(), "Data is not valid JSON", { itemIndex: i }); }
      }
      const body = { event_id: get("eventId") || uuidOf(key), event_type: get("type"), customer_id: get("customer"), occurred_at: new Date().toISOString(), data };
      return call(node, "POST", "/v1/events", { body });
    }
    case "message.getAll": return call(node, "GET", `/v1/conversations/${id(get("conversation"))}/messages`, { qs: { limit: get("limit") } });
    case "message.sendText": return send({ type: "text", body: get("text") });
    case "message.sendButtons": {
      const titles = get("buttons").split(",").map((t) => t.trim()).filter(Boolean);
      return send({ type: "buttons", body: get("text"), buttons: titles.map((title, n) => ({ id: `b${n + 1}`, title })) });
    }
    case "message.sendFile": return send({ type: "media", media: get("media"), link: get("link"), ...(get("caption") && { caption: get("caption") }) });
    case "message.sendTemplate": return send({ type: "template", name: get("template"), language: get("language"), body: [get("values")].flat().map((v) => ({ text: String(v) })) });
    default: throw new NodeOperationError(node.getNode(), `There is no ${what}`, { itemIndex: i });
  }
}

/** The same text always gives the same id. */
function uuidOf(seed) {
  const hash = require("node:crypto").createHash("sha256").update(seed).digest("hex");
  return `${hash.slice(0, 8)}-${hash.slice(8, 12)}-8${hash.slice(13, 16)}-a${hash.slice(17, 20)}-${hash.slice(20, 32)}`;
}

module.exports = { PyOutreach };
