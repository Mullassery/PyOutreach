//! What each channel wants. An adapter checks that a report is genuine, says
//! what it reports, and sends. It decides nothing.

use std::time::{Duration, Instant};

use async_trait::async_trait;
use axum::http::HeaderMap;
use chrono::{DateTime, TimeZone, Utc};
use hmac::{Hmac, Mac};
use serde_json::{json, Value};
use sha2::Sha256;
use sqlx::PgPool;

use super::channels::Account;
use super::{done, refused_us, Connect};
use crate::channels::{Failure, MediaKind, Outgoing};
use crate::outbox::SendError;
use crate::vault;

/// Something somebody wrote.
#[derive(Debug, Clone, Default)]
pub struct Heard {
    /// The channel's id of the message.
    pub id: String,
    /// One conversation per key: a person, or a person in one thread.
    pub key: String,
    /// Where an answer goes. `person` is who wrote; `public` that others read it too.
    pub thread: Value,
    pub name: Option<String>,
    pub at: DateTime<Utc>,
    pub kind: String,
    pub body: String,
    pub data: Value,
    /// The message it answers.
    pub about: Option<String>,
    /// It may not be answered.
    pub silent: bool,
}

#[derive(Debug)]
pub enum News {
    Heard(Heard),
    /// Sent from this account: by us, or in the channel's own app.
    Said(Heard),
    Read(String, DateTime<Utc>),
    /// They took it back.
    Gone(String),
}

#[derive(Debug)]
pub enum Hook {
    /// Not from the channel.
    Refused,
    /// It wants to hear exactly this.
    Answer(Value),
    News(Vec<News>),
}

pub struct Cx<'a> {
    pub connect: &'a Connect,
    pub pool: &'a PgPool,
    pub now: DateTime<Utc>,
}

#[derive(Debug, Default)]
pub struct Person {
    pub name: Option<String>,
    pub email: Option<String>,
}

#[async_trait]
pub trait Adapter: Send + Sync {
    /// The settings this channel cannot do without.
    fn needs(&self) -> &'static [&'static str];
    /// How long after they wrote one may answer. `None`: always.
    fn window(&self) -> Option<chrono::Duration> {
        None
    }
    fn longest(&self) -> usize;
    /// What it can send besides text.
    fn takes(&self, _: &Outgoing) -> bool {
        false
    }
    async fn hook(&self, cx: &Cx<'_>, a: &Account, headers: &HeaderMap, body: &[u8]) -> Result<Hook, String>;
    /// Returns the channel's id of the message.
    async fn send(
        &self,
        cx: &Cx<'_>,
        a: &Account,
        thread: &Value,
        o: &Outgoing,
        about: Option<&str>,
    ) -> Result<String, Failure>;
    /// Whether our side works. Returns what the account is called there.
    async fn check(&self, cx: &Cx<'_>, a: &Account) -> Result<Option<String>, Failure>;
    async fn person(&self, _: &Cx<'_>, _: &Account, _thread: &Value) -> Result<Person, Failure> {
        Ok(Person::default())
    }
}

pub fn of(channel: &str) -> Option<&'static dyn Adapter> {
    Some(match channel {
        "web_chat" => &WebChat,
        "instagram" => &Instagram,
        "tiktok" => &TikTok,
        "slack" => &Slack,
        "teams" => &Teams,
        _ => return None,
    })
}

fn rejected(why: impl Into<String>) -> Failure {
    SendError::Rejected(why.into()).into()
}
fn unset(why: String) -> Failure {
    refused_us(why)
}
fn no_id() -> Failure {
    SendError::NoAnswer("it answered without the message's id".into()).into()
}

/// Compared without telling how much of it was right.
fn signed(secret: &str, text: &[&[u8]], hex_mac: &str) -> bool {
    let Ok(given) = hex::decode(hex_mac.trim()) else {
        return false;
    };
    let mut m = <Hmac<Sha256> as Mac>::new_from_slice(secret.as_bytes()).expect("HMAC accepts any key length");
    text.iter().for_each(|t| m.update(t));
    m.verify_slice(&given).is_ok()
}
fn header<'a>(h: &'a HeaderMap, name: &str) -> &'a str {
    h.get(name).and_then(|v| v.to_str().ok()).unwrap_or_default()
}
/// An old report sent again by somebody who saw it is not genuine.
fn recent(seconds: &str, now: DateTime<Utc>) -> bool {
    seconds.parse::<i64>().is_ok_and(|t| (now.timestamp() - t).abs() <= 300)
}
fn text(v: &Value) -> Option<String> {
    v.as_str().filter(|s| !s.is_empty()).map(String::from)
}
fn cut(s: String) -> String {
    s.chars().take(200).collect()
}
fn millis(v: &Value, now: DateTime<Utc>) -> DateTime<Utc> {
    // Nobody writes in the future.
    let at = v.as_i64().and_then(|t| Utc.timestamp_millis_opt(t).single());
    at.unwrap_or(now).min(now)
}
fn read(body: &[u8]) -> Result<Value, String> {
    serde_json::from_slice(&crate::channels::inbound::storable(body)).map_err(|_| "not JSON".into())
}

// ---- Chat on a website or in an app ----

/// The page asks for new messages itself, so sending is only keeping it.
struct WebChat;

#[async_trait]
impl Adapter for WebChat {
    fn needs(&self) -> &'static [&'static str] {
        &[]
    }
    fn longest(&self) -> usize {
        4096
    }
    fn takes(&self, o: &Outgoing) -> bool {
        matches!(o, Outgoing::Buttons { .. } | Outgoing::Link { .. })
    }
    async fn hook(&self, _: &Cx<'_>, _: &Account, _: &HeaderMap, _: &[u8]) -> Result<Hook, String> {
        Ok(Hook::Refused)
    }
    async fn send(&self, _: &Cx<'_>, _: &Account, _: &Value, _: &Outgoing, _: Option<&str>) -> Result<String, Failure> {
        Ok(uuid::Uuid::new_v4().to_string())
    }
    async fn check(&self, _: &Cx<'_>, _: &Account) -> Result<Option<String>, Failure> {
        Ok(None)
    }
}

// ---- Instagram ----

struct Instagram;
const INSTAGRAM: &str = "https://graph.instagram.com/v23.0";

#[async_trait]
impl Adapter for Instagram {
    fn needs(&self) -> &'static [&'static str] {
        &["token_env", "secret_env", "verify_token_env"]
    }
    fn window(&self) -> Option<chrono::Duration> {
        Some(chrono::Duration::hours(24))
    }
    fn longest(&self) -> usize {
        1000
    }
    fn takes(&self, o: &Outgoing) -> bool {
        matches!(o, Outgoing::Media { link: Some(_), caption: None, media, .. } if *media != MediaKind::Document)
    }
    async fn hook(&self, cx: &Cx<'_>, a: &Account, h: &HeaderMap, body: &[u8]) -> Result<Hook, String> {
        let given = header(h, "x-hub-signature-256")
            .strip_prefix("sha256=")
            .unwrap_or_default();
        if !signed(&a.secret()?, &[body], given) {
            return Ok(Hook::Refused);
        }
        let v = read(body)?;
        let mut news = vec![];
        for e in v["entry"].as_array().into_iter().flatten() {
            let changes = e["changes"].as_array().into_iter().flatten().map(|c| &c["value"]);
            for m in e["messaging"].as_array().into_iter().flatten().chain(changes) {
                let (from, to) = (text(&m["sender"]["id"]), text(&m["recipient"]["id"]));
                let ours = from.as_deref() == Some(&a.address);
                // One app can serve many accounts, each with its own address here.
                if !ours && to.as_deref() != Some(&a.address) {
                    continue;
                }
                let Some(person) = (if ours { to } else { from }) else {
                    continue;
                };
                let at = millis(&m["timestamp"], cx.now);
                if let Some(id) = text(&m["read"]["mid"]) {
                    news.push(News::Read(id, at));
                    continue;
                }
                let (w, p) = (&m["message"], &m["postback"]);
                let Some(id) = text(&w["mid"]).or_else(|| text(&p["mid"])) else {
                    continue;
                };
                if w["is_deleted"] == true {
                    news.push(News::Gone(id));
                    continue;
                }
                let file = &w["attachments"][0];
                let (kind, body) = match (text(&w["text"]), text(&p["title"]), file["type"].as_str()) {
                    (_, Some(t), _) => ("button".to_string(), t),
                    (Some(t), ..) => ("text".into(), t),
                    (None, _, Some(k)) => (k.to_string(), String::new()),
                    _ => ("unsupported".into(), String::new()),
                };
                let heard = Heard {
                    id,
                    key: person.clone(),
                    thread: json!({"person": person}),
                    at,
                    kind,
                    body,
                    data: json!({"attachments": w["attachments"], "payload": p["payload"], "referral": m["referral"]}),
                    about: text(&w["reply_to"]["mid"]),
                    ..Heard::default()
                };
                news.push(match ours || w["is_echo"] == true {
                    true => News::Said(heard),
                    false => News::Heard(heard),
                });
            }
        }
        Ok(Hook::News(news))
    }
    async fn send(
        &self,
        cx: &Cx<'_>,
        a: &Account,
        thread: &Value,
        o: &Outgoing,
        about: Option<&str>,
    ) -> Result<String, Failure> {
        let message = match o {
            Outgoing::Media { media, link, .. } => {
                json!({"attachment": {"type": media.as_str(), "payload": {"url": link}}})
            }
            _ => json!({"text": words(o)?}),
        };
        let mut body = json!({"recipient": {"id": thread["person"]}, "message": message});
        if let Some(about) = about {
            body["reply_to"] = json!({"mid": about});
        }
        let base = cx.connect.base("instagram", INSTAGRAM);
        let r = cx.connect.http()?.post(format!("{base}/{}/messages", a.address));
        let r = r.bearer_auth(a.token().map_err(unset)?).json(&body);
        let v = done(r).await.map_err(graph)?.json();
        text(&v["message_id"]).ok_or_else(no_id)
    }
    async fn check(&self, cx: &Cx<'_>, a: &Account) -> Result<Option<String>, Failure> {
        a.secret().and(a.verify_token()).map_err(unset)?;
        let base = cx.connect.base("instagram", INSTAGRAM);
        let r = cx.connect.http()?.get(format!("{base}/me?fields=user_id,username"));
        let v = done(r.bearer_auth(a.token().map_err(unset)?))
            .await
            .map_err(graph)?
            .json();
        if [&v["user_id"], &v["id"]].iter().all(|i| i.as_str() != Some(&a.address)) {
            return Err(rejected(format!("the token is for another account: {}", v["user_id"])));
        }
        Ok(text(&v["username"]))
    }
}
/// Meta answers 400 with code 190 when the token is no good.
fn graph(f: Failure) -> Failure {
    match &f.kind {
        SendError::Rejected(t) if t.to_lowercase().contains("access token") => refused_us(t.clone()),
        _ => f,
    }
}

// ---- TikTok ----

struct TikTok;
const TIKTOK: &str = "https://business-api.tiktok.com/open_api/v1.3";

impl TikTok {
    /// It answers 200 to nearly everything, with a code that says what it means.
    async fn call(r: reqwest::RequestBuilder) -> Result<Value, Failure> {
        let v = done(r).await?.json();
        let why = format!("{} (code {})", v["message"].as_str().unwrap_or("no reason"), v["code"]);
        match v["code"].as_i64() {
            Some(0) => Ok(v["data"].clone()),
            Some(40016 | 40100 | 40132 | 40133) => Err(Failure {
                hold: Some(chrono::Duration::seconds(60)),
                ..SendError::NotAccepted(why).into()
            }),
            Some(40105) => Err(refused_us(why)),
            Some(_) => Err(rejected(why)),
            None => Err(SendError::NoAnswer("it answered something unreadable".into()).into()),
        }
    }

    /// Tokens last a day, and getting a new one can use up the old one's
    /// refresh token. So one at a time, and what comes back is kept at once.
    async fn token(cx: &Cx<'_>, a: &Account) -> Result<String, Failure> {
        let trouble = |e: sqlx::Error| Failure::from(SendError::NotAccepted(e.to_string()));
        let purpose = format!("tiktok {}", a.id);
        let mut tx = cx.pool.begin().await.map_err(trouble)?;
        let (sealed, until): (Option<String>, Option<DateTime<Utc>>) =
            sqlx::query_as("SELECT token_sealed, token_expires_at FROM channel_accounts WHERE id=$1 FOR UPDATE")
                .bind(a.id)
                .fetch_one(&mut *tx)
                .await
                .map_err(trouble)?;
        let kept: Value = match &sealed {
            Some(s) => serde_json::from_str(&vault::open(&purpose, s).map_err(unset)?).unwrap_or_default(),
            None => json!({}),
        };
        if let Some(t) =
            text(&kept["access"]).filter(|_| until.is_some_and(|u| u > cx.now + chrono::Duration::minutes(2)))
        {
            return Ok(t);
        }
        // Fails before anything is used up.
        vault::check().map_err(unset)?;
        let refresh = match text(&kept["refresh"]) {
            Some(r) => r,
            None => a.token().map_err(unset)?,
        };
        let base = cx.connect.base("tiktok", TIKTOK);
        let r = cx.connect.http()?.post(format!("{base}/tt_user/oauth2/refresh_token/"));
        let v = Self::call(r.json(
            &json!({"client_id": a.config.app_id, "client_secret": a.secret().map_err(unset)?,
            "grant_type": "refresh_token", "refresh_token": refresh}),
        ))
        .await
        .map_err(|f| match f.kind {
            SendError::Rejected(t) => refused_us(t),
            _ => f,
        })?;
        let access = text(&v["access_token"]).ok_or_else(|| rejected("TikTok gave no token"))?;
        let next = text(&v["refresh_token"]).unwrap_or(refresh);
        let sealed = vault::seal(&purpose, &json!({"access": access, "refresh": next}).to_string()).map_err(unset)?;
        sqlx::query("UPDATE channel_accounts SET token_sealed=$2, token_expires_at=$3 WHERE id=$1")
            .bind(a.id)
            .bind(sealed)
            .bind(cx.now + chrono::Duration::seconds(v["expires_in"].as_i64().unwrap_or(3600)))
            .execute(&mut *tx)
            .await
            .map_err(trouble)?;
        tx.commit().await.map_err(trouble)?;
        Ok(access)
    }
}

/// Ids of 19 digits do not survive being read as numbers.
fn whole(v: &Value) -> Option<String> {
    text(v).or_else(|| v.as_u64().map(|n| n.to_string()))
}

#[async_trait]
impl Adapter for TikTok {
    fn needs(&self) -> &'static [&'static str] {
        &["token_env", "secret_env", "app_id"]
    }
    fn window(&self) -> Option<chrono::Duration> {
        // TikTok also refuses by itself what comes too late or too often.
        Some(chrono::Duration::hours(24))
    }
    fn longest(&self) -> usize {
        1000
    }
    async fn hook(&self, cx: &Cx<'_>, a: &Account, h: &HeaderMap, body: &[u8]) -> Result<Hook, String> {
        let parts: Vec<(&str, &str)> = header(h, "tiktok-signature")
            .split(',')
            .filter_map(|p| p.trim().split_once('='))
            .collect();
        let at = parts.iter().find(|p| p.0 == "t").map_or("", |p| p.1);
        let secret = a.secret()?;
        let genuine = recent(at, cx.now)
            && parts
                .iter()
                .any(|p| p.0 == "s" && signed(&secret, &[at.as_bytes(), b".", body], p.1));
        if !genuine {
            return Ok(Hook::Refused);
        }
        let v = read(body)?;
        let event = v["event"].as_str().unwrap_or_default();
        if v["user_openid"].as_str() != Some(&a.address) || !event.starts_with("im_") {
            return Ok(Hook::News(vec![]));
        }
        let m: Value = match v["content"].as_str() {
            Some(s) => read(s.as_bytes())?,
            None => v["content"].clone(),
        };
        let ours = event == "im_send_msg";
        let peer = if ours { &m["to_user"] } else { &m["from_user"] };
        let private = peer["role"]
            .as_str()
            .is_some_and(|r| r.eq_ignore_ascii_case("personal_account"));
        let person = text(&peer["id"])
            .filter(|_| private)
            .or_else(|| text(&m["unique_identifier"]));
        let (Some(person), Some(conversation)) = (person, text(&m["conversation_id"])) else {
            return Ok(Hook::News(vec![]));
        };
        let at = match m["timestamp"].is_i64() {
            true => millis(&m["timestamp"], cx.now),
            false => millis(&json!(v["create_time"].as_i64().map(|t| t * 1000)), cx.now),
        };
        // It says that somebody in Europe wrote, but not what.
        let hidden = event == "im_receive_msg_eu";
        let kind = m["type"].as_str().unwrap_or("unsupported").to_lowercase();
        let heard = Heard {
            id: whole(&m["message_id"]).unwrap_or_else(|| format!("{conversation}#{}", at.timestamp_millis())),
            key: person.clone(),
            thread: json!({"person": person, "conversation": conversation}),
            name: text(if ours { &m["to"] } else { &m["from"] }).map(cut),
            at,
            body: text(&m["text"]["body"]).unwrap_or_default(),
            kind: if hidden { "unsupported".into() } else { kind },
            data: json!({"image": m["image"], "video": m["video"]}),
            about: whole(&m["referenced_message_info"]["referenced_message_id"]),
            silent: hidden,
        };
        Ok(Hook::News(match (event, ours) {
            (_, true) => vec![News::Said(heard)],
            ("im_receive_msg" | "im_receive_msg_eu", _) => vec![News::Heard(heard)],
            _ => vec![],
        }))
    }
    async fn send(
        &self,
        cx: &Cx<'_>,
        a: &Account,
        thread: &Value,
        o: &Outgoing,
        about: Option<&str>,
    ) -> Result<String, Failure> {
        let token = Self::token(cx, a).await?;
        let mut body = json!({"business_id": a.address, "recipient_type": "CONVERSATION", "recipient": thread["conversation"],
            "message_type": "TEXT", "text": {"body": words(o)?}});
        if let Some(about) = about {
            body["referenced_message_info"] = json!({"referenced_message_id": about});
        }
        let base = cx.connect.base("tiktok", TIKTOK);
        let r = cx.connect.http()?.post(format!("{base}/business/message/send/"));
        let v = Self::call(r.header("access-token", token).json(&body)).await?;
        whole(&v["message"]["message_id"]).ok_or_else(no_id)
    }
    async fn check(&self, cx: &Cx<'_>, a: &Account) -> Result<Option<String>, Failure> {
        let token = Self::token(cx, a).await?;
        let base = cx.connect.base("tiktok", TIKTOK);
        let r = cx.connect.http()?.get(format!("{base}/business/get/"));
        let r = r.query(&[
            ("business_id", a.address.as_str()),
            ("fields", r#"["username","display_name"]"#),
        ]);
        let v = Self::call(r.header("access-token", token)).await?;
        Ok(text(&v["username"]).or_else(|| text(&v["display_name"])))
    }
}

// ---- Slack ----

struct Slack;
const SLACK: &str = "https://slack.com/api";

impl Slack {
    async fn call(r: reqwest::RequestBuilder, a: &Account) -> Result<Value, Failure> {
        let v = done(r.bearer_auth(a.token().map_err(unset)?)).await?.json();
        if v["ok"] == true {
            return Ok(v);
        }
        let why = v["error"].as_str().unwrap_or("no reason").to_string();
        Err(match why.as_str() {
            "invalid_auth" | "not_authed" | "token_revoked" | "token_expired" | "account_inactive"
            | "missing_scope" | "no_permission" => refused_us(why),
            "ratelimited" | "rate_limited" => Failure {
                hold: Some(chrono::Duration::seconds(30)),
                ..SendError::NotAccepted(why).into()
            },
            "internal_error" | "fatal_error" | "request_timeout" => SendError::NoAnswer(why).into(),
            _ => rejected(why),
        })
    }
}

/// `<@U1>` is a mention and `<!channel>` calls everybody. What we send is only
/// text, whoever wrote it.
fn slack_safe(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}
fn slack_text(s: &str) -> String {
    // The mention that called us is not part of the question.
    let mut s = s.trim();
    while let Some((_, after)) = s.strip_prefix("<@").and_then(|r| r.split_once('>')) {
        s = after.trim_start();
    }
    s.replace("&lt;", "<").replace("&gt;", ">").replace("&amp;", "&")
}

#[async_trait]
impl Adapter for Slack {
    fn needs(&self) -> &'static [&'static str] {
        &["token_env", "secret_env"]
    }
    fn longest(&self) -> usize {
        4000
    }
    async fn hook(&self, cx: &Cx<'_>, a: &Account, h: &HeaderMap, body: &[u8]) -> Result<Hook, String> {
        let at = header(h, "x-slack-request-timestamp");
        let given = header(h, "x-slack-signature").strip_prefix("v0=").unwrap_or_default();
        if !recent(at, cx.now) || !signed(&a.secret()?, &[b"v0:", at.as_bytes(), b":", body], given) {
            return Ok(Hook::Refused);
        }
        let v = read(body)?;
        if v["type"] == "url_verification" {
            return Ok(Hook::Answer(json!({"challenge": v["challenge"]})));
        }
        let e = &v["event"];
        // In a direct message, or when we are called by name. Not other bots,
        // ourselves, or changes to messages.
        let direct = e["type"] == "message" && e["channel_type"] == "im";
        let plain = e["subtype"].is_null() || e["subtype"] == "file_share";
        if v["team_id"].as_str() != Some(&a.address)
            || !(direct || e["type"] == "app_mention")
            || !plain
            || !e["bot_id"].is_null()
        {
            return Ok(Hook::News(vec![]));
        }
        // Channels can be shared with other companies.
        let elsewhere = [&e["user_team"], &e["source_team"]];
        if elsewhere.iter().any(|t| t.as_str().is_some_and(|t| t != a.address)) {
            return Ok(Hook::News(vec![]));
        }
        let (Some(person), Some(channel), Some(ts)) = (text(&e["user"]), text(&e["channel"]), text(&e["ts"])) else {
            return Ok(Hook::News(vec![]));
        };
        let thread = text(&e["thread_ts"]).unwrap_or_else(|| ts.clone());
        let seconds: f64 = ts.parse().unwrap_or(0.0);
        let body = slack_text(e["text"].as_str().unwrap_or_default());
        Ok(Hook::News(vec![News::Heard(Heard {
            id: format!("{channel}:{ts}"),
            key: if direct {
                person.clone()
            } else {
                format!("{person}@{channel}/{thread}")
            },
            thread: match direct {
                true => json!({"person": person, "channel": channel}),
                false => json!({"person": person, "channel": channel, "thread_ts": thread, "public": true}),
            },
            at: millis(&json!((seconds * 1000.0) as i64), cx.now),
            kind: if body.is_empty() { "file".into() } else { "text".into() },
            body,
            ..Heard::default()
        })]))
    }
    async fn send(
        &self,
        cx: &Cx<'_>,
        a: &Account,
        thread: &Value,
        o: &Outgoing,
        _: Option<&str>,
    ) -> Result<String, Failure> {
        let mut body = json!({"channel": thread["channel"], "text": slack_safe(&words(o)?), "unfurl_links": false, "unfurl_media": false});
        if thread["thread_ts"].is_string() {
            body["thread_ts"] = thread["thread_ts"].clone();
        }
        let base = cx.connect.base("slack", SLACK);
        let r = cx.connect.http()?.post(format!("{base}/chat.postMessage"));
        let v = Self::call(r.json(&body), a).await?;
        match (v["channel"].as_str(), v["ts"].as_str()) {
            (Some(c), Some(t)) => Ok(format!("{c}:{t}")),
            _ => Err(no_id()),
        }
    }
    async fn check(&self, cx: &Cx<'_>, a: &Account) -> Result<Option<String>, Failure> {
        a.secret().map_err(unset)?;
        let base = cx.connect.base("slack", SLACK);
        let v = Self::call(cx.connect.http()?.post(format!("{base}/auth.test")), a).await?;
        if v["team_id"].as_str() != Some(&a.address) {
            return Err(rejected(format!(
                "the token is for another workspace: {}",
                v["team_id"]
            )));
        }
        Ok(text(&v["team"]))
    }
    async fn person(&self, cx: &Cx<'_>, a: &Account, thread: &Value) -> Result<Person, Failure> {
        let base = cx.connect.base("slack", SLACK);
        let r = cx.connect.http()?.get(format!("{base}/users.info"));
        let v = Self::call(r.query(&[("user", thread["person"].as_str().unwrap_or_default())]), a).await?;
        let u = &v["user"];
        // A guest's address, or one nobody checked, says nothing about who it is.
        let own = u["is_restricted"] != true
            && u["is_ultra_restricted"] != true
            && u["is_stranger"] != true
            && u["is_email_confirmed"] != false
            && u["is_bot"] != true;
        Ok(Person {
            name: text(&u["profile"]["real_name"])
                .or_else(|| text(&u["real_name"]))
                .map(cut),
            email: text(&u["profile"]["email"]).filter(|_| own),
        })
    }
}

// ---- Microsoft Teams ----

struct Teams;
const TEAMS_ISSUER: &str = "https://api.botframework.com";
const TEAMS_KEYS: &str = "https://login.botframework.com/v1/.well-known/openidconfiguration";
const MICROSOFT: &str = "https://login.microsoftonline.com";

impl Teams {
    async fn keys(cx: &Cx<'_>, kid: &str) -> Result<Value, String> {
        let find = |v: &Value| {
            v["keys"]
                .as_array()
                .and_then(|k| k.iter().find(|k| k["kid"] == kid).cloned())
        };
        let mut kept = cx.connect.teams_keys.lock().await;
        if let Some((since, keys)) = &*kept {
            let found = find(keys).filter(|_| since.elapsed() < Duration::from_secs(86_400));
            // A name nobody knows must not make us ask each time.
            if found.is_some() || since.elapsed() < Duration::from_secs(300) {
                return found.ok_or_else(|| "signed with an unknown key".into());
            }
        }
        let http = cx.connect.http().map_err(|e| e.to_string())?;
        let about = done(http.get(cx.connect.base("teams_keys", TEAMS_KEYS)))
            .await
            .map_err(|e| e.to_string())?;
        let uri = text(&about.json()["jwks_uri"]).ok_or("Microsoft did not say where its keys are")?;
        let keys = done(http.get(uri)).await.map_err(|e| e.to_string())?.json();
        let found = find(&keys);
        *kept = Some((Instant::now(), keys));
        found.ok_or_else(|| "signed with an unknown key".into())
    }

    /// `false`: not from Microsoft, or not for us.
    async fn genuine(cx: &Cx<'_>, a: &Account, h: &HeaderMap, activity: &Value) -> Result<bool, String> {
        let Some(token) = header(h, "authorization").strip_prefix("Bearer ") else {
            return Ok(false);
        };
        let Ok(head) = jsonwebtoken::decode_header(token) else {
            return Ok(false);
        };
        let (jsonwebtoken::Algorithm::RS256, Some(kid)) = (head.alg, head.kid) else {
            return Ok(false);
        };
        let key = match Self::keys(cx, &kid).await {
            Ok(k) => k,
            Err(e) if e.contains("unknown key") => return Ok(false),
            Err(e) => return Err(e),
        };
        let endorsed = key["endorsements"]
            .as_array()
            .is_some_and(|e| e.iter().any(|e| e == "msteams"));
        let (Some(n), Some(e)) = (key["n"].as_str(), key["e"].as_str()) else {
            return Ok(false);
        };
        let key = jsonwebtoken::DecodingKey::from_rsa_components(n, e).map_err(|e| e.to_string())?;
        let mut v = jsonwebtoken::Validation::new(jsonwebtoken::Algorithm::RS256);
        v.set_audience(&[&a.address]);
        v.set_issuer(&[TEAMS_ISSUER]);
        v.set_required_spec_claims(&["exp", "aud", "iss"]);
        v.validate_nbf = true;
        v.leeway = 300;
        let Ok(claims) = jsonwebtoken::decode::<Value>(token, &key, &v) else {
            return Ok(false);
        };
        // Where answers go must be what Microsoft signed, not only what is in the text.
        let same = |u: &Value| u.as_str().map(|u| u.trim_end_matches('/').to_lowercase());
        let url = same(&claims.claims["serviceurl"]);
        Ok(endorsed && url.is_some() && url == same(&activity["serviceUrl"]))
    }

    async fn token(cx: &Cx<'_>, a: &Account) -> Result<String, Failure> {
        let mut kept = cx.connect.tokens.lock().await;
        if let Some((until, t)) = kept.get(&a.id) {
            if *until > Instant::now() {
                return Ok(t.clone());
            }
        }
        let base = cx.connect.base("microsoft", MICROSOFT);
        let tenant = a.config.microsoft_tenant.as_deref().unwrap_or_default();
        let secret = a.secret().map_err(unset)?;
        let form = [
            ("grant_type", "client_credentials"),
            ("client_id", &a.address),
            ("client_secret", &secret),
            ("scope", "https://api.botframework.com/.default"),
        ];
        let r = cx.connect.http()?.post(format!("{base}/{tenant}/oauth2/v2.0/token"));
        let v = done(r.form(&form))
            .await
            .map_err(|f| match f.kind {
                SendError::Rejected(t) => refused_us(t),
                // Nothing was sent, so it can be tried again.
                SendError::NoAnswer(t) => SendError::NotAccepted(t).into(),
                _ => f,
            })?
            .json();
        let t = text(&v["access_token"]).ok_or_else(|| refused_us("Microsoft gave no token".into()))?;
        let seconds = v["expires_in"].as_u64().unwrap_or(600).saturating_sub(120);
        kept.insert(a.id, (Instant::now() + Duration::from_secs(seconds), t.clone()));
        Ok(t)
    }

    fn address(thread: &Value, rest: &[&str]) -> Result<reqwest::Url, Failure> {
        let base = thread["service"].as_str().unwrap_or_default();
        let mut url = reqwest::Url::parse(base).map_err(|_| rejected("it is not known where to answer"))?;
        url.path_segments_mut()
            .map_err(|_| rejected("it is not known where to answer"))?
            .pop_if_empty()
            .extend([
                "v3",
                "conversations",
                thread["conversation"].as_str().unwrap_or_default(),
            ])
            .extend(rest);
        Ok(url)
    }
}

/// `<at>Bot</at> what is…` without the mention.
fn teams_text(s: &str) -> String {
    let mut s = s.to_string();
    while let (Some(a), Some(b)) = (s.find("<at>"), s.find("</at>")) {
        if b < a {
            break;
        }
        s.replace_range(a..b + 5, "");
    }
    s.replace("&nbsp;", " ").trim().to_string()
}

#[async_trait]
impl Adapter for Teams {
    fn needs(&self) -> &'static [&'static str] {
        &["secret_env", "microsoft_tenant"]
    }
    fn longest(&self) -> usize {
        4096
    }
    async fn hook(&self, cx: &Cx<'_>, a: &Account, h: &HeaderMap, body: &[u8]) -> Result<Hook, String> {
        let v = read(body)?;
        if !Self::genuine(cx, a, h, &v).await? {
            return Ok(Hook::Refused);
        }
        let from = &v["from"];
        // The bot can be added in other companies too.
        let home = v["channelData"]["tenant"]["id"]
            .as_str()
            .or_else(|| v["conversation"]["tenantId"].as_str());
        if v["type"] != "message" || home != a.config.microsoft_tenant.as_deref() {
            return Ok(Hook::News(vec![]));
        }
        let person = text(&from["aadObjectId"]).or_else(|| text(&from["id"]));
        let (Some(person), Some(id), Some(conversation)) = (person, text(&v["id"]), text(&v["conversation"]["id"]))
        else {
            return Ok(Hook::News(vec![]));
        };
        let direct = v["conversation"]["conversationType"] == "personal";
        let body = teams_text(v["text"].as_str().unwrap_or_default());
        let at = v["timestamp"]
            .as_str()
            .and_then(|t| t.parse().ok())
            .unwrap_or(cx.now)
            .min(cx.now);
        Ok(Hook::News(vec![News::Heard(Heard {
            id: format!("{conversation}:{id}"),
            key: if direct {
                person.clone()
            } else {
                format!("{person}@{conversation}")
            },
            thread: json!({"person": person, "conversation": conversation, "member": from["id"], "service": v["serviceUrl"], "public": !direct}),
            name: text(&from["name"]).map(cut),
            at,
            kind: if body.is_empty() { "file".into() } else { "text".into() },
            body,
            ..Heard::default()
        })]))
    }
    async fn send(
        &self,
        cx: &Cx<'_>,
        a: &Account,
        thread: &Value,
        o: &Outgoing,
        _: Option<&str>,
    ) -> Result<String, Failure> {
        let url = Self::address(thread, &["activities"])?;
        let token = Self::token(cx, a).await?;
        let r = cx.connect.http()?.post(url).bearer_auth(token);
        let v = done(r.json(&json!({"type": "message", "text": words(o)?, "textFormat": "plain"})))
            .await?
            .json();
        let id = text(&v["id"]).ok_or_else(no_id)?;
        Ok(format!("{}:{id}", thread["conversation"].as_str().unwrap_or_default()))
    }
    async fn check(&self, cx: &Cx<'_>, a: &Account) -> Result<Option<String>, Failure> {
        Self::token(cx, a).await.map(|_| None)
    }
    async fn person(&self, cx: &Cx<'_>, a: &Account, thread: &Value) -> Result<Person, Failure> {
        let url = Self::address(thread, &["members", thread["member"].as_str().unwrap_or_default()])?;
        let token = Self::token(cx, a).await?;
        let v = done(cx.connect.http()?.get(url).bearer_auth(token)).await?.json();
        let own = v["tenantId"]
            .as_str()
            .is_none_or(|t| Some(t) == a.config.microsoft_tenant.as_deref())
            && v["userRole"] != "guest";
        Ok(Person {
            name: text(&v["name"]).map(cut),
            // Outsiders are signed in under a made-up name with #EXT#.
            email: text(&v["userPrincipalName"]).filter(|u| own && !u.contains("#EXT#")),
        })
    }
}

/// The text of a message, for channels that have nothing else.
fn words(o: &Outgoing) -> Result<String, Failure> {
    match o {
        Outgoing::Text { body } => Ok(body.clone()),
        _ => Err(rejected("this channel takes only text")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mentions_are_taken_off_and_none_get_out() {
        assert_eq!(slack_text("<@U1> is the sync &lt;ok&gt;?"), "is the sync <ok>?");
        assert_eq!(slack_safe("<!channel> a & b"), "&lt;!channel&gt; a &amp; b");
        assert_eq!(teams_text("<at>Bot</at>&nbsp;is it done?"), "is it done?");
        assert_eq!(teams_text("</at> odd <at>"), "</at> odd <at>");
    }

    #[test]
    fn where_teams_answers_go_is_one_place() {
        let t = json!({"service": "https://smba.trafficmanager.net/emea/", "conversation": "a:1/../x?y"});
        let url = Teams::address(&t, &["activities"]).unwrap();
        assert_eq!(url.host_str(), Some("smba.trafficmanager.net"));
        assert_eq!(url.path(), "/emea/v3/conversations/a:1%2F..%2Fx%3Fy/activities");
    }
}
