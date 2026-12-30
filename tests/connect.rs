//! PyOutreach Connect against stand-ins for Slack, Teams, Instagram, TikTok
//! and for other makers' agents, which answer as their documentation says.
//! Nothing here reaches any of them.

mod support;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::{Json, Router};
use chrono::Duration;
use hmac::Mac;
use pyoutreach::api::{router, App};
use pyoutreach::auth::Keys;
use pyoutreach::channels::WhatsApp;
use pyoutreach::connect::{agents, Connect};
use pyoutreach::customers::Standalone;
use pyoutreach::esp::Email;
use pyoutreach::squid::Workspaces;
use pyoutreach::tracking::Tracking;
use serde_json::{json, Value};
use sqlx::PgPool;
use support::*;
use uuid::Uuid;

const ADMIN: &str = "admin-key-for-tests";
const INBOX: &str = "inbox-key-for-tests";
const DESK: &str = "helpdesk-key-for-tests";
const AGENT: &str = "agent-key-for-tests";
const AGENT2: &str = "second-agent-for-tests";
const READER: &str = "reader-key-for-tests";
const OTHER: &str = "someone-elses-key-123";
const SECRET: &str = "signing-secret-for-tests";
const CLIENT: &str = "client secret of at least 32 characters";
const MS: &str = "72f988bf-86f1-41af-91ab-2d7cd011db47";

// ---- Stand-ins ----

#[derive(Default)]
struct Script {
    seen: Vec<(String, HeaderMap, Value)>,
    /// Instead of the usual answer, by the end of the path; used up in order.
    next: HashMap<String, Vec<(u16, Value)>>,
    n: usize,
}
type Stand = Arc<Mutex<Script>>;

async fn answer(State(m): State<Stand>, method: Method, uri: Uri, headers: HeaderMap, body: Bytes) -> Response {
    let mut s = m.lock().unwrap();
    let path = uri.path().to_string();
    let b: Value =
        serde_json::from_slice(&body).unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&body).into_owned()));
    s.seen.push((format!("{method} {uri}"), headers.clone(), b.clone()));
    s.n += 1;
    let n = s.n;
    let host = format!("http://{}", headers["host"].to_str().unwrap());
    let scripted = s
        .next
        .iter_mut()
        .find(|(k, v)| path.ends_with(k.as_str()) && !v.is_empty());
    let (code, v) = if let Some((_, answers)) = scripted {
        answers.remove(0)
    } else {
        let asks = b["method"].as_str().unwrap_or_default();
        let v = match path.as_str() {
            "/slack/auth.test" => json!({"ok": true, "team_id": "T1", "team": "Tea Co"}),
            "/slack/chat.postMessage" => json!({"ok": true, "channel": b["channel"], "ts": format!("17000.{n}")}),
            "/slack/users.info" => {
                let who = uri.query().unwrap_or_default().trim_start_matches("user=").to_string();
                json!({"ok": true, "user": {"is_restricted": who == "UGUEST", "is_email_confirmed": true,
                    "profile": {"real_name": "Eve E.", "email": "Eve@tea.example"}}})
            }
            "/instagram/me" => json!({"user_id": "IG1", "username": "teaco"}),
            "/instagram/IG1/messages" => json!({"recipient_id": "P1", "message_id": format!("m{n}")}),
            "/tiktok/tt_user/oauth2/refresh_token/" => {
                json!({"code": 0, "data": {"access_token": format!("access-{n}"), "refresh_token": format!("refresh-{n}"), "expires_in": 86400}})
            }
            "/tiktok/business/get/" => json!({"code": 0, "data": {"username": "teaco"}}),
            "/tiktok/business/message/send/" => {
                json!({"code": 0, "data": {"message": {"message_id": format!("74000000000000{n:05}")}}})
            }
            "/teams/keys" => json!({"jwks_uri": format!("{host}/teams/jwks")}),
            "/teams/jwks" => {
                json!({"keys": [{"kid": "k1", "kty": "RSA", "n": rsa().1, "e": "AQAB", "endorsements": ["msteams"]}]})
            }
            p if p.ends_with("/oauth2/v2.0/token") => json!({"access_token": "ms-token", "expires_in": 3600}),
            p if p.ends_with("/activities") => json!({"id": format!("act{n}")}),
            p if p.contains("/members/") => {
                json!({"name": "Eve E.", "userPrincipalName": "eve@tea.example", "tenantId": MS})
            }
            // Agents.
            "/a2a/.well-known/agent-card.json" => {
                json!({"name": "Helper", "supportedInterfaces": [{"url": format!("{host}/a2a/rpc"),
                "protocolBinding": "JSONRPC", "protocolVersion": "1.0"}], "skills": [{"id": "s", "name": "Answers", "description": "Anything"}]})
            }
            "/old/.well-known/agent-card.json" => {
                json!({"name": "Old", "url": format!("{host}/old/rpc"), "protocolVersion": "0.3.0", "skills": []})
            }
            "/far/.well-known/agent-card.json" => json!({"url": "https://evil.example/rpc"}),
            "/a2a/rpc" if asks == "SendMessage" => {
                json!({"jsonrpc": "2.0", "id": 1, "result": {"task": {"id": "far-1", "status": {"state": "TASK_STATE_WORKING"}}}})
            }
            "/a2a/rpc" => {
                json!({"jsonrpc": "2.0", "id": 1, "result": {"id": "far-1", "status": {"state": "TASK_STATE_COMPLETED"},
                "artifacts": [{"parts": [{"text": "A2A says yes"}]}]}})
            }
            "/old/rpc" => {
                json!({"jsonrpc": "2.0", "id": 1, "result": {"kind": "message", "parts": [{"kind": "text", "text": "Old says yes"}]}})
            }
            "/mcp" if asks == "initialize" => {
                json!({"jsonrpc": "2.0", "id": 1, "result": {"protocolVersion": "2025-06-18"}})
            }
            "/mcp" if asks == "tools/list" => {
                json!({"jsonrpc": "2.0", "id": 2, "result": {"tools": [{"name": "answer", "description": "Answers"}]}})
            }
            "/mcp" => {
                json!({"jsonrpc": "2.0", "id": 2, "result": {"content": [{"type": "text", "text": "MCP says yes"}]}})
            }
            "/lg/assistants/search" => json!([]),
            "/lg/threads" => json!({"thread_id": b["thread_id"]}),
            p if p.starts_with("/lg/") && p.ends_with("/runs") && method == Method::GET => json!([]),
            p if p.starts_with("/lg/") && p.ends_with("/runs") => json!({"run_id": "r1"}),
            p if p.ends_with("/runs/r1") => json!({"status": "success"}),
            p if p.starts_with("/lg/") && p.ends_with("/state") => {
                json!({"values": {"messages": [{"type": "human", "content": "?"}, {"type": "ai", "content": "Graph says yes"}]}})
            }
            "/crew/inputs" => json!({"inputs": ["question"]}),
            "/crew/kickoff" => json!({"kickoff_id": "k-1"}),
            "/crew/status/k-1" => {
                json!({"state": "SUCCESS", "status": "completed", "result": {"output": "Crew says yes"}})
            }
            "/chat/chat/completions" => {
                json!({"choices": [{"finish_reason": "stop", "message": {"role": "assistant", "content": "Chat says yes"}}]})
            }
            "/http" => json!({"answer": "HTTP says yes"}),
            "/etl/api/v1/transport/deliveries" => {
                json!({"success": true, "data": [{"state": "succeeded", "rows": 1200}],
                "meta": {"api_version": "v1"}, "error": null})
            }
            _ => return StatusCode::NOT_FOUND.into_response(),
        };
        (200, v)
    };
    (StatusCode::from_u16(code).unwrap(), Json(v)).into_response()
}

/// A key made for this run: the private one, and `n` of the public one.
fn rsa() -> &'static (String, String) {
    static KEY: OnceLock<(String, String)> = OnceLock::new();
    KEY.get_or_init(|| {
        use base64::Engine;
        use std::io::Write;
        use std::process::{Command, Stdio};
        let made = Command::new("openssl")
            .args(["genrsa", "2048"])
            .stderr(Stdio::null())
            .output();
        let pem = String::from_utf8(made.expect("openssl is needed for this test").stdout).unwrap();
        let mut c = Command::new("openssl")
            .args(["rsa", "-noout", "-modulus"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        c.stdin.take().unwrap().write_all(pem.as_bytes()).unwrap();
        let out = String::from_utf8(c.wait_with_output().unwrap().stdout).unwrap();
        let n = hex::decode(out.trim().strip_prefix("Modulus=").unwrap()).unwrap();
        (pem, base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(n))
    })
}

struct Desk {
    w: World,
    stand: Stand,
    wa: WhatsApp,
    base: String,
    there: String,
    http: reqwest::Client,
    servers: Vec<tokio::task::AbortHandle>,
    other: Uuid,
}
impl Drop for Desk {
    fn drop(&mut self) {
        self.servers.iter().for_each(|s| s.abort());
    }
}

async fn serve(r: Router) -> (String, tokio::task::AbortHandle) {
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", l.local_addr().unwrap());
    let running = tokio::spawn(async move { axum::serve(l, r).await.unwrap() });
    (base, running.abort_handle())
}
fn mac(text: &str) -> String {
    let mut m = hmac::Hmac::<sha2::Sha256>::new_from_slice(SECRET.as_bytes()).unwrap();
    m.update(text.as_bytes());
    hex::encode(m.finalize().into_bytes())
}

impl Desk {
    async fn new(pool: PgPool) -> Desk {
        Desk::open_to(pool, true).await
    }
    async fn open_to(pool: PgPool, private: bool) -> Desk {
        std::env::set_var("PYOUTREACH_VAULT_KEY", "a vault key of at least 32 characters");
        let w = World::new(pool);
        let other = Uuid::new_v4();
        let stand = Stand::default();
        let (there, one) = serve(Router::new().fallback(answer).with_state(stand.clone())).await;
        let bases = [
            ("slack", "slack"),
            ("instagram", "instagram"),
            ("tiktok", "tiktok"),
            ("teams_keys", "teams/keys"),
            ("microsoft", "ms"),
        ];
        let mut connect = Connect::default();
        connect.bases = Arc::new(bases.iter().map(|(k, p)| (*k, format!("{there}/{p}"))).collect());
        connect.private = private;
        let mut wa = w.whatsapp(None);
        wa.connect = connect.clone();
        let key = |name: &str, tenant, role: &str| json!({"name": name, "tenant_id": tenant, "role": role});
        let keys = json!({ADMIN: key("ops", w.tenant, "admin"), INBOX: key("ina", w.tenant, "inbox"), DESK: key("dora", w.tenant, "helpdesk"),
            AGENT: key("bot", w.tenant, "ai_agent"), AGENT2: key("bot2", w.tenant, "ai_agent"), READER: key("viewer", w.tenant, "read_only"),
            OTHER: key("rival", other, "admin")});
        let app = App {
            pool: w.pool.clone(),
            keys: Keys::parse(&keys.to_string()).unwrap(),
            hub_secret: None,
            consent_secret: None,
            tag_salt: None,
            dsr_secret: None,
            client_secret: Some(CLIENT.into()),
            push_hosts: vec![],
            vapid_public_key: None,
            standalone: true,
            squid: Arc::new(Workspaces::default()),
            tracking: Some(Tracking::new("https://out.example", "a secret of at least 32 characters").unwrap()),
            profiles: Arc::new(Standalone(w.pool.clone())),
            email: Email::default(),
            whatsapp: wa.provider.clone(),
            hub: None,
            assistant_url: None,
            metrics_token: None,
            live: Default::default(),
            connect,
        };
        let (base, two) = serve(router(app)).await;
        for t in [w.tenant, other] {
            give_secret(t, &format!("KEY_{}", t.simple().to_string().to_uppercase()), SECRET);
        }
        Desk {
            w,
            stand,
            wa,
            base,
            there,
            http: reqwest::Client::new(),
            servers: vec![one, two],
            other,
        }
    }
    fn env(&self) -> String {
        format!(
            "PYOUTREACH_SECRET_KEY_{}",
            self.w.tenant.simple().to_string().to_uppercase()
        )
    }
    async fn send(&self, r: reqwest::RequestBuilder) -> (u16, Value) {
        let r = r.send().await.unwrap();
        let status = r.status().as_u16();
        let text = r.text().await.unwrap();
        (status, serde_json::from_str(&text).unwrap_or(Value::String(text)))
    }
    async fn call(&self, key: &str, method: &str, path: &str, body: Value) -> (u16, Value) {
        let r = self
            .http
            .request(method.parse().unwrap(), format!("{}{path}", self.base));
        self.send(r.bearer_auth(key).json(&body)).await
    }
    async fn ok(&self, method: &str, path: &str, body: Value) -> Value {
        let (status, reply) = self.call(ADMIN, method, path, body).await;
        assert!(status < 300, "{method} {path}: {status} {reply}");
        reply
    }
    async fn settle(&self) {
        for _ in 0..200 {
            let n = self.wa.ask_agents(20).await.unwrap()
                + self.wa.process_due(20).await.unwrap()
                + self.wa.answer_due(20).await.unwrap()
                + self.wa.send_due(20).await.unwrap();
            if n == 0 {
                return;
            }
        }
        panic!("work never settled");
    }
    async fn later(&self, seconds: i64) {
        self.w.clock.advance(Duration::seconds(seconds));
        self.settle().await;
    }
    fn seen(&self, what: &str) -> Vec<(HeaderMap, Value)> {
        let s = self.stand.lock().unwrap();
        let hits = s.seen.iter().filter(|(u, ..)| u.contains(what));
        hits.map(|(_, h, b)| (h.clone(), b.clone())).collect()
    }
    fn next(&self, path: &str, code: u16, v: Value) {
        self.stand
            .lock()
            .unwrap()
            .next
            .entry(path.into())
            .or_default()
            .push((code, v));
    }
    async fn talks(&self) -> Vec<Value> {
        self.ok("GET", "/v1/conversations", json!({}))
            .await
            .as_array()
            .unwrap()
            .clone()
    }
    /// Newest last, as `(direction, status, text)`.
    async fn lines(&self, id: &Value) -> Vec<(String, String, String)> {
        let path = format!("/v1/conversations/{}/messages", id.as_str().unwrap());
        let v = self.ok("GET", &path, json!({})).await;
        let mut all: Vec<_> = v
            .as_array()
            .unwrap()
            .iter()
            .map(|m| {
                let t = |k: &str| m[k].as_str().unwrap_or_default().to_string();
                (t("direction"), t("status"), t("body"))
            })
            .collect();
        all.reverse();
        all
    }

    async fn account(&self, channel: &str, address: &str, more: Value) -> Value {
        let mut b = json!({"channel": channel, "name": channel, "address": address});
        for (k, v) in more.as_object().unwrap() {
            b[k] = v.clone();
        }
        let a = self.ok("POST", "/v1/channels/accounts", b).await;
        assert_eq!(a["status"], "connected", "{a}");
        a
    }
    async fn slack(&self, more: Value) -> Value {
        let mut b = json!({"token_env": self.env(), "secret_env": self.env()});
        for (k, v) in more.as_object().unwrap() {
            b[k] = v.clone();
        }
        self.account("slack", "T1", b).await
    }
    async fn slack_says(&self, a: &Value, event: Value) -> (u16, Value) {
        let mut e = json!({"type": "message", "channel_type": "im", "user": "U1", "channel": "D1",
            "ts": format!("{}.000100", self.w.clock.now().timestamp())});
        for (k, v) in event.as_object().unwrap() {
            e[k] = v.clone();
        }
        self.slack_hook(a, json!({"type": "event_callback", "team_id": "T1", "event": e}), 0)
            .await
    }
    async fn slack_hook(&self, a: &Value, body: Value, age: i64) -> (u16, Value) {
        let (body, at) = (body.to_string(), chrono::Utc::now().timestamp() - age);
        let r = self
            .http
            .post(format!("{}{}", self.base, a["webhook_path"].as_str().unwrap()));
        let r = r.header("x-slack-request-timestamp", at);
        let r = r.header("x-slack-signature", format!("v0={}", mac(&format!("v0:{at}:{body}"))));
        self.send(r.body(body)).await
    }
    async fn eve(&self) {
        self.ok(
            "PUT",
            "/v1/employees/eve",
            json!({"name": "Eve", "email": "eve@tea.example"}),
        )
        .await;
    }
    async fn agent(&self, key: &str, protocol: &str, path: &str, more: Value) -> Value {
        let mut b = json!({"name": key, "protocol": protocol, "url": format!("{}{path}", self.there), "secret_env": self.env()});
        for (k, v) in more.as_object().unwrap() {
            b[k] = v.clone();
        }
        self.ok("PUT", &format!("/v1/agents/{key}"), b).await
    }
    async fn asks(&self, agent: &str, key: &str) -> agents::Task {
        let q = agents::Question {
            agent,
            who: agents::As::Staff("ops"),
            text: "Is it done?".into(),
            input: json!({}),
            conversation: None,
            parent: None,
            key: key.into(),
        };
        agents::ask(&self.w.pool, self.w.tenant, q, self.w.clock.now())
            .await
            .unwrap()
    }
    async fn task(&self, id: Uuid) -> agents::Task {
        agents::task(&self.w.pool, self.w.tenant, id, None).await.unwrap()
    }
    fn lookup(&self) -> Value {
        json!({"parties": ["employee"], "may_answer": true, "config": {"lookups": [{"words": ["migration", "sync"],
            "get": "/api/v1/transport/deliveries?sync_job={value}", "values": {"customers": "crm-customers"},
            "answer": "{{ name }}: {{ data[0].state }}, {{ data[0].rows }} rows"}]}})
    }
}

// ---- Channels ----

/// The example from the plan: an employee asks in Slack how a migration is
/// going, and the answer comes from PyReverseETL's API.
#[sqlx::test]
async fn an_employee_asks_slack_about_a_migration(pool: PgPool) {
    let s = Desk::new(pool).await;
    s.eve().await;
    let lookup = s.lookup();
    assert_eq!(s.agent("etl", "lookup", "/etl", lookup).await["status"], "connected");
    let a = s
        .slack(json!({"assistant": {"auto": {"agent": "etl", "wait_seconds": 0}}}))
        .await;
    let said = json!({"text": "How is the customers migration?", "ts": "1700000000.000100"});
    assert_eq!(s.slack_says(&a, said.clone()).await.0, 200);
    // Slack sends again what it thinks got lost.
    assert_eq!(s.slack_says(&a, said).await.0, 200);
    s.settle().await;

    let asked = s.seen("/etl/api/v1/transport/deliveries");
    assert_eq!(asked.len(), 1);
    assert_eq!(asked[0].0["authorization"], format!("Bearer {SECRET}"));
    assert!(s
        .stand
        .lock()
        .unwrap()
        .seen
        .iter()
        .any(|x| x.0.ends_with("?sync_job=crm-customers")));
    let sent = s.seen("chat.postMessage");
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert_eq!(sent[0].1["channel"], "D1");
    let text = sent[0].1["text"].as_str().unwrap();
    assert!(
        text.contains("customers: succeeded, 1200 rows") && text.contains("automatic answer"),
        "{text}"
    );
    let c = &s.talks().await[0];
    assert_eq!(
        (&c["party"], &c["employee_id"], &c["customer_id"]),
        (&json!("employee"), &json!("eve"), &Value::Null)
    );
    let used = s.ok("GET", "/v1/usage", json!({})).await.to_string();
    assert!(used.contains("agent_tasks") && used.contains("slack"), "{used}");
}

#[sqlx::test]
async fn slack_reports_must_be_genuine_and_meant_for_us(pool: PgPool) {
    let s = Desk::new(pool).await;
    let a = s.slack(json!({})).await;
    assert_eq!(
        s.slack_hook(&a, json!({"type": "url_verification", "challenge": "c1"}), 0)
            .await
            .1["challenge"],
        "c1"
    );
    let body = json!({"type": "event_callback", "team_id": "T1", "event": {"type": "message", "channel_type": "im", "user": "U1",
        "channel": "D1", "ts": "1700000000.1", "text": "hi"}});
    assert_eq!(
        s.slack_hook(&a, body.clone(), 600).await.0,
        401,
        "an old one played again"
    );
    let r = s
        .http
        .post(format!("{}{}", s.base, a["webhook_path"].as_str().unwrap()))
        .body(body.to_string());
    assert_eq!(s.send(r).await.0, 401, "unsigned");
    let unknown = json!({"webhook_path": format!("/v1/webhooks/channels/{}", Uuid::new_v4())});
    assert_eq!(s.slack_hook(&unknown, body, 0).await.0, 401);
    for (why, e) in [
        ("another bot", json!({"text": "x", "bot_id": "B1"})),
        ("a change", json!({"text": "x", "subtype": "message_changed"})),
        ("a channel, not called", json!({"text": "x", "channel_type": "channel"})),
        ("another company", json!({"text": "x", "user_team": "T2"})),
    ] {
        assert_eq!(s.slack_says(&a, e).await.0, 200);
        assert_eq!(s.talks().await.len(), 0, "{why}");
    }
}

/// In a channel everybody reads, each person and thread is its own
/// conversation, and nothing can call the whole channel.
#[sqlx::test]
async fn answers_in_a_slack_channel_stay_in_their_thread(pool: PgPool) {
    let s = Desk::new(pool).await;
    let a = s.slack(json!({})).await;
    let e = json!({"type": "app_mention", "channel_type": null, "channel": "C1", "thread_ts": "1700000000.5", "text": "<@UBOT> help"});
    s.slack_says(&a, e).await;
    let c = s.talks().await[0].clone();
    assert_eq!(c["last_message"].as_str().unwrap_or("help"), "help");
    let id = c["id"].as_str().unwrap();
    let reply = json!({"content": {"type": "text", "body": "<!channel> done & gone"}});
    s.ok("POST", &format!("/v1/conversations/{id}/messages"), reply).await;
    s.settle().await;
    let sent = &s.seen("chat.postMessage")[0].1;
    assert_eq!(sent["thread_ts"], "1700000000.5");
    assert_eq!(sent["text"], "&lt;!channel&gt; done &amp; gone");
    // Slack has no templates or lists.
    let list = json!({"content": {"type": "location", "latitude": 1.0, "longitude": 2.0}});
    let (code, why) = s
        .call(ADMIN, "POST", &format!("/v1/conversations/{id}/messages"), list)
        .await;
    assert_eq!(code, 422, "{why}");
}

#[sqlx::test]
async fn a_stranger_on_slack_gets_a_person_not_an_answer(pool: PgPool) {
    let s = Desk::new(pool).await;
    s.eve().await;
    let l = s.lookup();
    s.agent("etl", "lookup", "/etl", l).await;
    let a = s
        .slack(json!({"assistant": {"auto": {"agent": "etl", "wait_seconds": 0}}}))
        .await;
    // A guest of the workspace has Eve's address in their profile.
    s.slack_says(&a, json!({"user": "UGUEST", "text": "customers migration?"}))
        .await;
    s.settle().await;
    assert!(s.seen("/etl/").is_empty() && s.seen("postMessage").is_empty());
    let c = &s.talks().await[0];
    assert!(c["handover_reason"].as_str().unwrap().contains("not known"), "{c}");
    // An administrator can say who it is, and somebody who left is nobody.
    let path = format!("/v1/channels/accounts/{}/people/UGUEST", a["id"].as_str().unwrap());
    s.ok("PUT", &path, json!({"employee_id": "eve"})).await;
    assert_eq!(s.talks().await[0]["employee_id"], "eve");
    s.ok("PUT", "/v1/employees/eve", json!({"name": "Eve", "active": false}))
        .await;
    s.slack_says(&a, json!({"user": "UGUEST", "text": "and now?", "ts": "1700000009.1"}))
        .await;
    assert_eq!(s.talks().await[0]["employee_id"], Value::Null);
}

#[sqlx::test]
async fn slack_saying_no_holds_everything_until_it_works(pool: PgPool) {
    let s = Desk::new(pool).await;
    let a = s.slack(json!({})).await;
    s.slack_says(&a, json!({"text": "hi"})).await;
    let id = s.talks().await[0]["id"].clone();
    let path = format!("/v1/conversations/{}/messages", id.as_str().unwrap());
    s.next("postMessage", 200, json!({"ok": false, "error": "token_revoked"}));
    s.ok("POST", &path, json!({"content": {"type": "text", "body": "one"}}))
        .await;
    s.settle().await;
    let shown = s
        .ok(
            "GET",
            &format!("/v1/channels/accounts/{}", a["id"].as_str().unwrap()),
            json!({}),
        )
        .await;
    assert_eq!(
        (shown["status"].as_str(), shown["issue"].as_str()),
        (Some("error"), Some("not accepted: token_revoked"))
    );
    assert!(!shown.to_string().contains(SECRET));
    s.later(400).await;
    assert_eq!(s.lines(&id).await.last().unwrap().1, "sent");
    assert_eq!(s.seen("postMessage").len(), 2);
    // No answer: it may have arrived, so it is never sent twice.
    s.next("postMessage", 500, json!({}));
    s.ok("POST", &path, json!({"content": {"type": "text", "body": "two"}}))
        .await;
    s.settle().await;
    s.later(4000).await;
    assert_eq!(s.lines(&id).await.last().unwrap().1, "unknown");
    assert_eq!(s.seen("postMessage").len(), 3);
}

#[sqlx::test]
async fn teams_is_checked_by_microsofts_signature(pool: PgPool) {
    let s = Desk::new(pool).await;
    s.eve().await;
    s.agent(
        "bot",
        "http",
        "/http",
        json!({"parties": ["employee"], "may_answer": true}),
    )
    .await;
    let a = s
        .account("teams", "app-1", json!({"secret_env": s.env(), "microsoft_tenant": MS, "assistant": {"auto": {"agent": "bot", "wait_seconds": 0}}}))
        .await;
    let service = format!("{}/smba/", s.there);
    let activity = |tenant: &str, service: &str| {
        json!({"type": "message", "id": "1", "text": "<at>Bot</at> is it done?", "serviceUrl": service,
        "from": {"id": "29:x", "aadObjectId": "aad-eve", "name": "Eve"}, "conversation": {"id": "a:1", "conversationType": "personal", "tenantId": tenant},
        "channelData": {"tenant": {"id": tenant}}})
    };
    let token = |aud: &str, minutes: i64| {
        let now = chrono::Utc::now().timestamp();
        let mut h = jsonwebtoken::Header::new(jsonwebtoken::Algorithm::RS256);
        h.kid = Some("k1".into());
        let claims = json!({"iss": "https://api.botframework.com", "aud": aud, "serviceurl": service, "nbf": now - 60, "exp": now + 60 * minutes});
        jsonwebtoken::encode(
            &h,
            &claims,
            &jsonwebtoken::EncodingKey::from_rsa_pem(rsa().0.as_bytes()).unwrap(),
        )
        .unwrap()
    };
    let hook = |t: String, b: Value| {
        s.http
            .post(format!("{}{}", s.base, a["webhook_path"].as_str().unwrap()))
            .bearer_auth(t)
            .json(&b)
    };
    let fine = activity(MS, &service);
    assert_eq!(s.send(hook("x.y.z".into(), fine.clone())).await.0, 401);
    assert_eq!(s.send(hook(token("another-app", 5), fine.clone())).await.0, 401);
    assert_eq!(s.send(hook(token("app-1", -30), fine.clone())).await.0, 401);
    assert_eq!(
        s.send(hook(token("app-1", 5), activity(MS, "https://evil.example/")))
            .await
            .0,
        401,
        "answers would go elsewhere"
    );
    assert_eq!(
        s.send(hook(token("app-1", 5), activity(&Uuid::nil().to_string(), &service)))
            .await
            .0,
        200
    );
    assert_eq!(s.talks().await.len(), 0, "another company");
    assert_eq!(s.send(hook(token("app-1", 5), fine)).await.0, 200);
    s.settle().await;
    assert_eq!(s.talks().await[0]["employee_id"], "eve");
    let sent = s.seen("/v3/conversations/a:1/activities");
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].0["authorization"], "Bearer ms-token");
    assert!(sent[0].1["text"].as_str().unwrap().contains("HTTP says yes"));
}

#[sqlx::test]
async fn instagram_both_ways_within_a_day(pool: PgPool) {
    let s = Desk::new(pool).await;
    let env = s.env();
    let a = s
        .account(
            "instagram",
            "IG1",
            json!({"token_env": env, "secret_env": env, "verify_token_env": env}),
        )
        .await;
    let url = format!("{}{}", s.base, a["webhook_path"].as_str().unwrap());
    let q = |t: &str| {
        s.http.get(format!(
            "{url}?hub.mode=subscribe&hub.verify_token={t}&hub.challenge=77"
        ))
    };
    assert_eq!(s.send(q(SECRET)).await, (200, json!(77)));
    assert_eq!(s.send(q("wrong")).await.0, 401);
    let hook = |m: Value| {
        let b = json!({"object": "instagram", "entry": [{"id": "IG1", "messaging": [m]}]}).to_string();
        s.http
            .post(&url)
            .header("x-hub-signature-256", format!("sha256={}", mac(&b)))
            .body(b)
    };
    let now = chrono::Utc::now().timestamp_millis();
    let p1 = |m: Value| json!({"sender": {"id": "P1"}, "recipient": {"id": "IG1"}, "timestamp": now, "message": m});
    assert_eq!(
        s.send(hook(p1(json!({"mid": "a", "text": "Do you have tea?"}))))
            .await
            .0,
        200
    );
    let c = s.talks().await[0].clone();
    assert_eq!(
        (c["channel"].as_str(), c["party"].as_str()),
        (Some("instagram"), Some("customer"))
    );
    let path = format!("/v1/conversations/{}/messages", c["id"].as_str().unwrap());
    let long = "word ".repeat(300);
    s.ok("POST", &path, json!({"content": {"type": "text", "body": long}}))
        .await;
    s.settle().await;
    let sent = s.seen("/instagram/IG1/messages");
    assert_eq!(sent.len(), 2, "cut where Instagram's limit is");
    assert!(sent
        .iter()
        .all(|m| m.1["message"]["text"].as_str().unwrap().len() <= 1000));
    // What we sent comes back and is not kept twice; what the app sent is new.
    let echo = |mid: &str, t: &str| json!({"sender": {"id": "IG1"}, "recipient": {"id": "P1"}, "timestamp": now, "message": {"mid": mid, "text": t, "is_echo": true}});
    let ours: String =
        sqlx::query_scalar("SELECT provider_id FROM conversation_messages WHERE direction='out' ORDER BY seq LIMIT 1")
            .fetch_one(&s.w.pool)
            .await
            .unwrap();
    s.send(hook(echo(ours.rsplit(':').next().unwrap(), "word"))).await;
    s.send(hook(echo("from-app", "Yes!"))).await;
    assert_eq!(s.lines(&c["id"]).await.len(), 4);
    s.send(hook(p1(json!({"mid": "a", "is_deleted": true})))).await;
    assert_eq!(s.lines(&c["id"]).await[0].2, "");
    s.w.clock.advance(Duration::hours(25));
    let late =
        s.wa.reply(
            s.w.tenant,
            c["id"].as_str().unwrap().parse().unwrap(),
            &serde_json::from_value(json!({"content": {"type": "text", "body": "late"}})).unwrap(),
            None,
            "ops",
        )
        .await;
    assert!(late.unwrap_err().to_string().contains("too much time"));
}

/// Its tokens last a day, and each new one uses up the last.
#[sqlx::test]
async fn tiktok_tokens_are_renewed_once_and_kept_encrypted(pool: PgPool) {
    let s = Desk::new(pool).await;
    let env = s.env();
    let a = s
        .account(
            "tiktok",
            "biz",
            json!({"token_env": env, "secret_env": env, "app_id": "app"}),
        )
        .await;
    let hook = |event: &str, content: Value, age: i64| {
        let b = json!({"event": event, "user_openid": "biz", "create_time": chrono::Utc::now().timestamp(), "content": content.to_string()}).to_string();
        let t = chrono::Utc::now().timestamp() - age;
        let sum = mac(&format!("{t}.{b}"));
        s.http
            .post(format!("{}{}", s.base, a["webhook_path"].as_str().unwrap()))
            .header("tiktok-signature", format!("t={t},s={sum}"))
            .body(b)
    };
    let m = json!({"message_id": 7300000000000000003u64, "conversation_id": "conv", "type": "text", "text": {"body": "Hello"},
        "from": "ann.t", "from_user": {"id": "p1", "role": "personal_account"}, "to_user": {"id": "biz", "role": "business_account"}});
    assert_eq!(s.send(hook("im_receive_msg", m.clone(), 900)).await.0, 401);
    assert_eq!(s.send(hook("im_receive_msg", m, 0)).await.0, 200);
    let id = s.talks().await[0]["id"].clone();
    let path = format!("/v1/conversations/{}/messages", id.as_str().unwrap());
    for t in ["one", "two"] {
        s.ok("POST", &path, json!({"content": {"type": "text", "body": t}}))
            .await;
    }
    s.settle().await;
    assert_eq!(s.seen("refresh_token").len(), 1, "one token for all");
    let sealed: String = sqlx::query_scalar("SELECT token_sealed FROM channel_accounts")
        .fetch_one(&s.w.pool)
        .await
        .unwrap();
    assert!(!sealed.contains("access") && !sealed.contains("refresh"));
    s.w.clock.advance(Duration::hours(23) + Duration::minutes(59));
    let three = serde_json::from_value(json!({"content": {"type": "text", "body": "three"}})).unwrap();
    let talk = id.as_str().unwrap().parse().unwrap();
    s.wa.reply(s.w.tenant, talk, &three, None, "ops").await.unwrap();
    s.settle().await;
    let asked = s.seen("oauth2/refresh_token");
    assert_eq!(asked.len(), 2);
    assert!(
        asked[1].1["refresh_token"].as_str().unwrap().starts_with("refresh-"),
        "the new one, not the first"
    );
    let lines = s.lines(&id).await;
    assert_eq!(lines.iter().filter(|l| l.1 == "sent").count(), 3, "{lines:?}");
}

#[sqlx::test]
async fn chat_on_a_page(pool: PgPool) {
    let s = Desk::new(pool).await;
    let a = s.account("web_chat", "shop", json!({"anonymous": true})).await;
    let url = format!("{}/v1/client/chat/{}", s.base, a["id"].as_str().unwrap());
    let say = |t: &str, id: &str, text: &str| s.http.post(&url).bearer_auth(t).json(&json!({"text": text, "id": id}));
    assert_eq!(s.send(say("nonsense", "12345678", "hi")).await.0, 401);
    let visitor = |v: (u16, Value)| v.1["token"].as_str().unwrap().to_string();
    let one = visitor(s.send(s.http.post(format!("{url}/visitor"))).await);
    let two = visitor(s.send(s.http.post(format!("{url}/visitor"))).await);
    let ann = s
        .ok("POST", "/v1/push/client-tokens", json!({"customer_id": "ann"}))
        .await["token"]
        .as_str()
        .unwrap()
        .to_string();
    let first = s.send(say(&one, "message-1", "Hello")).await;
    assert_eq!(first.0, 201, "{first:?}");
    assert_eq!(s.send(say(&one, "message-1", "Hello")).await.1, first.1, "sent again");
    assert_eq!(s.send(say(&two, "message-1", "Other")).await.0, 201);
    assert_eq!(s.send(say(&ann, "message-1", "It's Ann")).await.0, 201);
    let all = s.talks().await;
    assert_eq!(all.len(), 3);
    let anns = all.iter().find(|c| c["customer_id"] == "ann").unwrap();
    let path = format!("/v1/conversations/{}", anns["id"].as_str().unwrap());
    s.ok("POST", &format!("{path}/notes"), json!({"body": "a secret note"}))
        .await;
    s.ok(
        "POST",
        &format!("{path}/messages"),
        json!({"content": {"type": "text", "body": "Hi Ann"}}),
    )
    .await;
    s.settle().await;
    let read = |t: &str, after: i64| s.http.get(format!("{url}?after={after}")).bearer_auth(t);
    let v = s.send(read(&ann, 0)).await.1;
    let texts: Vec<_> = v["messages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| (m["from"].as_str().unwrap(), m["text"].as_str().unwrap()))
        .collect();
    assert_eq!(texts, [("you", "It's Ann"), ("us", "Hi Ann")]);
    assert!(!v.to_string().contains("ops"));
    assert_eq!(s.send(read(&two, 0)).await.1["messages"].as_array().unwrap().len(), 1);
    // Another tenant's customer is nobody here, and without visitors neither is a visitor.
    let theirs = s
        .call(OTHER, "POST", "/v1/push/client-tokens", json!({"customer_id": "ann"}))
        .await
        .1;
    assert_eq!(s.send(read(theirs["token"].as_str().unwrap(), 0)).await.0, 401);
    let closed = json!({"channel": "web_chat", "name": "shop", "address": "shop"});
    s.ok(
        "PUT",
        &format!("/v1/channels/accounts/{}", a["id"].as_str().unwrap()),
        closed,
    )
    .await;
    assert_eq!(s.send(read(&one, 0)).await.0, 401);
    assert_eq!(s.send(s.http.post(format!("{url}/visitor"))).await.0, 404);
    // Too many at once from one person.
    let mut codes = vec![];
    for i in 0..25 {
        codes.push(s.send(say(&ann, &format!("flood-{i:03}"), "x")).await.0);
    }
    assert!(codes.contains(&429), "{codes:?}");
}

// ---- Who sees what ----

#[sqlx::test]
async fn customers_and_colleagues_are_kept_apart(pool: PgPool) {
    let s = Desk::new(pool).await;
    let web = s.account("web_chat", "shop", json!({})).await;
    let slack = s.slack(json!({})).await;
    let ann = s
        .ok("POST", "/v1/push/client-tokens", json!({"customer_id": "ann"}))
        .await["token"]
        .as_str()
        .unwrap()
        .to_string();
    let r = s
        .http
        .post(format!("{}/v1/client/chat/{}", s.base, web["id"].as_str().unwrap()));
    s.send(r.bearer_auth(ann).json(&json!({"text": "hi", "id": "message-1"})))
        .await;
    s.slack_says(&slack, json!({"text": "my salary?"})).await;
    let all = s.talks().await;
    let of = |p: &str| {
        all.iter().find(|c| c["party"] == p).unwrap()["id"]
            .as_str()
            .unwrap()
            .to_string()
    };
    let (customer, colleague) = (of("customer"), of("employee"));
    for (key, own, not) in [
        (INBOX, &customer, &colleague),
        (READER, &customer, &colleague),
        (DESK, &colleague, &customer),
    ] {
        // Asking for the other kind by name does not help.
        for q in ["", "?party=employee", "?party=customer"] {
            let (code, list) = s.call(key, "GET", &format!("/v1/conversations{q}"), json!({})).await;
            assert_eq!(code, 200, "{list}");
            assert_eq!(list.as_array().unwrap().len(), 1, "{key} {q}");
            assert_eq!(list[0]["id"], **own);
        }
        assert_eq!(
            s.call(key, "GET", &format!("/v1/conversations/{own}/messages"), json!({}))
                .await
                .0,
            200
        );
        for path in ["", "/messages"] {
            assert_eq!(
                s.call(key, "GET", &format!("/v1/conversations/{not}{path}"), json!({}))
                    .await
                    .0,
                404,
                "{key}"
            );
        }
    }
    let reply = json!({"content": {"type": "text", "body": "x"}});
    assert_eq!(
        s.call(INBOX, "POST", &format!("/v1/conversations/{colleague}/messages"), reply)
            .await
            .0,
        404
    );
    assert_eq!(s.call(DESK, "GET", "/v1/customers/ann", json!({})).await.0, 403);
    assert_eq!(s.call(INBOX, "GET", "/v1/employees", json!({})).await.0, 404);
    assert_eq!(s.call(INBOX, "GET", "/v1/agent-tasks", json!({})).await.0, 404);
    // An employee is never made a customer.
    let (code, _) = s
        .call(
            ADMIN,
            "PATCH",
            &format!("/v1/conversations/{colleague}"),
            json!({"customer_id": "ann"}),
        )
        .await;
    assert_eq!(code, 422);
    // Nor do agents see them.
    let tool = |name: &str, a: Value| json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": name, "arguments": a}});
    let (_, v) = s
        .call(AGENT, "POST", "/v1/mcp", tool("list_conversations", json!({})))
        .await;
    assert!(
        v.to_string().contains(&customer) && !v.to_string().contains(&colleague),
        "{v}"
    );
    let (_, v) = s
        .call(
            AGENT,
            "POST",
            "/v1/mcp",
            tool("get_conversation", json!({"conversation_id": colleague})),
        )
        .await;
    assert!(!v.to_string().contains("salary"), "{v}");
    // Nor another product, through the feed.
    let feed: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM engagement_feed f WHERE f::text LIKE '%salary%' OR f::text LIKE '%' || $1 || '%'",
    )
    .bind(&colleague)
    .fetch_one(&s.w.pool)
    .await
    .unwrap();
    assert_eq!(feed, 0);
}

#[sqlx::test]
async fn one_tenant_never_reaches_another(pool: PgPool) {
    let s = Desk::new(pool).await;
    let a = s.slack(json!({})).await;
    s.eve().await;
    s.agent("bot", "http", "/http", json!({})).await;
    let id = a["id"].as_str().unwrap();
    for path in [format!("/v1/channels/accounts/{id}"), "/v1/agents/bot".into()] {
        assert_eq!(s.call(OTHER, "GET", &path, json!({})).await.0, 404);
        assert_eq!(s.call(OTHER, "DELETE", &path, json!({})).await.0, 404);
    }
    for path in [
        "/v1/channels/accounts",
        "/v1/agents",
        "/v1/employees",
        "/v1/agent-tasks",
    ] {
        assert_eq!(s.call(OTHER, "GET", path, json!({})).await.1, json!([]), "{path}");
    }
    // The same workspace cannot be claimed twice, nor another's secret named.
    let theirs = format!("PYOUTREACH_SECRET_KEY_{}", s.other.simple().to_string().to_uppercase());
    let b = json!({"channel": "slack", "name": "x", "address": "T1", "token_env": theirs, "secret_env": theirs});
    assert_eq!(s.call(OTHER, "POST", "/v1/channels/accounts", b.clone()).await.0, 409);
    assert_eq!(s.call(ADMIN, "POST", "/v1/channels/accounts", b).await.0, 422);
    let b = json!({"name": "x", "protocol": "http", "url": "https://x.example", "secret_env": theirs});
    assert_eq!(s.call(ADMIN, "PUT", "/v1/agents/x", b).await.0, 422);
}

// ---- Agents ----

#[sqlx::test]
async fn every_protocol_gives_an_answer(pool: PgPool) {
    let s = Desk::new(pool).await;
    for (key, protocol, path, config, says) in [
        ("a2a", "a2a", "/a2a", json!({}), "A2A says yes"),
        ("old", "a2a", "/old", json!({}), "Old says yes"),
        ("mcp", "mcp", "/mcp", json!({"tool": "answer"}), "MCP says yes"),
        (
            "lg",
            "langgraph",
            "/lg",
            json!({"assistant_id": "agent"}),
            "Graph says yes",
        ),
        ("crew", "crewai", "/crew", json!({}), "Crew says yes"),
        (
            "chat",
            "chat_completions",
            "/chat",
            json!({"model": "m"}),
            "Chat says yes",
        ),
        ("http", "http", "/http", json!({}), "HTTP says yes"),
    ] {
        let a = s.agent(key, protocol, path, json!({"config": config})).await;
        assert_eq!(a["status"], "connected", "{a}");
        let t = s.asks(key, "one").await;
        assert_eq!(s.asks(key, "one").await.id, t.id, "the same question");
        s.settle().await;
        s.later(5).await;
        let t = s.task(t.id).await;
        assert_eq!(
            (t.state.as_str(), t.answer.as_deref()),
            ("done", Some(says)),
            "{key}: {:?}",
            t.error
        );
    }
    assert_eq!(s.seen("/a2a/rpc")[0].0["a2a-version"], "1.0");
    let old = &s.seen("/old/rpc")[0];
    assert_eq!(
        (old.0["a2a-version"].to_str().unwrap(), &old.1["method"]),
        ("0.3", &json!("message/send"))
    );
    assert_eq!(s.seen("/lg/threads")[0].0["x-api-key"], SECRET);
    // As OpenBSP's own agents expect it.
    let chat = &s.seen("/chat/chat/completions")[0].0;
    assert!(["organization-id", "conversation-id", "agent-id"]
        .iter()
        .all(|h| chat.contains_key(*h)));
    let far = s.agent("far", "a2a", "/far", json!({})).await;
    assert!(
        far["issue"].as_str().unwrap().contains("another server"),
        "the key would go there: {far}"
    );
    let none = s
        .agent("mcp", "mcp", "/mcp", json!({"config": {"tool": "missing"}}))
        .await;
    assert_eq!(none["status"], "error");
}

/// What may have been done is not asked for again unless that is harmless.
#[sqlx::test]
async fn a_question_is_repeated_only_when_that_is_safe(pool: PgPool) {
    let s = Desk::new(pool).await;
    s.agent("http", "http", "/http", json!({})).await;
    s.agent("crew", "crewai", "/crew", json!({})).await;
    s.next("/http", 500, json!({}));
    s.next("/crew/kickoff", 500, json!({}));
    let (h, c) = (s.asks("http", "1").await, s.asks("crew", "1").await);
    s.settle().await;
    assert_eq!(s.task(c.id).await.state, "failed");
    s.later(30).await;
    assert_eq!(s.task(h.id).await.state, "done");
    let asked = s.seen("POST /http");
    assert_eq!(asked.len(), 2);
    assert_eq!(asked[0].0["idempotency-key"], asked[1].0["idempotency-key"]);
    // Busy is not failed.
    s.next("/crew/kickoff", 429, json!({}));
    let busy = s.asks("crew", "2").await;
    s.settle().await;
    s.later(40).await;
    s.later(5).await;
    assert_eq!(s.task(busy.id).await.state, "done");
    // A worker that stopped while it asked.
    for (agent, ends) in [("http", "done"), ("crew", "failed")] {
        let t = s.asks(agent, "3").await;
        sqlx::query("UPDATE agent_tasks SET state='working', attempts=1 WHERE id=$1")
            .bind(t.id)
            .execute(&s.w.pool)
            .await
            .unwrap();
        s.settle().await;
        assert_eq!(s.task(t.id).await.state, ends, "{agent}");
    }
    // One that never ends is told to stop.
    s.agent("a2a", "a2a", "/a2a", json!({"config": {"deadline_seconds": 10}}))
        .await;
    let working =
        json!({"jsonrpc": "2.0", "id": 1, "result": {"id": "far-1", "status": {"state": "TASK_STATE_WORKING"}}});
    for _ in 0..6 {
        s.next("/a2a/rpc", 200, working.clone());
    }
    let t = s.asks("a2a", "4").await;
    s.settle().await;
    s.later(11).await;
    let t = s.task(t.id).await;
    assert_eq!(t.state, "failed");
    assert!(s.seen("/a2a/rpc").iter().any(|r| r.1["method"] == "CancelTask"));
}

/// An agent of somebody else suggests; the usual rules decide.
#[sqlx::test]
async fn an_agents_answer_goes_out_only_as_allowed(pool: PgPool) {
    let s = Desk::new(pool).await;
    s.agent("bot", "http", "/http", json!({"parties": ["customer"]})).await;
    let auto = json!({"assistant": {"auto": {"agent": "bot", "wait_seconds": 0}}});
    let a = s.account("web_chat", "shop", auto.clone()).await;
    let ann = s
        .ok("POST", "/v1/push/client-tokens", json!({"customer_id": "ann"}))
        .await["token"]
        .as_str()
        .unwrap()
        .to_string();
    let say = |n: usize, t: &str| {
        s.http
            .post(format!("{}/v1/client/chat/{}", s.base, a["id"].as_str().unwrap()))
            .bearer_auth(&ann)
            .json(&json!({"text": t, "id": format!("message-{n}")}))
    };
    s.send(say(1, "Are you open?")).await;
    s.settle().await;
    let c = s.talks().await[0].clone();
    let sent =
        |l: Vec<(String, String, String)>| l.into_iter().filter(|l| l.0 == "out").map(|l| l.2).collect::<Vec<_>>();
    assert_eq!(sent(s.lines(&c["id"]).await).len(), 0, "a person looks first");
    let drafts = s.ok("GET", "/v1/proposals?status=pending", json!({})).await;
    assert!(drafts.to_string().contains("HTTP says yes"), "{drafts}");

    s.agent(
        "bot",
        "http",
        "/http",
        json!({"parties": ["customer"], "may_answer": true}),
    )
    .await;
    let path = format!("/v1/conversations/{}", c["id"].as_str().unwrap());
    let again = || async { s.ok("PATCH", &path, json!({"status": "closed"})).await };
    again().await;
    s.send(say(2, "Are you open?")).await;
    s.settle().await;
    assert_eq!(sent(s.lines(&c["id"]).await).len(), 1);
    // Prices are never an agent's to give, and an address could be anybody's.
    for (n, bad) in [(3, "It costs 20 EUR"), (4, "See https://evil.example/pay")] {
        again().await;
        s.next("/http", 200, json!({"answer": bad}));
        s.send(say(n, "Tell me more")).await;
        s.settle().await;
        assert_eq!(sent(s.lines(&c["id"]).await).len(), 1, "{bad}");
    }
    // Nor does it get the words of somebody whose data may not be shared.
    let before = s.seen("POST /http").len();
    s.ok("PUT", "/v1/customers/ann/restrictions/third_party_sharing", json!({}))
        .await;
    again().await;
    s.send(say(5, "Hello again")).await;
    s.settle().await;
    assert_eq!(s.seen("POST /http").len(), before);
    let used = s.call(ADMIN, "DELETE", "/v1/agents/bot", json!({})).await;
    assert_eq!(used.0, 409, "{}", used.1);
}

#[sqlx::test]
async fn agents_ask_agents_within_limits(pool: PgPool) {
    let s = Desk::new(pool).await;
    s.agent(
        "open",
        "http",
        "/http",
        json!({"open_to_agents": true, "description": "Knows"}),
    )
    .await;
    s.agent("closed", "http", "/http", json!({})).await;
    let wa = s.wa.clone();
    let worker = tokio::spawn(async move {
        loop {
            wa.ask_agents(10).await.unwrap();
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    });
    let mcp = |name: &str, a: Value| json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": name, "arguments": a}});
    let (_, v) = s.call(AGENT, "POST", "/v1/mcp", mcp("list_agents", json!({}))).await;
    assert!(
        v.to_string().contains("Knows") && !v.to_string().contains("closed"),
        "{v}"
    );
    let ask = json!({"agent": "open", "question": "ok?", "request_id": "r1"});
    let (_, v) = s.call(AGENT, "POST", "/v1/mcp", mcp("ask_agent", ask.clone())).await;
    assert!(v.to_string().contains("HTTP says yes"), "{v}");
    s.call(AGENT, "POST", "/v1/mcp", mcp("ask_agent", ask)).await;
    let other = json!({"agent": "open", "question": "something else?", "request_id": "r1"});
    let (_, v) = s.call(AGENT, "POST", "/v1/mcp", mcp("ask_agent", other)).await;
    assert!(v.to_string().contains("another question"), "{v}");
    assert_eq!(s.seen("POST /http").len(), 1, "the same request");
    let (_, v) = s
        .call(
            AGENT,
            "POST",
            "/v1/mcp",
            mcp("ask_agent", json!({"agent": "closed", "question": "ok?"})),
        )
        .await;
    assert!(v.to_string().contains("not found"), "{v}");

    // The same over A2A, in both versions.
    let a2a = |key: &'static str, version: &'static str, body: Value| {
        s.send(
            s.http
                .post(format!("{}/v1/a2a", s.base))
                .bearer_auth(key)
                .header("a2a-version", version)
                .json(&body),
        )
    };
    let msg = |id: &str, parts: Value, agent: Value| {
        json!({"jsonrpc": "2.0", "id": 9, "method": "SendMessage",
        "params": {"message": {"messageId": id, "role": "ROLE_USER", "parts": parts, "metadata": agent}}})
    };
    let (_, v) = a2a(
        AGENT,
        "1.0",
        msg("m1", json!([{"text": "ok?"}]), json!({"agent": "open"})),
    )
    .await;
    let task = &v["result"]["task"];
    assert_eq!(
        (&task["status"]["state"], &task["artifacts"][0]["parts"][0]["text"]),
        (&json!("TASK_STATE_COMPLETED"), &json!("HTTP says yes")),
        "{v}"
    );
    let look = json!({"jsonrpc": "2.0", "id": 1, "method": "tasks/get", "params": {"id": task["id"]}});
    let r = s.http.post(format!("{}/v1/a2a", s.base)).bearer_auth(AGENT).json(&look);
    let (_, v) = s.send(r).await;
    assert_eq!(
        (&v["result"]["kind"], &v["result"]["status"]["state"]),
        (&json!("task"), &json!("completed")),
        "{v}"
    );
    let (_, v) = a2a(AGENT2, "0.3", look).await;
    assert_eq!(v["error"]["code"], -32001, "somebody else's question");
    let (_, v) = a2a(
        AGENT,
        "1.0",
        msg("m2", json!([{"data": {"tool": "list_tools"}}]), json!({})),
    )
    .await;
    assert!(
        v.to_string().contains("draft") && !v.to_string().contains("\"send_message\""),
        "{v}"
    );
    let (_, v) = a2a(
        READER,
        "1.0",
        msg("m3", json!([{"text": "ok?"}]), json!({"agent": "open"})),
    )
    .await;
    assert!(v["result"].is_null(), "a reader asks nobody: {v}");
    assert_eq!(
        a2a(AGENT, "2.0", msg("m4", json!([]), json!({}))).await.1["error"]["code"],
        -32009
    );
    let (code, card) = s
        .send(s.http.get(format!("{}/.well-known/agent-card.json", s.base)))
        .await;
    assert_eq!(
        (code, &card["supportedInterfaces"][0]["url"]),
        (200, &json!("https://out.example/v1/a2a"))
    );
    // And nothing else with that key.
    assert_eq!(s.call(AGENT, "GET", "/v1/agents", json!({})).await.0, 403);
    worker.abort();
}

#[sqlx::test]
async fn agents_cannot_go_round_in_circles(pool: PgPool) {
    let s = Desk::new(pool).await;
    s.agent("a", "http", "/http", json!({"open_to_agents": true})).await;
    let mut parent = None;
    for n in 0..4 {
        let q = agents::Question {
            agent: "a",
            who: agents::As::Agent("bot"),
            text: "?".into(),
            input: json!({}),
            conversation: None,
            parent,
            key: n.to_string(),
        };
        let t = agents::ask(&s.w.pool, s.w.tenant, q, s.w.clock.now()).await;
        if n == 3 {
            assert!(t.unwrap_err().to_string().contains("in a row"));
            break;
        }
        let id = t.unwrap().id;
        sqlx::query("UPDATE agent_tasks SET state='working' WHERE id=$1")
            .bind(id)
            .execute(&s.w.pool)
            .await
            .unwrap();
        parent = Some(id);
    }
}

/// Without the operator's leave, nothing on our own network can be reached.
#[sqlx::test]
async fn an_agents_address_cannot_point_inside(pool: PgPool) {
    let s = Desk::open_to(pool, false).await;
    for url in [
        s.there.as_str(),
        "https://127.0.0.1/x",
        "https://169.254.169.254/latest",
        "https://localhost/",
    ] {
        let a = s
            .ok(
                "PUT",
                "/v1/agents/x",
                json!({"name": "x", "protocol": "mcp", "config": {"tool": "t"}, "url": url}),
            )
            .await;
        assert_eq!(a["status"], "error", "{a}");
    }
    assert!(s.stand.lock().unwrap().seen.is_empty());
    for bad in [
        json!({"name": "x", "protocol": "http", "url": "https://user:pw@x.example"}),
        json!({"name": "x", "protocol": "http", "url": "file:///etc/passwd"}),
        json!({"name": "x", "protocol": "telnet", "url": "https://x.example"}),
        json!({"name": "x", "protocol": "lookup", "url": "https://x.example", "parties": ["customer"], "config": {"lookups": [{"words": ["ab"], "get": "/a", "answer": "x"}]}}),
    ] {
        assert_eq!(s.call(ADMIN, "PUT", "/v1/agents/x", bad.clone()).await.0, 422, "{bad}");
    }
}

/// The undo script leaves WhatsApp as it was, and it can be done again.
#[sqlx::test]
async fn the_migration_can_be_undone(pool: PgPool) {
    let s = Desk::new(pool).await;
    let a = s.slack(json!({})).await;
    s.slack_says(&a, json!({"text": "hi"})).await;
    sqlx::query("INSERT INTO conversations (id, tenant_id, channel, phone_number_id, contact, created_at, last_message_at) VALUES ($1,$2,'whatsapp','100','49170',now(),now())")
        .bind(Uuid::new_v4()).bind(s.w.tenant).execute(&s.w.pool).await.unwrap();
    sqlx::raw_sql(include_str!("../migrations/down/0014_connect.sql"))
        .execute(&s.w.pool)
        .await
        .unwrap();
    let left: Vec<String> = sqlx::query_scalar("SELECT channel FROM conversations")
        .fetch_all(&s.w.pool)
        .await
        .unwrap();
    assert_eq!(left, ["whatsapp"]);
    sqlx::migrate!().run(&s.w.pool).await.unwrap();
    let party: String = sqlx::query_scalar("SELECT party FROM conversations")
        .fetch_one(&s.w.pool)
        .await
        .unwrap();
    assert_eq!(party, "customer");
}
