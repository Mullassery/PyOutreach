//! Links that come back here: clicks and opens of email, and one-click
//! unsubscribe. Off unless PYOUTREACH_PUBLIC_URL is set, and counting clicks
//! or opens is chosen per email provider.
//!
//! Every link is signed and carries its own destination, so it keeps working
//! after the message or the person is deleted, and cannot be pointed at
//! another site.

use base64::{engine::general_purpose::URL_SAFE_NO_PAD as B64, Engine};
use serde_json::json;
use sha2::{Digest, Sha256};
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
}
impl Kind {
    fn path(self) -> &'static str {
        match self {
            Kind::Clicked => "c",
            Kind::Opened => "o",
            Kind::Unsubscribed => "u",
            Kind::Preferences => "p",
        }
    }
    fn event(self) -> &'static str {
        match self {
            Kind::Clicked => "email.clicked",
            Kind::Opened => "email.opened",
            Kind::Unsubscribed => "email.unsubscribed",
            Kind::Preferences => "email.preferences",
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

/// Raises `email.clicked` and the like, which journeys can wait for and
/// analytics counts. Returns false if the message no longer exists.
pub async fn record(intake: &Intake, kind: Kind, message: Uuid, to: &str) -> Result<bool> {
    let found: Option<(Uuid, String, String, Uuid)> = sqlx::query_as(
        "SELECT o.tenant_id, o.customer_id, o.node_id, e.journey_id FROM outbox_messages o JOIN executions e ON e.id=o.execution_id
         WHERE o.id=$1 AND o.channel='email'",
    )
    .bind(message)
    .fetch_optional(&intake.pool)
    .await?;
    let Some((tenant, customer, node, journey)) = found else {
        return Ok(false);
    };
    let now = intake.clock.now();
    if kind == Kind::Unsubscribed {
        let (mut tx, customer) = lock_customer(&intake.pool, tenant, &customer).await?;
        sqlx::query(
            "INSERT INTO channel_permissions VALUES ($1,$2,'email',false,'unsubscribe link',$3)
             ON CONFLICT (tenant_id, customer_id, channel) DO UPDATE SET allowed=false, source=EXCLUDED.source, decided_at=$3",
        )
        .bind(tenant)
        .bind(&customer)
        .bind(now)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
    }
    // Repeated clicks on one link are one event. Queries can carry tokens or
    // personal data, so only the page is kept.
    let digest = Sha256::digest(format!("{}:{message}:{to}", kind.event()));
    let page = to.split(['?', '#']).next().unwrap_or_default();
    let mut data = json!({"message_id": message, "journey_id": journey, "node_id": node});
    if !page.is_empty() {
        data["url"] = json!(page);
    }
    let event = Event {
        event_id: uuid::Builder::from_custom_bytes(digest[..16].try_into().expect("16 bytes")).into_uuid(),
        event_type: kind.event().into(),
        customer_id: customer,
        occurred_at: now,
        data,
        batch_id: None,
    };
    match intake.event(tenant, event).await {
        Ok(_) => Ok(true),
        Err(Error::Erased) => Ok(false),
        Err(e) => Err(e),
    }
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
