//! Two-way messaging. Journeys and campaigns decide who gets what and when;
//! this sends it, receives the answers, keeps the history and deals with the
//! provider. It never starts a send on its own.
//!
//! * `meta`: Meta's Cloud API, the provider for WhatsApp.
//! * `accounts`: each tenant's number, and what state it is in.
//! * `wa_templates`: copies of the templates Meta approved, and what fills them.
//! * `inbound`: webhook items, stored first and processed with retries.
//! * `conversations`: the inbox: history, assignment, search.
//! * `replies`, `quick`: messages people write, with their own queue.
//! * `live`: tells open pages what changed.
//! * `gate`: what must hold just before a journey's WhatsApp message goes.
//! * `campaigns`: a journey made from a form, with its results.
//! * `watch`: lets a campaign grow day by day, and stops it when it does harm.
//! * `assist`, `proposals`, `mcp`: AI, which drafts and proposes but never sends.
//! * `routes`: HTTP.

pub mod accounts;
pub mod assist;
pub mod auto;
pub mod campaigns;
pub mod conversations;
pub mod files;
pub mod gate;
pub mod inbound;
pub mod live;
pub mod mcp;
pub mod meta;
pub mod proposals;
pub mod quick;
pub mod replies;
pub mod routes;
pub mod signup;
pub mod wa_templates;
pub mod watch;

use std::sync::Arc;

use async_trait::async_trait;
use axum::http::HeaderMap;
use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::PgPool;
use uuid::Uuid;

use crate::intake::Intake;
use crate::outbox::{Message, SendError};
use accounts::Account;
use wa_templates::MetaTemplate;

/// What to send, whatever the provider calls it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Outgoing {
    Text {
        body: String,
    },
    /// An approved template with its variables filled in.
    Template {
        #[serde(flatten)]
        filled: Filled,
    },
    Media {
        media: MediaKind,
        /// From an upload...
        #[serde(default, skip_serializing_if = "Option::is_none")]
        media_id: Option<String>,
        /// ...or an address the provider fetches it from.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        link: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        caption: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        filename: Option<String>,
    },
    /// Up to three buttons to answer with.
    Buttons {
        body: String,
        buttons: Vec<Choice>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        header: Option<Top>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        footer: Option<String>,
    },
    /// A menu of up to ten rows.
    List {
        body: String,
        /// Opens the menu.
        button: String,
        rows: Vec<Choice>,
        /// Only text.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        header: Option<Top>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        footer: Option<String>,
    },
    /// A button that opens a page.
    Link {
        body: String,
        button: String,
        url: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        header: Option<Top>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        footer: Option<String>,
    },
    Location {
        latitude: f64,
        longitude: f64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        address: Option<String>,
    },
    /// Asks where they are; they answer with a location.
    AskLocation {
        body: String,
    },
    Contacts {
        contacts: Vec<Card>,
    },
    /// To a message of theirs, by our id. An empty emoji takes it back.
    Reaction {
        message_id: Uuid,
        emoji: String,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Choice {
    pub id: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

/// What stands above a message with buttons: text, or a file.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Top {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub media: Option<MediaKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub media_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link: Option<String>,
}

/// A contact to pass on.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Card {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phone: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub email: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub company: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MediaKind {
    Image,
    Video,
    Audio,
    Document,
    Sticker,
}

impl MediaKind {
    pub fn as_str(self) -> &'static str {
        match self {
            MediaKind::Image => "image",
            MediaKind::Video => "video",
            MediaKind::Audio => "audio",
            MediaKind::Document => "document",
            MediaKind::Sticker => "sticker",
        }
    }
    /// Meta's limits.
    pub fn max_bytes(self) -> usize {
        match self {
            MediaKind::Image => 5 << 20,
            MediaKind::Video | MediaKind::Audio => 16 << 20,
            MediaKind::Document => 100 << 20,
            MediaKind::Sticker => 500 << 10,
        }
    }
    pub fn of(mime: &str) -> MediaKind {
        match mime.split('/').next().unwrap_or_default() {
            "image" if mime == "image/webp" => MediaKind::Sticker,
            "image" => MediaKind::Image,
            "video" => MediaKind::Video,
            "audio" => MediaKind::Audio,
            _ => MediaKind::Document,
        }
    }
}

/// A template's name and the finished text of each variable.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Filled {
    pub name: String,
    pub language: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub header: Option<Header>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub body: Vec<Param>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub buttons: Vec<Button>,
    /// Which of our numbers sends it: the main one, if it does not say. A
    /// person's answer goes from the conversation's own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub number: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Header {
    Text(Param),
    /// An https address the provider fetches.
    Media {
        kind: MediaKind,
        link: String,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Param {
    /// Only for templates with named variables.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Button {
    pub index: usize,
    /// `url` or `copy_code`.
    pub kind: String,
    pub value: String,
}

/// Who it goes to. Meta knows people by phone number, by its own id, or both.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Contact {
    pub phone: Option<String>,
    pub user_id: Option<String>,
}

pub struct Parcel<'a> {
    pub to: &'a Contact,
    pub content: &'a Outgoing,
    /// The provider's id of the message this answers, or reacts to.
    pub about: Option<&'a str>,
    /// Ours. The provider repeats it in its reports.
    pub reference: Uuid,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Accepted {
    pub provider_id: String,
    /// The number as the provider writes it, which may differ from ours.
    pub phone: Option<String>,
}

impl Accepted {
    /// The number the provider knows is the one its reports will name.
    pub fn contact(&self, asked: &Contact) -> Contact {
        Contact {
            phone: self.phone.clone().or_else(|| asked.phone.clone()),
            user_id: asked.user_id.clone(),
        }
    }
}

/// Why a call to the provider did not work, and what follows from it.
#[derive(Debug)]
pub struct Failure {
    pub kind: SendError,
    pub code: Option<i64>,
    /// Send nothing at all for this long.
    pub hold: Option<Duration>,
    /// Something the operator has to put right.
    pub issue: bool,
    /// The person wants no more marketing.
    pub stopped: bool,
}

impl From<SendError> for Failure {
    fn from(kind: SendError) -> Self {
        Failure {
            kind,
            code: None,
            hold: None,
            issue: false,
            stopped: false,
        }
    }
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.kind.fmt(f)
    }
}

pub struct Media {
    pub bytes: axum::body::Bytes,
    pub mime: String,
}

/// What the provider says about the number.
#[derive(Debug, Default, Clone)]
pub struct Standing {
    pub display_phone: Option<String>,
    pub verified_name: Option<String>,
    pub quality: Option<String>,
    pub daily_limit: Option<i32>,
}

/// One thing a webhook reported.
#[derive(Debug, Clone, PartialEq)]
pub struct Item {
    pub kind: &'static str,
    /// The same for every repeat of the same report.
    pub key: String,
    pub payload: Value,
}

/// A provider of two-way messaging. Reading past conversations is not part of
/// it: Meta cannot do that, so the history is what we recorded.
#[async_trait]
pub trait Provider: Send + Sync {
    async fn send(&self, account: &Account, parcel: Parcel<'_>) -> Result<Accepted, Failure>;
    async fn mark_read(&self, account: &Account, provider_id: &str) -> Result<(), Failure>;
    async fn upload(&self, account: &Account, media: Media, filename: &str) -> Result<String, Failure>;
    async fn download(&self, account: &Account, media_id: &str) -> Result<Media, Failure>;
    async fn templates(&self, account: &Account) -> Result<Vec<MetaTemplate>, Failure>;
    /// Hands a template in for approval: a new one, or a change to the one
    /// with that id. Returns what the provider says about it.
    async fn save_template(&self, account: &Account, id: Option<&str>, template: &Value) -> Result<Value, Failure>;
    /// With an id only that language, else every one of that name.
    async fn delete_template(&self, account: &Account, name: &str, id: Option<&str>) -> Result<(), Failure>;
    /// A sample file for a template's header. Returns what stands for it.
    async fn sample(&self, account: &Account, media: Media, filename: &str) -> Result<String, Failure>;
    /// What people see about the business.
    async fn profile(&self, account: &Account) -> Result<Value, Failure>;
    async fn set_profile(&self, account: &Account, profile: &Value) -> Result<(), Failure>;
    /// Of its API, for pages that talk to it themselves.
    fn version(&self) -> String;
    /// Meta's code for a token, after somebody signed in on a page.
    async fn trade(&self, app: &signup::Platform, code: &str) -> Result<String, Failure>;
    /// The ids of all numbers in the business account.
    async fn numbers(&self, account: &Account) -> Result<Vec<String>, Failure>;
    /// Has reports sent to `callback`, and with a PIN registers the number.
    async fn join(&self, account: &Account, callback: &str, verify: &str, pin: Option<&str>) -> Result<(), Failure>;
    /// With `number`, signs the number off from the provider's API. With
    /// `reports`, nothing about its business account is reported here any more.
    async fn leave(&self, account: &Account, number: bool, reports: bool) -> Result<(), Failure>;
    async fn check(&self, account: &Account) -> Result<Standing, Failure>;
    /// Whether the provider itself sent this. Nothing is read before it.
    fn genuine(&self, account: &Account, headers: &HeaderMap, body: &[u8]) -> Result<bool, String>;
    /// What it says about any of these numbers, all of one tenant.
    fn read(&self, accounts: &[Account], body: &[u8]) -> Result<Vec<Item>, String>;
    /// Asks for the conversations and contacts of a number that is also in
    /// the phone app. They come as reports. It can be asked once.
    async fn import(&self, account: &Account, what: Import) -> Result<(), Failure>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Import {
    Contacts,
    Messages,
}

/// Everything WhatsApp needs to do its work.
#[derive(Clone)]
pub struct WhatsApp {
    pub intake: Intake,
    pub provider: Arc<dyn Provider>,
    /// Set when PyCustomerHub owns profiles and consent.
    pub hub: Option<Arc<crate::hub::Hub>>,
    /// Tests point this at a local address.
    pub assistant_url: Option<String>,
    /// Other channels, and agents of other makers.
    pub connect: crate::connect::Connect,
}

impl WhatsApp {
    pub(crate) fn pool(&self) -> &PgPool {
        &self.intake.pool
    }
    pub(crate) fn now(&self) -> DateTime<Utc> {
        self.intake.clock.now()
    }

    /// A journey's message, on its way out of the outbox. `None` when the
    /// tenant has no number of its own.
    pub async fn deliver(&self, m: &Message) -> Result<Option<String>, SendError> {
        let trouble = |e: crate::Error| SendError::NotAccepted(e.to_string());
        let Some(account) = gate::sender(self.pool(), m).await.map_err(trouble)? else {
            return Ok(None);
        };
        let who = gate::contact(self.pool(), &account, &m.customer_id, &m.profile)
            .await
            .map_err(trouble)?;
        let (Some(who), Some(content)) = (who, &m.content) else {
            return Err(SendError::Rejected("there is no phone number to send to".into()));
        };
        let parcel = Parcel {
            to: &who,
            content: &conversations::outgoing(content),
            about: None,
            reference: m.id,
        };
        let accepted = match self.provider.send(&account, parcel).await {
            Ok(a) => a,
            Err(f) => {
                self.learn(&account, &who, &f).await.map_err(trouble)?;
                return Err(f.kind);
            }
        };
        // It is sent, so nothing that goes wrong now may say otherwise. A
        // delivery report adds what is missing here.
        let journeyed = conversations::Journeyed {
            outbox_id: m.id,
            customer: &m.customer_id,
            content,
            provider_id: &accepted.provider_id,
        };
        if let Err(e) = self.record_sent(&account, &accepted.contact(&who), journeyed).await {
            tracing::error!(message = %m.id, error = %e, "a sent message is missing from its conversation");
        }
        if let Err(e) = accounts::works(self.pool(), &account).await {
            tracing::warn!(error = %e, "could not note that WhatsApp works again");
        }
        Ok(Some(accepted.provider_id))
    }

    /// What a refusal says about the number, and about the person.
    async fn learn(&self, account: &Account, who: &Contact, f: &Failure) -> crate::Result<()> {
        accounts::note(self.pool(), account, f, self.now()).await?;
        if f.stopped {
            let mut tx = self.pool().begin().await?;
            let (id, _) = conversations::open(&mut tx, account, who, None, None, self.now()).await?;
            tx.commit().await?;
            self.stop_marketing(account.tenant_id, id, "stopped marketing in WhatsApp", self.now(), None)
                .await?;
        }
        Ok(())
    }
}

/// Phone numbers are compared and sent as digits with the country code.
/// `country` completes numbers written the national way, such as 0170...
pub fn phone(raw: &str, country: Option<&str>) -> Option<String> {
    let international = raw.trim_start().starts_with('+');
    if raw.chars().any(|c| !c.is_ascii_digit() && !"+-() ./\u{a0}".contains(c)) {
        return None;
    }
    let mut digits: String = raw.chars().filter(char::is_ascii_digit).collect();
    if !international {
        if let Some(rest) = digits.strip_prefix("00") {
            digits = rest.into();
        } else if let (Some(rest), Some(country)) = (digits.strip_prefix('0'), country) {
            digits = format!("{country}{rest}");
        }
    }
    ((8..=15).contains(&digits.len()) && !digits.starts_with('0')).then_some(digits)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn phone_numbers() {
        let d = |s| phone(s, None);
        assert_eq!(d("+49 (170) 123-4567").as_deref(), Some("491701234567"));
        assert_eq!(d("0049 170 1234567").as_deref(), Some("491701234567"));
        assert_eq!(phone("0170 1234567", Some("49")).as_deref(), Some("491701234567"));
        // Without the country nobody knows whose number that is.
        assert_eq!(d("0170 1234567"), None);
        for bad in [
            "",
            "12",
            "+0170",
            "ann@example.com",
            "123456789012345678",
            "4917012x4567",
        ] {
            assert_eq!(d(bad), None, "{bad}");
        }
    }

    #[test]
    fn outgoing_is_read_from_plain_json() {
        let o: Outgoing =
            serde_json::from_str(r#"{"type":"media","media":"image","link":"https://x.example/a.png"}"#).unwrap();
        assert!(matches!(
            o,
            Outgoing::Media {
                media: MediaKind::Image,
                ..
            }
        ));
        assert_eq!(MediaKind::of("image/png"), MediaKind::Image);
        assert_eq!(MediaKind::of("application/pdf"), MediaKind::Document);
    }
}
