//! What email providers report back: delivered, bounced, complained, opened,
//! clicked, unsubscribed. Each report becomes the event journeys can wait for
//! and analytics counts, such as `email.delivered`.
//!
//! An address that bounced for good gets no more email of any kind, and one
//! that complained no more marketing. Only a fingerprint of it is kept.
//!
//! Every provider proves itself in its own way, and nothing is read before
//! that. Reports come more than once and out of order; each counts once.

use axum::http::HeaderMap;
use base64::{engine::general_purpose::STANDARD as B64, Engine};
use chrono::{DateTime, TimeZone, Utc};
use hmac::{Hmac, Mac};
use serde::Serialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use uuid::Uuid;

use crate::esp::{self, Config, Provider};
use crate::intake::Intake;
use crate::outbox::Message;
use crate::tracking::{self, Happened, Kind};
use crate::{audit, Error, Result};

/// Header that carries our message id through a mail server.
pub const MESSAGE_HEADER: &str = "X-PyOutreach-Message";

#[derive(Debug, Clone, PartialEq)]
pub struct Report {
    pub kind: Kind,
    /// Ours, as the provider gave it back.
    pub message: Option<Uuid>,
    /// The provider's own id, for when ours is missing.
    pub reference: Option<String>,
    pub recipient: Option<String>,
    pub at: Option<DateTime<Utc>>,
    pub url: Option<String>,
    /// Of a bounce: the address will never work.
    pub permanent: bool,
    /// Of an open: loaded by a machine, says the provider.
    pub machine: bool,
    pub why: Option<String>,
}

impl Report {
    fn new(kind: Kind) -> Self {
        Report {
            kind,
            message: None,
            reference: None,
            recipient: None,
            at: None,
            url: None,
            permanent: false,
            machine: false,
            why: None,
        }
    }
}

// ---- Who is asking ----

fn header<'a>(headers: &'a HeaderMap, name: &str) -> &'a str {
    headers.get(name).and_then(|v| v.to_str().ok()).unwrap_or_default()
}

/// The password of `Authorization: Basic`, whatever the user name.
fn password_is(headers: &HeaderMap, secret: &str) -> bool {
    let given = header(headers, "authorization")
        .strip_prefix("Basic ")
        .and_then(|b| B64.decode(b.trim()).ok())
        .and_then(|b| String::from_utf8(b).ok())
        .and_then(|s| s.split_once(':').map(|(_, p)| p.to_string()));
    // Digests, so the comparison's timing says nothing about the password.
    given.is_some_and(|g| Sha256::digest(g) == Sha256::digest(secret))
}

fn hmac_is(key: &[u8], parts: &[&[u8]], given: &[u8]) -> bool {
    let mut mac = Hmac::<Sha256>::new_from_slice(key).expect("HMAC accepts any key length");
    parts.iter().for_each(|p| mac.update(p));
    mac.verify_slice(given).is_ok()
}

/// Whether this request comes from the tenant's own provider account.
///
/// Old timestamps are accepted: providers repeat what failed for up to days,
/// and a repeat of something already counted changes nothing.
pub fn genuine(provider: &Provider, secret: &str, headers: &HeaderMap, body: &[u8]) -> bool {
    if secret.is_empty() {
        return false;
    }
    match provider {
        // ECDSA over timestamp and body; the "secret" is their public key.
        Provider::Sendgrid { .. } => {
            use p256::ecdsa::{signature::Verifier, Signature, VerifyingKey};
            use p256::pkcs8::DecodePublicKey;
            let key = B64
                .decode(secret.trim())
                .ok()
                .and_then(|der| VerifyingKey::from_public_key_der(&der).ok());
            let given = B64
                .decode(header(headers, "x-twilio-email-event-webhook-signature"))
                .ok()
                .and_then(|s| Signature::from_der(&s).ok());
            let (Some(key), Some(given)) = (key, given) else {
                return false;
            };
            let at = header(headers, "x-twilio-email-event-webhook-timestamp");
            key.verify(&[at.as_bytes(), body].concat(), &given).is_ok()
        }
        Provider::Mailgun { .. } => {
            let Ok(v) = serde_json::from_slice::<Value>(body) else {
                return false;
            };
            let s = |k: &str| v["signature"][k].as_str().unwrap_or_default();
            let Ok(given) = hex::decode(s("signature")) else {
                return false;
            };
            hmac_is(
                secret.as_bytes(),
                &[s("timestamp").as_bytes(), s("token").as_bytes()],
                &given,
            )
        }
        // The Svix scheme. Several signatures while a secret is being changed.
        Provider::Resend => {
            let Ok(key) = B64.decode(secret.trim().trim_start_matches("whsec_")) else {
                return false;
            };
            let (id, at) = (header(headers, "svix-id"), header(headers, "svix-timestamp"));
            header(headers, "svix-signature")
                .split(' ')
                .filter_map(|s| B64.decode(s.strip_prefix("v1,")?).ok())
                .any(|given| hmac_is(&key, &[id.as_bytes(), b".", at.as_bytes(), b".", body], &given))
        }
        // These sign nothing useful but send the password in the address.
        Provider::Postmark { .. } | Provider::Smtp { .. } => password_is(headers, secret),
    }
}

// ---- What they say ----

fn text(v: &Value) -> Option<String> {
    v.as_str().map(str::trim).filter(|s| !s.is_empty()).map(String::from)
}
fn id(v: &Value) -> Option<Uuid> {
    v.as_str().and_then(|s| Uuid::parse_str(s).ok())
}
fn unix(v: &Value) -> Option<DateTime<Utc>> {
    v.as_f64()
        .and_then(|t| Utc.timestamp_millis_opt((t * 1000.0) as i64).single())
}
fn iso(v: &Value) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(v.as_str()?)
        .ok()
        .map(|t| t.with_timezone(&Utc))
}
fn first(all: &[&Value]) -> Option<String> {
    all.iter().find_map(|v| text(v))
}

/// The reports in a genuine request. What is not about a message's fate,
/// such as SendGrid's `processed`, is left out.
pub fn parse(provider: &Provider, body: &[u8]) -> Result<Vec<Report>, String> {
    let v: Value = serde_json::from_slice(body).map_err(|_| "the body is not JSON")?;
    Ok(match provider {
        Provider::Sendgrid { .. } => v
            .as_array()
            .ok_or("expected a list of events")?
            .iter()
            .filter_map(sendgrid)
            .collect(),
        Provider::Postmark { .. } => postmark(&v).into_iter().collect(),
        Provider::Mailgun { .. } => mailgun(&v["event-data"]).into_iter().collect(),
        Provider::Resend => resend(&v),
        Provider::Smtp { .. } => match v["Type"].as_str() {
            Some("Notification") => {
                let inner = v["Message"].as_str().unwrap_or_default();
                // SNS also sends plain text, such as when a topic is set up.
                serde_json::from_str(inner).map(|m| ses(&m)).unwrap_or_default()
            }
            // SNS with raw message delivery turned on.
            _ if v["mail"].is_object() => ses(&v),
            _ => plain(&v)?,
        },
    })
}

fn sendgrid(e: &Value) -> Option<Report> {
    let why = first(&[&e["reason"], &e["response"]]);
    let mut r = match e["event"].as_str()? {
        "delivered" => Report::new(Kind::Delivered),
        "open" => Report {
            machine: e["sg_machine_open"] == true,
            ..Report::new(Kind::Opened)
        },
        "click" => Report {
            url: text(&e["url"]),
            ..Report::new(Kind::Clicked)
        },
        "bounce" => Report {
            // `blocked` is this message refused, not the address gone.
            permanent: e["type"] != "blocked",
            ..Report::new(Kind::Bounced)
        },
        // Not even tried, because of what happened to this address before.
        "dropped" => match why.as_deref().unwrap_or_default().to_ascii_lowercase() {
            w if w.contains("spam report") => Report::new(Kind::Complained),
            w if w.contains("unsubscribe") => Report::new(Kind::Unsubscribed),
            w => Report {
                permanent: w.contains("bounced address") || w == "invalid",
                ..Report::new(Kind::Bounced)
            },
        },
        "spamreport" => Report::new(Kind::Complained),
        "unsubscribe" | "group_unsubscribe" => Report::new(Kind::Unsubscribed),
        _ => return None,
    };
    r.message = id(&e["message_id"]);
    r.reference = text(&e["sg_message_id"]).map(|s| s.split('.').next().unwrap_or_default().into());
    r.recipient = text(&e["email"]);
    r.at = unix(&e["timestamp"]);
    r.why = why;
    Some(r)
}

fn postmark(e: &Value) -> Option<Report> {
    let mut r = match e["RecordType"].as_str()? {
        "Delivery" => Report {
            at: iso(&e["DeliveredAt"]),
            ..Report::new(Kind::Delivered)
        },
        "Bounce" => Report {
            permanent: ["HardBounce", "BadEmailAddress"].contains(&e["Type"].as_str().unwrap_or_default()),
            at: iso(&e["BouncedAt"]),
            why: first(&[&e["Description"], &e["Type"]]),
            ..Report::new(Kind::Bounced)
        },
        "SpamComplaint" => Report {
            at: iso(&e["BouncedAt"]),
            ..Report::new(Kind::Complained)
        },
        "Open" => Report {
            at: iso(&e["ReceivedAt"]),
            ..Report::new(Kind::Opened)
        },
        "Click" => Report {
            url: text(&e["OriginalLink"]),
            at: iso(&e["ReceivedAt"]),
            ..Report::new(Kind::Clicked)
        },
        // Bounces and complaints come on their own as well.
        "SubscriptionChange" if e["SuppressSending"] == true && e["SuppressionReason"] == "ManualSuppression" => {
            Report {
                at: iso(&e["ChangedAt"]),
                ..Report::new(Kind::Unsubscribed)
            }
        }
        _ => return None,
    };
    r.message = id(&e["Metadata"]["message_id"]);
    r.reference = text(&e["MessageID"]);
    r.recipient = first(&[&e["Recipient"], &e["Email"]]);
    Some(r)
}

fn mailgun(e: &Value) -> Option<Report> {
    let mut r = match e["event"].as_str()? {
        "delivered" => Report::new(Kind::Delivered),
        "failed" => Report {
            permanent: e["severity"] == "permanent",
            why: first(&[
                &e["delivery-status"]["description"],
                &e["delivery-status"]["message"],
                &e["reason"],
            ]),
            ..Report::new(Kind::Bounced)
        },
        "complained" => Report::new(Kind::Complained),
        "unsubscribed" => Report::new(Kind::Unsubscribed),
        "opened" => Report {
            machine: e["client-info"]["bot"].as_str().is_some_and(|b| !b.is_empty()),
            ..Report::new(Kind::Opened)
        },
        "clicked" => Report {
            url: text(&e["url"]),
            ..Report::new(Kind::Clicked)
        },
        _ => return None,
    };
    r.message = id(&e["user-variables"]["message_id"]);
    r.reference = text(&e["message"]["headers"]["message-id"]).map(|m| format!("<{m}>"));
    r.recipient = text(&e["recipient"]);
    r.at = unix(&e["timestamp"]);
    Some(r)
}

fn resend(e: &Value) -> Vec<Report> {
    let d = &e["data"];
    let mut r = match e["type"].as_str().unwrap_or_default() {
        "email.delivered" => Report::new(Kind::Delivered),
        "email.bounced" => Report {
            permanent: d["bounce"]["type"] == "Permanent",
            why: text(&d["bounce"]["message"]),
            ..Report::new(Kind::Bounced)
        },
        "email.complained" => Report::new(Kind::Complained),
        "email.opened" => Report::new(Kind::Opened),
        "email.clicked" => Report {
            url: text(&d["click"]["link"]),
            ..Report::new(Kind::Clicked)
        },
        _ => return vec![],
    };
    // An object now, a list of names and values before.
    r.message = id(&d["tags"]["message_id"]).or_else(|| {
        let tags = d["tags"].as_array()?;
        id(&tags.iter().find(|t| t["name"] == "message_id")?["value"])
    });
    r.reference = text(&d["email_id"]);
    r.at = iso(&e["created_at"]);
    each(r, d["to"].as_array().map(Vec::as_slice).unwrap_or_default(), None)
}

/// Amazon SES, as notifications or events, by way of SNS.
fn ses(e: &Value) -> Vec<Report> {
    let kind = first(&[&e["notificationType"], &e["eventType"]]).unwrap_or_default();
    let (about, r) = match kind.as_str() {
        "Delivery" => (&e["delivery"], Report::new(Kind::Delivered)),
        "Bounce" => (
            &e["bounce"],
            Report {
                permanent: e["bounce"]["bounceType"] == "Permanent",
                why: first(&[
                    &e["bounce"]["bouncedRecipients"][0]["diagnosticCode"],
                    &e["bounce"]["bounceSubType"],
                ]),
                ..Report::new(Kind::Bounced)
            },
        ),
        "Complaint" => (&e["complaint"], Report::new(Kind::Complained)),
        "Open" => (&e["open"], Report::new(Kind::Opened)),
        "Click" => (
            &e["click"],
            Report {
                url: text(&e["click"]["link"]),
                ..Report::new(Kind::Clicked)
            },
        ),
        _ => return vec![],
    };
    let mail = &e["mail"];
    let ours = mail["headers"].as_array().and_then(|all| {
        let ours = |h: &&Value| {
            h["name"]
                .as_str()
                .is_some_and(|n| n.eq_ignore_ascii_case(MESSAGE_HEADER))
        };
        id(&all.iter().find(ours)?["value"])
    });
    let r = Report {
        message: ours.or_else(|| id(&mail["tags"]["message_id"][0])),
        at: iso(&about["timestamp"]),
        ..r
    };
    let named = [
        &about["bouncedRecipients"],
        &about["complainedRecipients"],
        &about["recipients"],
    ]
    .into_iter()
    .find_map(Value::as_array)
    .or_else(|| mail["destination"].as_array());
    each(r, named.map(Vec::as_slice).unwrap_or_default(), Some("emailAddress"))
}

/// The same report for everyone it names: strings, or objects holding one.
fn each(r: Report, to: &[Value], field: Option<&str>) -> Vec<Report> {
    if to.is_empty() {
        return vec![r];
    }
    to.iter()
        .map(|t| Report {
            recipient: text(t).or_else(|| text(&t[field.unwrap_or_default()])),
            ..r.clone()
        })
        .collect()
}

/// Our own form, for a mail server or relay without one of the above:
/// `{"events": [{"type", "message_id", "recipient", "permanent", "url", "reason", "occurred_at"}]}`.
fn plain(v: &Value) -> Result<Vec<Report>, String> {
    let events = v["events"].as_array().ok_or("expected {\"events\": [...]}")?;
    events
        .iter()
        .map(|e| {
            let kind = match e["type"].as_str().unwrap_or_default() {
                "delivered" => Kind::Delivered,
                "bounced" => Kind::Bounced,
                "complained" => Kind::Complained,
                "opened" => Kind::Opened,
                "clicked" => Kind::Clicked,
                "unsubscribed" => Kind::Unsubscribed,
                _ => return Err("type is delivered, bounced, complained, opened, clicked or unsubscribed".into()),
            };
            Ok(Report {
                message: Some(id(&e["message_id"]).ok_or("message_id is not a message id")?),
                recipient: text(&e["recipient"]),
                at: iso(&e["occurred_at"]),
                url: text(&e["url"]),
                permanent: e["permanent"] == true,
                machine: e["machine_open"] == true,
                why: text(&e["reason"]),
                ..Report::new(kind)
            })
        })
        .collect()
}

/// Where Amazon SNS asks to be visited before it sends anything. Only ever
/// Amazon's own address, whatever the message says.
pub fn sns_confirmation(body: &[u8]) -> Option<reqwest::Url> {
    let v: Value = serde_json::from_slice(body).ok()?;
    if v["Type"] != "SubscriptionConfirmation" {
        return None;
    }
    let url = reqwest::Url::parse(v["SubscribeURL"].as_str()?).ok()?;
    let host = url.host_str()?;
    let region = host
        .strip_prefix("sns.")?
        .strip_suffix(".amazonaws.com")
        .or_else(|| host.strip_prefix("sns.")?.strip_suffix(".amazonaws.com.cn"))?;
    let plain = !region.is_empty() && region.chars().all(|c| c.is_ascii_alphanumeric() || c == '-');
    (plain && url.scheme() == "https" && url.port().is_none() && url.username().is_empty()).then_some(url)
}

// ---- What it means ----

#[derive(Debug, Default, Serialize, PartialEq)]
pub struct Taken {
    pub recorded: usize,
    /// Reported before.
    pub repeated: usize,
    /// About messages that are not here, or people who were erased.
    pub ignored: usize,
}

/// Applies the reports. Safe to repeat: a failure half way is answered with
/// an error, the provider sends all of it again, and what was done stays done.
pub async fn take(
    intake: &Intake,
    tenant: Uuid,
    source: &str,
    own: Option<&str>,
    reports: Vec<Report>,
) -> Result<Taken> {
    let mut taken = Taken::default();
    for r in reports {
        // Our own tracking link, wrapped by the provider: we see that click.
        if r.url.as_deref().zip(own).is_some_and(|(u, own)| u.starts_with(own)) {
            taken.ignored += 1;
            continue;
        }
        let found: Option<(Uuid, String, DateTime<Utc>)> = sqlx::query_as(
            "SELECT id, customer_id, COALESCE(finished_at, created_at) FROM all_messages WHERE tenant_id=$1 AND channel='email' AND id=$2
             UNION ALL
             SELECT id, customer_id, COALESCE(finished_at, created_at) FROM outbox_messages
                WHERE tenant_id=$1 AND channel='email' AND $2::uuid IS NULL AND provider_ref=$3
             LIMIT 1",
        )
        .bind(tenant)
        .bind(r.message)
        .bind(&r.reference)
        .fetch_optional(&intake.pool)
        .await?;
        let Some((message, customer, sent_at)) = found else {
            taken.ignored += 1;
            continue;
        };
        // Reasons quote the address; that is not to be stored.
        let why = r.why.as_ref().map(|w| {
            let clean = r
                .recipient
                .as_ref()
                .map_or(w.clone(), |a| w.replace(a.as_str(), "[address]"));
            clean.chars().take(300).collect::<String>()
        });
        let now = intake.clock.now();
        let happened = Happened {
            kind: r.kind,
            message,
            to: r.url.as_deref().unwrap_or_default(),
            // A provider's clock may be ahead, and a report of the past cannot
            // be from before the message.
            at: r.at.map_or(now, |t| t.max(sent_at).min(now)),
            machine: r.machine,
            detail: match r.kind {
                Kind::Bounced => json!({"permanent": r.permanent, "reason": why}),
                _ => json!({}),
            },
        };
        if tracking::known(&intake.pool, tenant, &happened, sent_at).await? {
            taken.repeated += 1;
            continue;
        }
        // Before the event, so a crash in between cannot lose it.
        let reason = match r.kind {
            Kind::Bounced if r.permanent => Some("bounced"),
            Kind::Complained => Some("complained"),
            _ => None,
        };
        if let (Some(reason), Some(address)) = (reason, &r.recipient) {
            sqlx::query("INSERT INTO suppressed_addresses VALUES ($1,$2,$3,$4,$5,$6,$7,$8) ON CONFLICT DO NOTHING")
                .bind(tenant)
                .bind(address_hash(tenant, address))
                .bind(reason)
                .bind(&customer)
                .bind(message)
                .bind(source)
                .bind(&why)
                .bind(now)
                .execute(&intake.pool)
                .await?;
        }
        match tracking::raise(intake, happened).await? {
            true => taken.recorded += 1,
            false => taken.ignored += 1,
        }
    }
    Ok(taken)
}

fn address_hash(tenant: Uuid, address: &str) -> String {
    hex::encode(Sha256::digest(format!(
        "pyoutreach-address:{tenant}:{}",
        address.trim().to_lowercase()
    )))
}

/// Why this email must not be sent to the address it would go to, if so.
pub(crate) async fn suppressed(pool: &PgPool, m: &Message) -> Result<Option<Value>> {
    let config = esp::get(pool, m.tenant_id).await?.map(|s| s.config);
    let Some(address) = esp::address(config.as_ref(), &m.profile) else {
        return Ok(None);
    };
    let found: Option<(String, DateTime<Utc>)> = sqlx::query_as(
        "SELECT reason, created_at FROM suppressed_addresses WHERE tenant_id=$1 AND address_hash=$2
           AND (reason='bounced' OR $3='marketing') ORDER BY reason LIMIT 1",
    )
    .bind(m.tenant_id)
    .bind(address_hash(m.tenant_id, address))
    .bind(&m.purpose)
    .fetch_optional(pool)
    .await?;
    Ok(found.map(|(why, since)| json!({"reason": "address_suppressed", "because": why, "since": since})))
}

#[derive(Debug, Serialize, sqlx::FromRow)]
pub struct Suppressed {
    pub reason: String,
    /// Null when the person was erased, or the address was added by hand.
    pub customer_id: Option<String>,
    pub message_id: Option<Uuid>,
    pub source: String,
    pub detail: Option<String>,
    pub created_at: DateTime<Utc>,
}

pub async fn list(pool: &PgPool, tenant: Uuid, limit: i64) -> Result<Vec<Suppressed>> {
    Ok(sqlx::query_as(
        "SELECT reason, customer_id, message_id, source, detail, created_at FROM suppressed_addresses
         WHERE tenant_id=$1 ORDER BY created_at DESC LIMIT $2",
    )
    .bind(tenant)
    .bind(limit.clamp(1, 1000))
    .fetch_all(pool)
    .await?)
}

fn addresses(all: &[String]) -> Result<()> {
    if all.is_empty() || all.len() > 10_000 {
        return Err(Error::Invalid("give 1 to 10000 addresses".into()));
    }
    // Its place, not the address, which would end up in logs.
    match all.iter().position(|a| a.trim().parse::<lettre::Address>().is_err()) {
        Some(i) => Err(Error::Invalid(format!("address {} is not an email address", i + 1))),
        None => Ok(()),
    }
}

/// Adds addresses, such as the list of the provider used before.
pub async fn add(
    pool: &PgPool,
    tenant: Uuid,
    all: &[String],
    reason: &str,
    actor: &str,
    now: DateTime<Utc>,
) -> Result<u64> {
    if !["bounced", "complained"].contains(&reason) {
        return Err(Error::Invalid("reason is bounced or complained".into()));
    }
    addresses(all)?;
    let hashes: Vec<String> = all.iter().map(|a| address_hash(tenant, a)).collect();
    let mut tx = pool.begin().await?;
    let n = sqlx::query(
        "INSERT INTO suppressed_addresses (tenant_id, address_hash, reason, source, created_at)
         SELECT $1, h, $3, $4, $5 FROM unnest($2::text[]) h ON CONFLICT DO NOTHING",
    )
    .bind(tenant)
    .bind(hashes)
    .bind(reason)
    .bind(format!("api:{actor}"))
    .bind(now)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    audit(
        &mut tx,
        now,
        tenant,
        actor,
        "suppression.add",
        "suppressions",
        json!({"reason": reason, "added": n}),
    )
    .await?;
    tx.commit().await?;
    Ok(n)
}

/// Lets these addresses have email again. Someone who complained still needs
/// to agree again: their refusal is in their permissions, not here.
pub async fn remove(pool: &PgPool, tenant: Uuid, all: &[String], actor: &str, now: DateTime<Utc>) -> Result<u64> {
    addresses(all)?;
    let hashes: Vec<String> = all.iter().map(|a| address_hash(tenant, a)).collect();
    let mut tx = pool.begin().await?;
    let n = sqlx::query("DELETE FROM suppressed_addresses WHERE tenant_id=$1 AND address_hash=ANY($2)")
        .bind(tenant)
        .bind(hashes)
        .execute(&mut *tx)
        .await?
        .rows_affected();
    audit(
        &mut tx,
        now,
        tenant,
        actor,
        "suppression.remove",
        "suppressions",
        json!({"removed": n}),
    )
    .await?;
    tx.commit().await?;
    Ok(n)
}

/// The provider and its webhook secret, if this tenant set both up.
pub async fn configured(pool: &PgPool, tenant: Uuid) -> Result<Option<(Config, String)>> {
    let Some(saved) = esp::get(pool, tenant).await? else {
        return Ok(None);
    };
    Ok(match saved.config.webhook_secret(tenant) {
        Ok(s) => Some((saved.config, s)),
        Err(e) => {
            tracing::warn!(%tenant, error = %e, "an email provider's report was refused");
            None
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_amazon_is_visited() {
        let ask = |url: &str| {
            sns_confirmation(
                json!({"Type": "SubscriptionConfirmation", "SubscribeURL": url})
                    .to_string()
                    .as_bytes(),
            )
        };
        assert!(ask("https://sns.eu-west-1.amazonaws.com/?Action=ConfirmSubscription&Token=1").is_some());
        assert!(ask("https://sns.cn-north-1.amazonaws.com.cn/?Action=ConfirmSubscription").is_some());
        for bad in [
            "http://sns.eu-west-1.amazonaws.com/",
            "https://sns.eu-west-1.amazonaws.com.evil.example/",
            "https://sns.evil.example/.amazonaws.com",
            "https://sns.a.b.amazonaws.com/",
            "https://evil.example/?sns.eu-west-1.amazonaws.com",
            "https://sns.eu-west-1.amazonaws.com:8443/",
            "https://x@sns.eu-west-1.amazonaws.com/",
            "https://s3.eu-west-1.amazonaws.com/",
            "https://169.254.169.254/",
        ] {
            assert!(ask(bad).is_none(), "{bad}");
        }
        assert!(
            sns_confirmation(br#"{"Type":"Notification","SubscribeURL":"https://sns.eu-west-1.amazonaws.com/"}"#)
                .is_none()
        );
    }
}
