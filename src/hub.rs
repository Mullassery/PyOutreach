//! The PyCustomerHub boundary: what PyOutreach reads from it, and the signed
//! webhook it accepts from it. See docs/INTEGRATIONS.md for the contract.

use std::time::Duration as StdDuration;

use anyhow::Context as _;
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use hmac::{Hmac, Mac};
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::Sha256;
use uuid::Uuid;

use crate::consent;
use crate::outbox::{ChannelSender, ConsentSource, Decision, Message, SendError};
use crate::runner::ProfileSource;

const MAX_CLOCK_SKEW_SECONDS: i64 = 300;

fn client() -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(StdDuration::from_secs(10))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .expect("fixed client configuration is valid")
}

pub struct Hub {
    http: reqwest::Client,
    url: String,
    key: String,
}

impl Hub {
    pub fn new(url: &str, key: String) -> Self {
        Hub {
            http: client(),
            url: url.trim_end_matches('/').to_string(),
            key,
        }
    }
}

/// What came of telling PyCustomerHub something.
#[derive(Debug, PartialEq)]
pub enum Told {
    Yes,
    /// It will never take this, so asking again is pointless.
    Refused(u16),
}

impl Hub {
    /// Profiles whose phone number is this one, in digits with the country
    /// code. The number goes in the body: addresses end up in logs. An older
    /// PyCustomerHub has no such lookup, and then nobody is found.
    pub async fn with_phone(&self, tenant: Uuid, digits: &str) -> anyhow::Result<Vec<String>> {
        #[derive(Deserialize)]
        struct Found {
            profile_ids: Vec<Uuid>,
        }
        let r = self
            .http
            .post(format!("{}/profiles/lookup", self.url))
            .headers(crate::telemetry::headers())
            .bearer_auth(&self.key)
            .json(&json!({"tenant_id": tenant, "phone": format!("+{digits}")}))
            .send()
            .await?;
        if [404, 405].contains(&r.status().as_u16()) {
            return Ok(vec![]);
        }
        let found: Found = r
            .error_for_status()
            .context("PyCustomerHub could not look up a number")?
            .json()
            .await?;
        Ok(found.profile_ids.iter().map(Uuid::to_string).collect())
    }

    /// Records that this person wants no marketing on WhatsApp.
    pub async fn refuse_whatsapp(&self, tenant: Uuid, customer: &str) -> anyhow::Result<Told> {
        let Ok(profile) = Uuid::parse_str(customer) else {
            return Ok(Told::Refused(400));
        };
        let r = self
            .http
            .post(format!("{}/consent", self.url))
            .headers(crate::telemetry::headers())
            .bearer_auth(&self.key)
            .json(
                &json!({"tenant_id": tenant, "profile_id": profile, "purpose": "whatsapp", "granted": false,
                "source": "whatsapp opt-out"}),
            )
            .send()
            .await?;
        match r.status().as_u16() {
            s @ (400 | 404 | 410 | 422) => Ok(Told::Refused(s)),
            _ => {
                r.error_for_status().context("PyCustomerHub did not take a refusal")?;
                Ok(Told::Yes)
            }
        }
    }
}

#[async_trait]
impl ProfileSource for Hub {
    async fn profile(&self, tenant: Uuid, customer: &str) -> anyhow::Result<Value> {
        // Hub profile ids are UUIDs. Parsing also keeps the id out of the path.
        let Ok(id) = Uuid::parse_str(customer) else {
            return Ok(Value::Null);
        };
        let Hub { http, url, key } = self;
        let response = http
            .get(format!("{url}/profiles/{id}?tenant_id={tenant}"))
            .headers(crate::telemetry::headers())
            .bearer_auth(key)
            .send()
            .await?;
        if response.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(Value::Null);
        }
        let mut body: Value = response.error_for_status()?.json().await?;
        // PyCustomerHub looks profiles up by id alone, so check the owner here.
        if body["tenant_id"].as_str() != Some(tenant.to_string().as_str()) {
            return Ok(Value::Null);
        }
        Ok(body["mixins"].take())
    }
}

#[async_trait]
impl ConsentSource for Hub {
    async fn decide(
        &self,
        tenant: Uuid,
        customer: &str,
        channel: &str,
        purpose: &str,
    ) -> anyhow::Result<Option<Decision>> {
        #[derive(Deserialize)]
        struct Body {
            allowed: bool,
            #[serde(default)]
            reasons: Value,
        }
        // PyCustomerHub's own action names (crates/governance/src/mapping.rs).
        // TRANSACTIONAL needs no consent there, but a restriction stops it.
        let action = consent::action(channel, purpose);
        let Hub { http, url, key } = self;
        let body: Body = http
            .post(format!("{url}/consent/decisions"))
            .headers(crate::telemetry::headers())
            .bearer_auth(key)
            .json(&json!({"tenant_id": tenant, "profile_id": customer, "action": action}))
            .send()
            .await?
            .error_for_status()
            .context("PyCustomerHub did not give a consent decision")?
            .json()
            .await?;
        Ok(Some(Decision {
            allowed: body.allowed,
            reasons: body.reasons,
        }))
    }
}

/// Hands approved messages to one operator-configured endpoint, for channels
/// without a provider of their own.
pub struct WebhookSender {
    http: reqwest::Client,
    url: String,
    token: Option<String>,
    deduplicates: bool,
}

impl WebhookSender {
    pub fn new(url: String, token: Option<String>, deduplicates: bool) -> Self {
        Self {
            http: client(),
            url,
            token,
            deduplicates,
        }
    }
}

#[async_trait]
impl ChannelSender for WebhookSender {
    async fn send(&self, message: &Message) -> Result<Option<String>, SendError> {
        let mut request = self
            .http
            .post(&self.url)
            .headers(crate::telemetry::headers())
            .header("idempotency-key", message.id.to_string())
            .json(message);
        if let Some(t) = &self.token {
            request = request.bearer_auth(t);
        }
        let response = request.send().await.map_err(|e| {
            if e.is_connect() {
                SendError::NotAccepted(e.to_string())
            } else {
                SendError::NoAnswer(e.to_string())
            }
        })?;
        match response.status().as_u16() {
            200..=299 => Ok(response
                .headers()
                .get("x-message-id")
                .and_then(|v| v.to_str().ok())
                .map(String::from)),
            s @ (429 | 503) => Err(SendError::NotAccepted(format!("HTTP {s}"))),
            s @ 500..=599 => Err(SendError::NoAnswer(format!("HTTP {s}"))),
            s => Err(SendError::Rejected(format!("HTTP {s}"))),
        }
    }

    async fn deduplicates(&self, _: Uuid, _: &str) -> crate::Result<bool> {
        Ok(self.deduplicates)
    }
}

/// What PyCustomerHub tells PyOutreach. Profile ids are resolved ones.
#[derive(Debug, Deserialize)]
#[serde(tag = "type")]
pub enum HubMessage {
    /// An ingested event, after identity resolution. `event` is the
    /// PyCustomerHub event envelope as is; only these fields are used.
    #[serde(rename = "event.resolved")]
    EventResolved {
        tenant_id: Uuid,
        profile_id: Uuid,
        event: Envelope,
    },
    #[serde(rename = "audience.entered")]
    AudienceEntered(Membership),
    #[serde(rename = "audience.exited")]
    AudienceExited(Membership),
    #[serde(rename = "profile.merged")]
    ProfileMerged {
        tenant_id: Uuid,
        /// The surviving profile.
        profile_id: Uuid,
        merged_profile_id: Uuid,
    },
    #[serde(rename = "profile.erased")]
    ProfileErased { tenant_id: Uuid, profile_id: Uuid },
}

#[derive(Debug, Deserialize)]
pub struct Envelope {
    pub event_id: Uuid,
    pub event_type: String,
    pub timestamp: DateTime<Utc>,
    #[serde(default)]
    pub data: Value,
}

#[derive(Debug, Deserialize)]
pub struct Membership {
    pub tenant_id: Uuid,
    pub profile_id: Uuid,
    pub audience_id: Uuid,
    pub occurred_at: DateTime<Utc>,
}

/// Verifies PyCustomerHub's existing webhook signature, version v1:
/// HMAC-SHA256 over `delivery.timestamp.body`.
pub fn verify(secret: &str, delivery: &str, timestamp: &str, signature: &str, body: &[u8], now: DateTime<Utc>) -> bool {
    let fresh = timestamp
        .parse::<i64>()
        .is_ok_and(|t| now.timestamp().abs_diff(t) <= MAX_CLOCK_SKEW_SECONDS as u64);
    let Some(Ok(given)) = signature.strip_prefix("sha256=").map(hex::decode) else {
        return false;
    };
    let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).expect("HMAC accepts any key length");
    for part in [delivery.as_bytes(), b".", timestamp.as_bytes(), b".", body] {
        mac.update(part);
    }
    fresh && mac.verify_slice(&given).is_ok()
}
