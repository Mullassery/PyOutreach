//! PyOutreach Connect: other channels than WhatsApp, employees as well as
//! customers, and AI agents of other makers. Four kinds of adapters, each
//! behind one interface, so nothing else knows whose product it talks to:
//!
//! * `channels` and `adapters`: where people write. Instagram, TikTok and web
//!   chat for customers, Slack and Teams for employees.
//! * `agents` and `protocols`: whom questions are given to. A2A, MCP,
//!   LangGraph, CrewAI, chat completions, plain HTTP.
//! * `a2a`: how agents of others reach us, beside `channels::mcp`.
//! * `lookups`: answers read from other products, through their APIs.
//!
//! Three kinds of identity, never mixed: customers belong to PyCustomerHub and
//! are only named here; employees (`people`) are linked by an administrator or
//! by the work address their company's Slack has; agents are who their API key
//! says. What anybody is told still goes through `channels::replies`, with its
//! consent checks, queue and history.

pub mod a2a;
pub mod adapters;
pub mod agents;
pub mod channels;
pub mod lookups;
pub mod people;
pub mod protocols;
pub mod routes;
pub mod usage;

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::http::{HeaderMap, StatusCode};
use reqwest::RequestBuilder;
use serde_json::Value;
use tokio::sync::Mutex;
use uuid::Uuid;

use crate::channels::Failure;
use crate::outbox::SendError;

/// More than any answer we wait for.
const MAX_ANSWER: usize = 2 << 20;
const PATIENCE: Duration = Duration::from_secs(20);

#[derive(Clone, Default)]
pub struct Connect {
    /// Tests point a channel at a local address.
    pub bases: Arc<HashMap<&'static str, String>>,
    /// Agents and products may be on our own network.
    pub private: bool,
    pub(crate) teams_keys: Arc<Mutex<Option<(Instant, Value)>>>,
    /// Of Teams accounts: until when, and the token.
    pub(crate) tokens: Arc<Mutex<HashMap<Uuid, (Instant, String)>>>,
}

impl Connect {
    pub fn from_env() -> Connect {
        Connect {
            private: std::env::var("PYOUTREACH_PRIVATE_AGENTS").as_deref() == Ok("1"),
            ..Default::default()
        }
    }

    fn base<'a>(&'a self, what: &str, usual: &'a str) -> &'a str {
        self.bases.get(what).map_or(usual, String::as_str)
    }

    fn http(&self) -> Result<reqwest::Client, Failure> {
        reqwest::Client::builder()
            .timeout(PATIENCE)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|e| SendError::NotAccepted(e.to_string()).into())
    }

    /// For an address somebody typed: never one inside our network, unless the
    /// operator allows it.
    async fn http_to(&self, url: &reqwest::Url, patience: Duration) -> Result<reqwest::Client, Failure> {
        let no = |e: String| Failure::from(SendError::NotAccepted(e));
        if self.private {
            return reqwest::Client::builder()
                .timeout(patience)
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .map_err(|e| no(e.to_string()));
        }
        if url.scheme() != "https" {
            return Err(no("the address must start with https://".into()));
        }
        crate::studio::check::public_client(url, patience).await.map_err(no)
    }
}

pub(crate) struct Answered {
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub body: Vec<u8>,
}

impl Answered {
    pub fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or_default()
    }
}

/// Without the address, which can hold a secret.
fn plain(e: reqwest::Error) -> String {
    e.without_url().to_string()
}

/// What came back, whatever its status. An error only if nothing did.
pub(crate) async fn ask(r: RequestBuilder) -> Result<Answered, Failure> {
    let mut response = r.send().await.map_err(|e| {
        Failure::from(match e.is_connect() || e.is_builder() {
            true => SendError::NotAccepted(plain(e)),
            false => SendError::NoAnswer(plain(e)),
        })
    })?;
    let (status, headers) = (response.status(), response.headers().clone());
    let mut body = vec![];
    while let Some(c) = response
        .chunk()
        .await
        .map_err(|e| Failure::from(SendError::NoAnswer(plain(e))))?
    {
        if body.len() + c.len() > MAX_ANSWER {
            return Err(SendError::Rejected("the answer is too long".into()).into());
        }
        body.extend_from_slice(&c);
    }
    Ok(Answered { status, headers, body })
}

/// The same, with a refusal as a failure of the right kind.
pub(crate) async fn done(r: RequestBuilder) -> Result<Answered, Failure> {
    let a = ask(r).await?;
    if a.status.is_success() {
        return Ok(a);
    }
    let v = a.json();
    let said = [&v["error"]["message"], &v["message"], &v["error"], &v["detail"]]
        .iter()
        .find_map(|v| v.as_str())
        .unwrap_or_default();
    let text = format!("{} {}", a.status.as_u16(), said.chars().take(300).collect::<String>());
    let text = text.trim().to_string();
    Err(match a.status.as_u16() {
        429 => {
            let wait = a.headers.get("retry-after").and_then(|v| v.to_str().ok()?.parse().ok());
            Failure {
                hold: Some(chrono::Duration::seconds(wait.unwrap_or(30_i64).clamp(1, 3600))),
                ..SendError::NotAccepted(text).into()
            }
        }
        401 | 403 => refused_us(text),
        400..=499 => SendError::Rejected(text).into(),
        // It may have been done all the same.
        _ => SendError::NoAnswer(text).into(),
    })
}

/// Our token is not good any more: nothing goes until somebody looks.
pub(crate) fn refused_us(text: String) -> Failure {
    Failure {
        hold: Some(chrono::Duration::minutes(5)),
        issue: true,
        ..SendError::NotAccepted(text).into()
    }
}
