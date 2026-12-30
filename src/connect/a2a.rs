//! PyOutreach as an Agent2Agent server, for agents that speak that instead of
//! MCP. `POST /v1/a2a` with an API key; the card is at
//! `/.well-known/agent-card.json`. It offers the same tools as `channels::mcp`,
//! with the same permissions, so nothing here sends either.
//!
//! A message with a data part `{"tool", "arguments"}` uses a tool and is
//! answered at once. A message with text and `metadata.agent` is a question to
//! a registered agent, and becomes a task.

use std::time::Duration;

use serde_json::{json, Value};
use uuid::Uuid;

use super::agents::{self, As, Question, Task};
use crate::channels::{mcp, WhatsApp};
use crate::journeys::Journeys;
use crate::{Error, Result};

/// Anyone may read it: it says how to connect, not who does.
pub fn card(base: &str) -> Value {
    let url = format!("{}/v1/a2a", base.trim_end_matches('/'));
    let skill = |id: &str, name: &str, about: &str| json!({"id": id, "name": name, "description": about, "tags": ["messaging"]});
    json!({"name": "PyOutreach", "description": "Customer conversations and campaigns. It drafts; people decide what is sent.",
        "version": env!("CARGO_PKG_VERSION"),
        "supportedInterfaces": [{"url": url, "protocolBinding": "JSONRPC", "protocolVersion": "1.0"}, {"url": url, "protocolBinding": "JSONRPC", "protocolVersion": "0.3"}],
        "protocolVersion": "0.3.0", "url": url, "preferredTransport": "JSONRPC",
        "capabilities": {"streaming": false, "pushNotifications": false, "extendedAgentCard": false},
        "defaultInputModes": ["text/plain", "application/json"], "defaultOutputModes": ["text/plain", "application/json"],
        "securitySchemes": {"key": {"type": "http", "scheme": "bearer", "httpAuthSecurityScheme": {"scheme": "Bearer"}}},
        "securityRequirements": [{"schemes": {"key": {"list": []}}}], "security": [{"key": []}],
        "skills": [
            skill("tools", "Use a tool", "Send a data part {\"tool\": name, \"arguments\": {}}. The tool list_tools says which there are."),
            skill("ask", "Ask an agent", "Send text, and the agent's key as metadata.agent. The tool list_agents says which there are.")]})
}

fn state(s: &str, new: bool) -> String {
    let name = match s {
        "queued" => "submitted",
        "working" => "working",
        "done" => "completed",
        "cancelled" => "canceled",
        _ => "failed",
    };
    match new {
        true => format!("TASK_STATE_{}", name.to_uppercase()),
        false => name.into(),
    }
}
fn part(mut p: Value, new: bool) -> Value {
    if !new {
        p["kind"] = json!(if p["text"].is_string() { "text" } else { "data" });
    }
    p
}
fn message(parts: Vec<Value>, new: bool) -> Value {
    let mut m = json!({"messageId": Uuid::new_v4(), "role": if new { "ROLE_AGENT" } else { "agent" },
        "parts": parts.into_iter().map(|p| part(p, new)).collect::<Vec<_>>()});
    if !new {
        m["kind"] = json!("message");
    }
    m
}
fn shown(t: &Task, new: bool) -> Value {
    let mut out = json!({"id": t.id, "contextId": t.id, "status": {"state": state(&t.state, new), "timestamp": t.finished_at.unwrap_or(t.created_at)}});
    if let Some(e) = &t.error {
        out["status"]["message"] = message(vec![json!({"text": e})], new);
    }
    if let Some(a) = &t.answer {
        out["artifacts"] = json!([{"artifactId": t.id, "parts": [part(json!({"text": a}), new)]}]);
        out["metadata"] = json!({"needs_person": t.needs_person, "reason": t.reason});
    }
    if !new {
        out["kind"] = json!("task");
    }
    out
}

/// `version` is the caller's `A2A-Version`; without one it is the older.
pub async fn handle(wa: &WhatsApp, j: &Journeys<'_>, may: mcp::May<'_>, version: Option<&str>, asked: &Value) -> Value {
    let id = asked["id"].clone();
    let error = |code: i64, text: String| json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": text}});
    let new = match version.map(str::trim).unwrap_or_default() {
        "" | "0.3" | "0.3.0" => false,
        v if v == "1" || v.starts_with("1.") => true,
        v => return error(-32009, format!("version {v} is not supported; 1.0 and 0.3 are")),
    };
    if asked["jsonrpc"] != "2.0" || !asked["method"].is_string() {
        return error(-32600, "send one JSON-RPC 2.0 request".into());
    }
    let p = &asked["params"];
    let named = || {
        p["id"]
            .as_str()
            .and_then(|i| Uuid::parse_str(i).ok())
            .ok_or(Error::NotFound("agent task"))
    };
    let result = match asked["method"].as_str().unwrap_or_default() {
        "SendMessage" | "message/send" => send(wa, j, may, new, p).await,
        "GetTask" | "tasks/get" => match named() {
            Ok(id) => agents::task(wa.pool(), j.tenant, id, Some(j.actor))
                .await
                .map(|t| shown(&t, new)),
            Err(e) => Err(e),
        },
        "CancelTask" | "tasks/cancel" => match named() {
            Ok(id) => match wa.cancel_task(j.tenant, id, Some(j.actor)).await {
                Err(Error::Conflict(why)) => return error(-32002, why),
                other => other.map(|t| shown(&t, new)),
            },
            Err(e) => Err(e),
        },
        _ => return error(-32601, "there is no such method, or it is not offered".into()),
    };
    match result {
        Ok(v) => json!({"jsonrpc": "2.0", "id": id, "result": v}),
        Err(Error::NotFound("agent task")) => error(-32001, "there is no such task".into()),
        Err(Error::Db(e)) => {
            tracing::error!(error = %e, "database error");
            error(-32603, "the database is unavailable, try again".into())
        }
        Err(e) => error(-32602, e.to_string()),
    }
}

async fn send(wa: &WhatsApp, j: &Journeys<'_>, may: mcp::May<'_>, new: bool, p: &Value) -> Result<Value> {
    let m = &p["message"];
    let Some(message_id) = m["messageId"].as_str().filter(|i| !i.is_empty()) else {
        return Err(Error::Invalid("message.messageId is missing".into()));
    };
    let wrap = |name: &str, v: Value| if new { json!({name: v}) } else { v };
    let parts = m["parts"].as_array().cloned().unwrap_or_default();
    if let Some(d) = parts.iter().map(|p| &p["data"]).find(|d| d["tool"].is_string()) {
        let name = d["tool"].as_str().unwrap_or_default();
        let found = match name {
            "list_tools" => json!({"tools": mcp::tools_for(may)}),
            _ => mcp::use_tool(wa, j, may, name, d["arguments"].clone()).await?,
        };
        return Ok(wrap("message", message(vec![json!({"data": found})], new)));
    }
    let text: Vec<&str> = parts.iter().filter_map(|p| p["text"].as_str()).collect();
    let about = |k: &str| m["metadata"][k].as_str().or_else(|| p["metadata"][k].as_str());
    let Some(agent) = about("agent") else {
        let hint = "Say in metadata.agent whom this is for, or send a data part with a tool. The tools list_agents and list_tools say what there is.";
        return Ok(wrap("message", message(vec![json!({"text": hint})], new)));
    };
    if !may(&json!({"annotations": {"readOnlyHint": false}})) {
        return Err(Error::Invalid("this API key may only read".into()));
    }
    let parent = match about("parent_task_id") {
        Some(p) => Some(Uuid::parse_str(p).map_err(|_| Error::Invalid("parent_task_id is not valid".into()))?),
        None => None,
    };
    let q = Question {
        agent,
        who: As::Agent(j.actor),
        text: text.join("\n"),
        input: json!({"from": "agent"}),
        conversation: None,
        parent,
        key: format!("a2a:{message_id}"),
    };
    let t = agents::ask(wa.pool(), j.tenant, q, j.now).await?;
    let c = &p["configuration"];
    let at_once = c["returnImmediately"] == true || c["blocking"] == false;
    let patience = Duration::from_secs(if at_once { 0 } else { 50 });
    let t = wa.wait_for(j.tenant, t.id, Some(j.actor), patience).await?;
    Ok(wrap("task", shown(&t, new)))
}
