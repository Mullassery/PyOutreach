//! Email through the tenant's own provider. SendGrid, Postmark, Mailgun and
//! Resend are called directly; anything else, Amazon SES included, through
//! SMTP. The address is read from the customer's PyCustomerHub profile at
//! the moment of sending and is not stored.

use std::time::Duration;

use chrono::{DateTime, Utc};
use lettre::message::{header, Mailbox, MultiPart, SinglePart};
use lettre::transport::smtp::authentication::Credentials;
use lettre::{AsyncSmtpTransport, AsyncTransport, Tokio1Executor};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sqlx::PgPool;
use uuid::Uuid;

use crate::outbox::{Message, SendError};
use crate::templates::{render_link, Data, Rendered};
use crate::tracking::Tracking;
use crate::{audit, secrets, Error, Result};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Config {
    #[serde(flatten)]
    pub provider: Provider,
    /// `Shop <hello@shop.example>`
    pub from: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_to: Option<String>,
    /// Environment variable holding the API key or SMTP password. It must be
    /// assigned to the tenant, see [`secrets`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secret_env: Option<String>,
    /// Environment variable that proves the provider's reports are its own:
    /// see [`crate::feedback`]. Without it, reports are refused.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub webhook_secret_env: Option<String>,
    /// Where the address is in the profile.
    #[serde(default = "contact_email")]
    pub address_path: Vec<String>,
    /// Liquid. Sent as List-Unsubscribe; must accept a one-click POST.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    /// By default PyOutreach's own, when PYOUTREACH_PUBLIC_URL is set.
    pub unsubscribe_url: Option<String>,
    /// Count clicks, by sending web links through PyOutreach.
    #[serde(default)]
    pub track_clicks: bool,
    /// Count opens, with an invisible image. Many mail apps load it unread,
    /// and several countries want consent for it.
    #[serde(default)]
    pub track_opens: bool,
}

fn contact_email() -> Vec<String> {
    vec!["core/contact@1.0".into(), "email".into()]
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "provider", rename_all = "snake_case")]
pub enum Provider {
    Sendgrid {
        #[serde(default)]
        eu: bool,
    },
    Postmark {
        /// Marketing needs a broadcast stream.
        #[serde(default = "broadcast")]
        stream: String,
    },
    Mailgun {
        domain: String,
        #[serde(default)]
        eu: bool,
    },
    Resend,
    Smtp {
        host: String,
        port: u16,
        username: Option<String>,
        #[serde(default)]
        tls: Tls,
    },
}

fn broadcast() -> String {
    "broadcast".into()
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Tls {
    #[default]
    Starttls,
    Implicit,
    /// Only for a mail server on this machine.
    None,
}

impl Provider {
    pub fn name(&self) -> &'static str {
        match self {
            Provider::Sendgrid { .. } => "sendgrid",
            Provider::Postmark { .. } => "postmark",
            Provider::Mailgun { .. } => "mailgun",
            Provider::Resend => "resend",
            Provider::Smtp { .. } => "smtp",
        }
    }
}

impl Config {
    fn check(&self, tenant: Uuid) -> Result<(), String> {
        for address in [Some(&self.from), self.reply_to.as_ref()].into_iter().flatten() {
            address
                .parse::<Mailbox>()
                .map_err(|_| format!("'{address}' is not an address such as Shop <hello@shop.example>"))?;
        }
        if self.address_path.is_empty() {
            return Err("address_path is empty".into());
        }
        if self.webhook_secret_env.is_some() {
            self.webhook_secret(tenant)?;
        }
        match &self.provider {
            Provider::Mailgun { domain, .. }
                if domain.is_empty() || !domain.chars().all(|c| c.is_ascii_alphanumeric() || ".-".contains(c)) =>
            {
                return Err("the Mailgun domain is not valid".into())
            }
            Provider::Smtp {
                host, tls: Tls::None, ..
            } if !["localhost", "127.0.0.1", "::1"].contains(&host.as_str()) => {
                return Err("SMTP without TLS is only allowed to this machine".into())
            }
            Provider::Smtp { username: None, .. } => return Ok(()),
            _ => {}
        }
        self.secret(tenant).map(|_| ())
    }

    fn secret(&self, tenant: Uuid) -> Result<String, String> {
        named(tenant, "secret_env", self.secret_env.as_deref())
    }

    pub(crate) fn webhook_secret(&self, tenant: Uuid) -> Result<String, String> {
        named(tenant, "webhook_secret_env", self.webhook_secret_env.as_deref())
    }
}

fn named(tenant: Uuid, setting: &str, name: Option<&str>) -> Result<String, String> {
    let name = name.ok_or_else(|| format!("{setting} is required"))?;
    let name = name
        .strip_prefix(secrets::PREFIX)
        .ok_or_else(|| format!("{setting} must start with {}", secrets::PREFIX))?;
    secrets::read(tenant, name)
}

/// The customer's address, where the provider's settings say it is.
pub(crate) fn address<'a>(config: Option<&Config>, profile: &'a Value) -> Option<&'a str> {
    let usual = contact_email();
    let path = config.map_or(&usual, |c| &c.address_path);
    path.iter()
        .try_fold(profile, |v, k| v.get(k))
        // Your own profiles may simply have `email`.
        .or_else(|| profile.get("email").filter(|_| *path == usual))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

#[derive(Debug, Serialize, sqlx::FromRow)]
pub struct Saved {
    #[sqlx(json)]
    pub config: Config,
    pub updated_by: String,
    pub updated_at: DateTime<Utc>,
}

pub async fn get(pool: &PgPool, tenant: Uuid) -> Result<Option<Saved>> {
    Ok(
        sqlx::query_as("SELECT config, updated_by, updated_at FROM email_providers WHERE tenant_id=$1")
            .bind(tenant)
            .fetch_optional(pool)
            .await?,
    )
}

pub async fn save(pool: &PgPool, tenant: Uuid, config: &Config, actor: &str, now: DateTime<Utc>) -> Result<Saved> {
    config.check(tenant).map_err(Error::Invalid)?;
    let mut tx = pool.begin().await?;
    let saved = sqlx::query_as(
        "INSERT INTO email_providers VALUES ($1,$2,$3,$4) ON CONFLICT (tenant_id) DO UPDATE SET config=$2, updated_by=$3, updated_at=$4
         RETURNING config, updated_by, updated_at",
    )
    .bind(tenant)
    .bind(json!(config))
    .bind(actor)
    .bind(now)
    .fetch_one(&mut *tx)
    .await?;
    audit(
        &mut tx,
        now,
        tenant,
        actor,
        "email_provider.save",
        "email_provider",
        json!(config),
    )
    .await?;
    tx.commit().await?;
    Ok(saved)
}

pub async fn remove(pool: &PgPool, tenant: Uuid, actor: &str, now: DateTime<Utc>) -> Result<()> {
    let mut tx = pool.begin().await?;
    sqlx::query("DELETE FROM email_providers WHERE tenant_id=$1")
        .bind(tenant)
        .execute(&mut *tx)
        .await?;
    audit(
        &mut tx,
        now,
        tenant,
        actor,
        "email_provider.remove",
        "email_provider",
        json!({}),
    )
    .await?;
    tx.commit().await?;
    Ok(())
}

#[derive(Clone)]
pub struct Email {
    http: reqwest::Client,
    /// Tests point every provider at one local address.
    pub api_base: Option<String>,
}

impl Default for Email {
    fn default() -> Self {
        Email {
            http: reqwest::Client::builder()
                .timeout(Duration::from_secs(15))
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .expect("fixed client configuration is valid"),
            api_base: None,
        }
    }
}

impl Email {
    pub async fn send(
        &self,
        config: &Config,
        m: &Message,
        tracking: Option<&Tracking>,
    ) -> Result<Option<String>, SendError> {
        let rejected = |e: &str| SendError::Rejected(e.into());
        let to = address(Some(config), &m.profile).ok_or_else(|| rejected("the customer has no email address"))?;
        // Parsed, so a malformed address cannot smuggle in a second recipient.
        let to: lettre::Address = to
            .parse()
            .map_err(|_| rejected("the customer's email address is not valid"))?;
        let content = m
            .content
            .as_ref()
            .ok_or_else(|| rejected("the message was not rendered"))?;
        let tracked = tracking
            .filter(|_| config.track_clicks || config.track_opens)
            .map(|t| t.apply(m.id, content, config.track_clicks, config.track_opens));
        let content = tracked.as_ref().unwrap_or(content);
        let own = match &config.unsubscribe_url {
            None => tracking.map(|t| t.unsubscribe(m.id)),
            Some(u) => {
                let data = Data {
                    customer_id: &m.customer_id,
                    profile: &m.profile,
                    event: &Value::Null,
                    vars: &Value::Null,
                    more: &Value::Null,
                };
                Some(render_link(u, &data).map_err(|e| SendError::Rejected(format!("unsubscribe_url: {e}")))?)
            }
        };
        let preferences = tracking.map(|t| t.preferences(m.id));
        let filled = crate::tracking::fill_links(content, own.as_deref(), preferences.as_deref())
            .map_err(SendError::Rejected)?;
        let content = &filled;
        let unsubscribe = own.filter(|_| m.purpose == "marketing").map(|u| format!("<{u}>"));
        if let Provider::Smtp {
            host,
            port,
            username,
            tls,
        } = &config.provider
        {
            return smtp(
                config,
                (host, *port, username.as_deref(), *tls),
                m,
                to,
                content,
                unsubscribe,
            )
            .await;
        }
        self.api(config, m, to.as_ref(), content, unsubscribe).await
    }

    async fn api(
        &self,
        config: &Config,
        m: &Message,
        to: &str,
        c: &Rendered,
        unsubscribe: Option<String>,
    ) -> Result<Option<String>, SendError> {
        // Fixable by the operator, so worth retrying rather than losing.
        let secret = config.secret(m.tenant_id).map_err(SendError::NotAccepted)?;
        let from: Mailbox = c
            .from
            .as_ref()
            .unwrap_or(&config.from)
            .parse()
            .map_err(|_| SendError::Rejected("'from' is not valid".into()))?;
        let subject = c.subject.as_deref().unwrap_or_default();
        let headers: Vec<(&str, String)> = unsubscribe
            .into_iter()
            .flat_map(|u| {
                [
                    ("List-Unsubscribe", u),
                    ("List-Unsubscribe-Post", "List-Unsubscribe=One-Click".into()),
                ]
            })
            .collect();
        let header_map: serde_json::Map<String, Value> =
            headers.iter().map(|(k, v)| (k.to_string(), json!(v))).collect();
        let url = |real: &str, path: &str| format!("{}{path}", self.api_base.as_deref().unwrap_or(real));
        let compact = |mut v: Value| {
            if let Some(o) = v.as_object_mut() {
                o.retain(|_, v| !v.is_null());
            }
            v
        };
        let request = match &config.provider {
            Provider::Sendgrid { eu } => {
                let base = if *eu {
                    "https://api.eu.sendgrid.com"
                } else {
                    "https://api.sendgrid.com"
                };
                let mut parts = vec![];
                parts.extend(c.text.as_ref().map(|t| json!({"type": "text/plain", "value": t})));
                parts.push(json!({"type": "text/html", "value": c.body}));
                let reply_to = config.reply_to.as_ref().and_then(|r| r.parse::<Mailbox>().ok());
                self.http
                    .post(url(base, "/v3/mail/send"))
                    .bearer_auth(secret)
                    .json(&compact(json!({
                        "personalizations": [{"to": [{"email": to}], "custom_args": {"message_id": m.id}}],
                        "from": compact(json!({"email": from.email.to_string(), "name": from.name})),
                        "reply_to": reply_to.map(|r| json!({"email": r.email.to_string()})),
                        "subject": subject, "content": parts,
                        "headers": if header_map.is_empty() { Value::Null } else { json!(header_map) },
                    })))
            }
            Provider::Postmark { stream } => {
                let headers: Vec<Value> = headers.iter().map(|(k, v)| json!({"Name": k, "Value": v})).collect();
                self.http
                    .post(url("https://api.postmarkapp.com", "/email"))
                    .header("x-postmark-server-token", secret)
                    .json(&compact(
                        json!({"From": c.from.as_ref().unwrap_or(&config.from), "To": to, "ReplyTo": config.reply_to, "Subject": subject,
                        "HtmlBody": c.body, "TextBody": c.text, "MessageStream": stream, "Headers": headers,
                        "Metadata": {"message_id": m.id}}),
                    ))
            }
            Provider::Mailgun { domain, eu } => {
                let base = if *eu {
                    "https://api.eu.mailgun.net"
                } else {
                    "https://api.mailgun.net"
                };
                let mut form = vec![
                    ("from".to_string(), c.from.clone().unwrap_or_else(|| config.from.clone())),
                    ("to".into(), to.into()),
                    ("subject".into(), subject.into()),
                    ("html".into(), c.body.clone()),
                    ("v:message_id".into(), m.id.to_string()),
                ];
                form.extend(c.text.clone().map(|t| ("text".into(), t)));
                form.extend(config.reply_to.clone().map(|r| ("h:Reply-To".into(), r)));
                form.extend(headers.into_iter().map(|(k, v)| (format!("h:{k}"), v)));
                self.http
                    .post(url(base, &format!("/v3/{domain}/messages")))
                    .basic_auth("api", Some(secret))
                    .form(&form)
            }
            Provider::Resend => self
                .http
                .post(url("https://api.resend.com", "/emails"))
                .bearer_auth(secret)
                .header("idempotency-key", m.id.to_string())
                .json(&compact(
                    json!({"from": c.from.as_ref().unwrap_or(&config.from), "to": [to], "reply_to": config.reply_to, "subject": subject,
                    "html": c.body, "text": c.text, "headers": header_map,
                    "tags": [{"name": "message_id", "value": m.id}]}),
                )),
            Provider::Smtp { .. } => unreachable!("handled by the caller"),
        };
        let response = request.send().await.map_err(|e| {
            let text = e.to_string();
            if e.is_connect() {
                SendError::NotAccepted(text)
            } else {
                SendError::NoAnswer(text)
            }
        })?;
        let status = response.status().as_u16();
        let id_header = response
            .headers()
            .get("x-message-id")
            .and_then(|v| v.to_str().ok())
            .map(String::from);
        let text: String = response.text().await.unwrap_or_default();
        if (200..300).contains(&status) {
            let body: Value = serde_json::from_str(&text).unwrap_or_default();
            return Ok(id_header.or_else(|| {
                ["id", "MessageID"]
                    .iter()
                    .find_map(|k| body[*k].as_str().map(String::from))
            }));
        }
        // Providers quote the address back in errors; that must not be stored.
        let why = format!(
            "HTTP {status}: {}",
            text.replace(to, "[address]").chars().take(300).collect::<String>()
        );
        Err(match status {
            401 | 403 | 429 | 503 => SendError::NotAccepted(why),
            500..=599 => SendError::NoAnswer(why),
            _ => SendError::Rejected(why),
        })
    }
}

async fn smtp(
    config: &Config,
    (host, port, username, tls): (&str, u16, Option<&str>, Tls),
    m: &Message,
    to: lettre::Address,
    c: &Rendered,
    unsubscribe: Option<String>,
) -> Result<Option<String>, SendError> {
    #[derive(Clone)]
    struct Unsubscribe(String);
    #[derive(Clone)]
    struct OneClick(String);
    macro_rules! raw_header {
        ($t:ident, $name:literal) => {
            impl header::Header for $t {
                fn name() -> header::HeaderName {
                    header::HeaderName::new_from_ascii_str($name)
                }
                fn parse(s: &str) -> Result<Self, Box<dyn std::error::Error + Send + Sync>> {
                    Ok($t(s.into()))
                }
                fn display(&self) -> header::HeaderValue {
                    header::HeaderValue::new(Self::name(), self.0.clone())
                }
            }
        };
    }
    raw_header!(Unsubscribe, "List-Unsubscribe");
    raw_header!(OneClick, "List-Unsubscribe-Post");
    #[derive(Clone)]
    struct Ours(String);
    #[derive(Clone)]
    struct SesTags(String);
    raw_header!(Ours, "X-PyOutreach-Message");
    raw_header!(SesTags, "X-SES-MESSAGE-TAGS");

    let address = to.to_string();
    let broken = |e: String| SendError::Rejected(e.replace(&address, "[address]"));
    let parse = |a: &str| a.parse::<Mailbox>().map_err(|e| broken(e.to_string()));
    let mut mail = lettre::Message::builder()
        .message_id(Some(format!("<{}@pyoutreach>", m.id)))
        .from(parse(c.from.as_ref().unwrap_or(&config.from))?)
        .to(Mailbox::new(None, to))
        .subject(c.subject.as_deref().unwrap_or_default())
        // Comes back in bounces and in Amazon SES's reports.
        .header(Ours(m.id.to_string()));
    if host.ends_with(".amazonaws.com") || host.ends_with(".amazonaws.com.cn") {
        mail = mail.header(SesTags(format!("message_id={}", m.id)));
    }
    if let Some(r) = &config.reply_to {
        mail = mail.reply_to(parse(r)?);
    }
    if let Some(u) = unsubscribe {
        mail = mail
            .header(Unsubscribe(u))
            .header(OneClick("List-Unsubscribe=One-Click".into()));
    }
    let mail = match &c.text {
        Some(t) => mail.multipart(MultiPart::alternative_plain_html(t.clone(), c.body.clone())),
        None => mail.singlepart(SinglePart::html(c.body.clone())),
    }
    .map_err(|e| broken(e.to_string()))?;

    let unavailable = |e: String| SendError::NotAccepted(e);
    let mut server = match tls {
        Tls::Implicit => AsyncSmtpTransport::<Tokio1Executor>::relay(host).map_err(|e| unavailable(e.to_string()))?,
        Tls::Starttls => {
            AsyncSmtpTransport::<Tokio1Executor>::starttls_relay(host).map_err(|e| unavailable(e.to_string()))?
        }
        Tls::None => AsyncSmtpTransport::<Tokio1Executor>::builder_dangerous(host),
    }
    .port(port)
    .timeout(Some(Duration::from_secs(15)));
    if let Some(u) = username {
        server = server.credentials(Credentials::new(
            u.into(),
            config.secret(m.tenant_id).map_err(unavailable)?,
        ));
    }
    match server.build().send(mail).await {
        Ok(_) => Ok(Some(m.id.to_string())),
        Err(e) => {
            let why = e.to_string().replace(&address, "[address]");
            // A 5xx answer is final, but 530 to 538 are about our own login.
            let login = e.status().is_some_and(|c| (530..=538).contains(&u16::from(c)));
            Err(if e.is_permanent() && !login {
                SendError::Rejected(why)
            } else if e.is_permanent() || e.is_transient() || why.starts_with("Connection error") {
                SendError::NotAccepted(why)
            } else {
                SendError::NoAnswer(why)
            })
        }
    }
}
