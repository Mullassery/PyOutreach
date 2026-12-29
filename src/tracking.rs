//! Links that come back here: clicks and opens of email, and one-click
//! unsubscribe. Off unless PYOUTREACH_PUBLIC_URL is set, and counting clicks
//! or opens is chosen per email provider.
//!
//! Every link is signed and carries its own destination, so it keeps working
//! after the message or the person is deleted, and cannot be pointed at
//! another site.

use base64::{engine::general_purpose::URL_SAFE_NO_PAD as B64, Engine};
use chrono::{DateTime, Duration, Utc};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use uuid::Uuid;

use crate::intake::{lock_customer, Event, Intake};
use crate::push::{open, seal};
use crate::studio::render;
use crate::templates::Rendered;
use crate::{Error, Result};

#[derive(Clone)]
pub struct Tracking {
    base: String,
    secret: String,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Kind {
    Clicked,
    Opened,
    Unsubscribed,
    Preferences,
    /// Only ever reported by a provider; there are no such links.
    Delivered,
    Bounced,
    Complained,
}
impl Kind {
    fn path(self) -> &'static str {
        match self {
            Kind::Clicked => "c",
            Kind::Opened => "o",
            Kind::Unsubscribed => "u",
            Kind::Preferences => "p",
            Kind::Delivered | Kind::Bounced | Kind::Complained => "-",
        }
    }
    fn event(self) -> &'static str {
        match self {
            Kind::Clicked => "email.clicked",
            Kind::Opened => "email.opened",
            Kind::Unsubscribed => "email.unsubscribed",
            Kind::Preferences => "email.preferences",
            Kind::Delivered => "email.delivered",
            Kind::Bounced => "email.bounced",
            Kind::Complained => "email.complained",
        }
    }
}

impl Tracking {
    pub fn new(base: &str, secret: &str) -> anyhow::Result<Self> {
        let url = reqwest::Url::parse(base)?;
        anyhow::ensure!(
            matches!(url.scheme(), "http" | "https") && url.query().is_none(),
            "it must be an http or https address"
        );
        anyhow::ensure!(secret.len() >= 32, "it also needs PYOUTREACH_CLIENT_SECRET");
        Ok(Tracking {
            base: base.trim_end_matches('/').into(),
            secret: secret.into(),
        })
    }

    fn link(&self, kind: Kind, message: Uuid, to: &str) -> String {
        let text = B64.encode(format!("{message} {to}"));
        let token = seal(&self.secret, kind.event(), &text);
        format!("{}/v1/t/{}/{token}", self.base, kind.path())
    }

    pub fn read(&self, kind: Kind, token: &str) -> Option<(Uuid, String)> {
        let text = B64.decode(open(&self.secret, kind.event(), token)?).ok()?;
        let text = String::from_utf8(text).ok()?;
        let (message, to) = text.split_once(' ')?;
        Some((Uuid::parse_str(message).ok()?, to.into()))
    }

    pub fn unsubscribe(&self, message: Uuid) -> String {
        self.link(Kind::Unsubscribed, message, "")
    }

    pub fn preferences(&self, message: Uuid) -> String {
        self.link(Kind::Preferences, message, "")
    }

    /// Where this server can be reached, for images it serves.
    pub fn base(&self) -> &str {
        &self.base
    }

    /// The same email with its web links and, if asked, a pixel of ours.
    pub fn apply(&self, message: Uuid, content: &Rendered, clicks: bool, opens: bool) -> Rendered {
        let mut content = content.clone();
        if clicks {
            content.body = replace_links(&content.body, |to| {
                // Unsubscribing is never counted as a click, nor slowed by one.
                if to.starts_with(render::UNSUBSCRIBE)
                    || to.starts_with(render::PREFERENCES)
                    || to.starts_with(&self.base)
                {
                    to.to_string()
                } else {
                    self.link(Kind::Clicked, message, to)
                }
            });
        }
        if opens {
            let pixel = format!(
                "<img src=\"{}\" width=\"1\" height=\"1\" alt=\"\">",
                self.link(Kind::Opened, message, "")
            );
            let at = content.body.to_ascii_lowercase().rfind("</body>");
            content.body.insert_str(at.unwrap_or(content.body.len()), &pixel);
        }
        content
    }
}

/// Puts each customer's own links where an email asks for them.
pub fn fill_links(
    content: &Rendered,
    unsubscribe: Option<&str>,
    preferences: Option<&str>,
) -> Result<Rendered, String> {
    let mut content = content.clone();
    let preferences = preferences.or(unsubscribe);
    for (mark, link) in [(render::UNSUBSCRIBE, unsubscribe), (render::PREFERENCES, preferences)] {
        let used = content.body.contains(mark) || content.text.as_ref().is_some_and(|t| t.contains(mark));
        if !used {
            continue;
        }
        let Some(link) = link else {
            return Err(
                "the email links to unsubscribe, which needs PYOUTREACH_PUBLIC_URL or the provider's unsubscribe_url"
                    .into(),
            );
        };
        let html = link.replace('&', "&amp;").replace('"', "&quot;");
        content.body = content.body.replace(mark, &html);
        content.text = content.text.map(|t| t.replace(mark, link));
    }
    Ok(content)
}

/// Rewrites the `href` of every `<a>` that leads to a web page.
fn replace_links(html: &str, new: impl Fn(&str) -> String) -> String {
    // Same length as `html`, so positions carry over.
    let lower = html.to_ascii_lowercase();
    let (mut out, mut copied, mut at) = (String::with_capacity(html.len() * 2), 0, 0);
    while let Some(tag) = lower[at..].find("<a").map(|i| at + i) {
        at = tag + 2;
        if !lower[at..].starts_with(|c: char| c.is_ascii_whitespace()) {
            continue;
        }
        let end = lower[at..].find('>').map_or(html.len(), |i| at + i);
        let Some(value) = attribute(&lower[at..end], "href").map(|(a, b)| (at + a, at + b)) else {
            continue;
        };
        let to = html[value.0..value.1].trim().replace("&amp;", "&");
        if to.to_ascii_lowercase().starts_with("http://") || to.to_ascii_lowercase().starts_with("https://") {
            out.push_str(&html[copied..value.0]);
            out.push_str(&new(&to));
            copied = value.1;
        }
        at = value.1;
    }
    out.push_str(&html[copied..]);
    out
}

/// Where the quoted value of an attribute begins and ends.
fn attribute(tag: &str, name: &str) -> Option<(usize, usize)> {
    let mut at = 0;
    loop {
        let found = at + tag[at..].find(name)?;
        at = found + name.len();
        if !tag[..found].ends_with(|c: char| c.is_ascii_whitespace() || c == '"' || c == '\'') {
            continue;
        }
        let rest = tag[at..].trim_start();
        let Some(rest) = rest.strip_prefix('=') else { continue };
        let rest = rest.trim_start();
        let quote = rest.chars().next().filter(|c| matches!(c, '"' | '\''))?;
        let begin = tag.len() - rest.len() + 1;
        return Some((begin, begin + tag[begin..].find(quote)?));
    }
}

/// Something that happened to a message, as our links or the provider say.
pub struct Happened<'a> {
    pub kind: Kind,
    pub message: Uuid,
    /// The page, for a click.
    pub to: &'a str,
    pub at: DateTime<Utc>,
    /// Known to be a mail app or scanner loading it, not a reader.
    pub machine: bool,
    /// Added to the event's data.
    pub detail: Value,
}

impl Happened<'_> {
    /// The same for every repeat, so one open is one event however often and
    /// by whomever it is reported. What machines do counts apart: a scanner
    /// opening the email as it arrives must not hide the reader's own open.
    fn event_id(&self, sent_at: DateTime<Utc>) -> Uuid {
        let early = self.at - sent_at < Duration::seconds(crate::sendtime::SCANNER_SECONDS);
        let engaged = matches!(self.kind, Kind::Opened | Kind::Clicked);
        let by = match (engaged && (self.machine || early), self.kind, &self.detail["permanent"]) {
            (true, ..) => ":machine",
            // A message may be put off first and bounce for good later.
            (_, Kind::Bounced, Value::Bool(true)) => ":permanent",
            _ => "",
        };
        let digest = Sha256::digest(format!("{}:{}:{}{by}", self.kind.event(), self.message, self.to));
        uuid::Builder::from_custom_bytes(digest[..16].try_into().expect("16 bytes")).into_uuid()
    }
}

/// Whether this was recorded before.
pub(crate) async fn known(pool: &PgPool, tenant: Uuid, h: &Happened<'_>, sent_at: DateTime<Utc>) -> Result<bool> {
    Ok(
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM event_inbox WHERE tenant_id=$1 AND event_id=$2)")
            .bind(tenant)
            .bind(h.event_id(sent_at))
            .fetch_one(pool)
            .await?,
    )
}

/// Our own link was used just now. Returns false if the message no longer
/// exists.
pub async fn record(intake: &Intake, kind: Kind, message: Uuid, to: &str) -> Result<bool> {
    record_as(intake, kind, message, to, false).await
}

pub async fn record_as(intake: &Intake, kind: Kind, message: Uuid, to: &str, machine: bool) -> Result<bool> {
    let happened = Happened {
        kind,
        message,
        to,
        at: intake.clock.now(),
        machine,
        detail: json!({}),
    };
    raise(intake, happened).await
}

/// Raises `email.clicked` and the like, which journeys can wait for and
/// analytics counts. Archived messages count too. Returns false if the
/// message no longer exists.
pub async fn raise(intake: &Intake, h: Happened<'_>) -> Result<bool> {
    type Found = (Uuid, String, String, Uuid, DateTime<Utc>);
    let found: Option<Found> = sqlx::query_as(
        "SELECT tenant_id, customer_id, node_id, journey_id, COALESCE(finished_at, created_at)
         FROM all_messages WHERE id=$1 AND channel='email'",
    )
    .bind(h.message)
    .fetch_optional(&intake.pool)
    .await?;
    let Some((tenant, customer, node, journey, sent_at)) = found else {
        return Ok(false);
    };
    let refusal = match h.kind {
        Kind::Unsubscribed => Some("unsubscribe link"),
        Kind::Complained => Some("spam complaint"),
        _ => None,
    };
    if let Some(source) = refusal {
        let (mut tx, customer) = lock_customer(&intake.pool, tenant, &customer).await?;
        sqlx::query(
            "INSERT INTO channel_permissions VALUES ($1,$2,'email',false,$4,$3)
             ON CONFLICT (tenant_id, customer_id, channel) DO UPDATE SET allowed=false, source=EXCLUDED.source, decided_at=$3",
        )
        .bind(tenant)
        .bind(&customer)
        .bind(intake.clock.now())
        .bind(source)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
    }
    // Queries can carry tokens or personal data, so only the page is kept.
    let page = h.to.split(['?', '#']).next().unwrap_or_default();
    let mut data = json!({"message_id": h.message, "journey_id": journey, "node_id": node});
    if !page.is_empty() {
        data["url"] = json!(page);
    }
    if h.machine {
        data["machine_open"] = json!(true);
    }
    if let (Some(data), Value::Object(more)) = (data.as_object_mut(), &h.detail) {
        data.extend(more.clone());
    }
    let event = Event {
        event_id: h.event_id(sent_at),
        event_type: h.kind.event().into(),
        customer_id: customer,
        occurred_at: h.at,
        data,
        batch_id: None,
    };
    match intake.event(tenant, event).await {
        Ok(_) => Ok(true),
        Err(Error::Erased) => Ok(false),
        Err(e) => Err(e),
    }
}

/// Apple Mail loads every image in advance, through servers that name
/// themselves only this. Gmail's proxy fetches when the reader opens.
pub fn loaded_in_advance(user_agent: &str) -> bool {
    user_agent.trim() == "Mozilla/5.0"
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn links_are_rewritten_and_nothing_else() {
        let t = Tracking::new("https://go.example/", &"s".repeat(32)).unwrap();
        let id = Uuid::new_v4();
        let html = "<html><body><A class='b' HREF = 'https://shop.example/a?x=1&amp;y=2'>é go</a>\
            <a href=\"mailto:a@b.c\">mail</a><abbr>x</abbr><a data-href=\"https://no.example\" href=\"https://yes.example\">y</a>\
            <a>none</a><img src=\"https://pic.example/1.png\"></body></html>";
        let given = Rendered {
            subject: None,
            body: html.into(),
            text: Some("https://shop.example".into()),
            link: None,
            from: None,
            whatsapp: None,
        };
        let out = t.apply(id, &given, true, true);
        assert!(out.body.contains("mailto:a@b.c") && out.body.contains("data-href=\"https://no.example\""));
        assert!(out.body.contains("https://pic.example/1.png") && !out.body.contains("shop.example"));
        assert!(out.body.ends_with("alt=\"\"></body></html>"));
        assert_eq!(out.text, given.text);
        let tokens: Vec<&str> = out
            .body
            .split("https://go.example/v1/t/c/")
            .skip(1)
            .map(|s| s.split(['"', '\'']).next().unwrap())
            .collect();
        assert_eq!(tokens.len(), 2);
        assert_eq!(
            t.read(Kind::Clicked, tokens[0]),
            Some((id, "https://shop.example/a?x=1&y=2".into()))
        );
        assert_eq!(
            t.read(Kind::Opened, tokens[0]),
            None,
            "one kind of link is no use as another"
        );
        assert_eq!(t.read(Kind::Clicked, &format!("x{}", tokens[0])), None);
        assert_eq!(t.apply(id, &given, false, false).body, html);
        // Broken markup is left alone rather than lost.
        for broken in ["<a href=\"https://x", "<a ", "<a href=https://x.example>x</a>", "<a"] {
            assert_eq!(replace_links(broken, |_| "!".into()), broken);
        }
    }
}
