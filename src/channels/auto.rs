//! The assistant answering by itself. Off unless an administrator says about
//! which topics it may. The model only suggests; the rules here decide: an
//! answer that touches money, names an address we did not give, is about
//! something else, or comes with a doubt becomes a draft for a person. It
//! never writes first, and it is silent once a person has taken over.

use chrono::{DateTime, Duration, Utc};
use futures::StreamExt;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use uuid::Uuid;

use super::accounts::Account;
use super::assist::{Advice, NAME};
use super::conversations::{self, Conversation, To};
use super::replies::NewReply;
use super::{accounts, Outgoing, WhatsApp};
use crate::connect::{agents, channels};
use crate::customers::Standalone;
use crate::runner::ProfileSource;
use crate::{Error, Result};

const LEASE_MINUTES: i64 = 5;
const TRIES: i32 = 3;
/// Longer than this is not an answer to a simple question.
const MAX_ANSWER: usize = 1000;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Auto {
    /// What it may answer, such as "opening hours". Everything else is drafted.
    /// Can be empty for a registered agent, which has its own subject.
    #[serde(default)]
    pub topics: Vec<String>,
    /// A registered agent (see `connect::agents`) that is asked instead of Claude.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    /// On Slack and Teams: people who are not linked to an employee get
    /// answers too.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub strangers: bool,
    /// What it may know about the person: a name for it, and where it is in
    /// the profile, such as `{"plan": ["core/account@1.0", "plan"]}`.
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    pub facts: Map<String, Value>,
    /// Then a person has to look at the conversation.
    #[serde(default = "ten")]
    pub answers_a_day: i64,
    /// People often write one thing in several messages.
    #[serde(default = "eight")]
    pub wait_seconds: i64,
    /// Put before its first answer of the day, so that nobody takes it for a
    /// person.
    #[serde(default = "notice")]
    pub notice: String,
}

fn ten() -> i64 {
    10
}
fn eight() -> i64 {
    8
}
fn notice() -> String {
    "This is an automatic answer. Write \"person\" to talk to someone.".into()
}

impl Auto {
    pub fn check(&self) -> Result<(), String> {
        let short = |s: &str, max| (1..=max).contains(&s.trim().chars().count());
        let least = if self.agent.is_some() { 0 } else { 1 };
        if !(least..=30).contains(&self.topics.len()) || !self.topics.iter().all(|t| short(t, 80)) {
            return Err("assistant.auto needs 1 to 30 topics of at most 80 characters".into());
        }
        if self.facts.len() > 20
            || self
                .facts
                .values()
                .any(|p| !serde_json::from_value::<Vec<String>>(p.clone()).is_ok_and(|p| !p.is_empty()))
        {
            return Err("assistant.auto.facts names at most 20 places in the profile, each as a list of keys".into());
        }
        if !(1..=100).contains(&self.answers_a_day) || !(0..=300).contains(&self.wait_seconds) {
            return Err("assistant.auto: answers_a_day is 1 to 100, and wait_seconds 0 to 300".into());
        }
        if !short(&self.notice, 300) {
            return Err("assistant.auto.notice has 1 to 300 characters: people must know it is not a person".into());
        }
        Ok(())
    }

    /// Only what was named, whatever else the profile has.
    fn about(&self, profile: &Value) -> Value {
        let find = |path: &Value| {
            let path: Vec<String> = serde_json::from_value(path.clone()).ok()?;
            let v = path.iter().try_fold(profile, |v, k| v.get(k))?;
            (v.is_string() || v.is_number() || v.is_boolean()).then(|| v.clone())
        };
        let found = self.facts.iter().filter_map(|(k, p)| Some((k.clone(), find(p)?)));
        Value::Object(found.collect())
    }
}

/// Stems, in the languages people most often write to a business in. The model
/// is asked the same; this holds even when somebody talks it into something.
const MONEY: [&str; 44] = [
    "refund",
    "discount",
    "price",
    "pricing",
    "invoice",
    "payment",
    "pay ",
    "paid",
    "charge",
    "subscri",
    "cancel",
    "upgrade",
    "downgrade",
    "free of charge",
    "coupon",
    "voucher",
    "credit card",
    "bank",
    "iban",
    "erstatt",
    "rabatt",
    "preis",
    "rechnung",
    "zahl",
    "kündig",
    "abonn",
    "gutschein",
    "reembols",
    "descuento",
    "precio",
    "factura",
    "pago",
    "suscri",
    "desconto",
    "preço",
    "fatura",
    "assinatura",
    "rembours",
    "remise",
    "prix",
    "facture",
    "paiement",
    "résili",
    "annul",
];
const CURRENCIES: [&str; 14] = [
    "eur", "usd", "gbp", "inr", "chf", "jpy", "brl", "mxn", "aud", "cad", "aed", "pln", "sek", "euro",
];

fn about_money(text: &str) -> bool {
    let text = format!("{} ", text.to_lowercase());
    text.contains(['€', '$', '£', '¥', '₹', '%'])
        || MONEY.iter().any(|w| text.contains(w))
        || text
            .split(|c: char| !c.is_alphabetic())
            .any(|w| CURRENCIES.contains(&w) || w == "euros" || w == "dollar" || w == "dollars")
}

/// An address in the answer that is not in our own notes.
fn strange_address(answer: &str, notes: &str) -> bool {
    answer
        .split(|c: char| c.is_whitespace() || "()<>\"'".contains(c))
        .map(|w| w.trim_matches(|c: char| ".,;:!?".contains(c)))
        .filter(|w| w.contains("://") || w.to_lowercase().starts_with("www.") || w.contains('@'))
        .any(|w| !notes.contains(w))
}

#[derive(sqlx::FromRow)]
struct Asked {
    id: Uuid,
    seq: i64,
    body: String,
}

impl WhatsApp {
    /// A message came in: the assistant looks at it in a moment, if it may.
    pub(crate) async fn wake(&self, account: &Account, conversation: Uuid, now: DateTime<Utc>) -> Result<()> {
        let Some(auto) = account.config.assistant.as_ref().and_then(|a| a.auto.as_ref()) else {
            return Ok(());
        };
        sqlx::query(
            "UPDATE conversations SET auto_due_at=$2, auto_tries=0 WHERE id=$1 AND assigned_to IS NULL AND handover_reason IS NULL",
        )
        .bind(conversation)
        .bind(now + Duration::seconds(auto.wait_seconds))
        .execute(self.pool())
        .await?;
        Ok(())
    }

    pub async fn answer_due(&self, limit: i64) -> Result<usize> {
        let now = self.now();
        // The time is moved on first, so it is tried again if this one stops.
        let due: Vec<(Uuid, Uuid, i32)> = sqlx::query_as(
            "UPDATE conversations SET auto_due_at=$2, auto_tries=auto_tries+1 WHERE id IN (SELECT id FROM conversations
                WHERE auto_due_at <= $1 ORDER BY auto_due_at LIMIT $3 FOR UPDATE SKIP LOCKED) RETURNING tenant_id, id, auto_tries",
        )
        .bind(now)
        .bind(now + Duration::minutes(LEASE_MINUTES))
        .bind(limit)
        .fetch_all(self.pool())
        .await?;
        let n = due.len();
        futures::stream::iter(due)
            .for_each_concurrent(4, |(tenant, id, tries)| async move {
                match self.answer(tenant, id).await {
                    Ok(()) => {}
                    // Asked too often, or Claude cannot be reached.
                    Err(_) if tries < TRIES => {}
                    Err(e) => {
                        tracing::warn!(conversation = %id, error = %e, "the assistant did not answer by itself");
                        let why = "the assistant could not answer";
                        let handed = conversations::hand_over(self.pool(), tenant, id, To::Inbox, why, NAME, now).await;
                        if let Err(e) = handed {
                            tracing::error!(conversation = %id, error = %e, "nobody was asked to take over");
                        }
                        self.rest(id, None).await.ok();
                    }
                }
            })
            .await;
        Ok(n)
    }

    /// Done, unless something newer than `seq` came in meanwhile.
    async fn rest(&self, conversation: Uuid, seq: Option<i64>) -> Result<()> {
        sqlx::query(
            "UPDATE conversations SET auto_due_at=NULL WHERE id=$1 AND NOT EXISTS (SELECT 1 FROM conversation_messages
                WHERE conversation_id=$1 AND direction='in' AND seq > $2)",
        )
        .bind(conversation)
        .bind(seq.unwrap_or(i64::MAX))
        .execute(self.pool())
        .await?;
        Ok(())
    }

    async fn facts(&self, tenant: Uuid, c: &Conversation, auto: &Auto) -> Result<Value> {
        let Some(customer) = c.customer_id.as_ref().filter(|_| !auto.facts.is_empty()) else {
            return Ok(json!({}));
        };
        let profile = match &self.hub {
            Some(hub) => hub.profile(tenant, customer).await,
            None => Standalone(self.pool().clone()).profile(tenant, customer).await,
        };
        // It answers without them rather than not at all.
        Ok(profile.map_or_else(
            |e| {
                tracing::warn!(error = format!("{e:#}"), "the assistant has no profile to look at");
                json!({})
            },
            |p| auto.about(&p),
        ))
    }

    async fn await_agent(&self, id: Uuid) -> Result<()> {
        sqlx::query("UPDATE conversations SET auto_due_at=$2, auto_tries=0 WHERE id=$1 AND auto_due_at IS NOT NULL")
            .bind(id)
            .bind(self.now() + Duration::seconds(20))
            .execute(self.pool())
            .await?;
        Ok(())
    }

    /// What a registered agent answers. `None` while it is still thinking.
    async fn agent_advice(
        &self,
        tenant: Uuid,
        c: &Conversation,
        key: &str,
        message: Uuid,
        question: String,
        about: Value,
    ) -> Result<Option<Advice>> {
        let pool = self.pool();
        let agent = agents::get(pool, tenant, key).await?;
        let mut input = json!({"from": c.party, "channel": c.channel, "about": about, "summary": c.summary,
            "others_can_read_the_answer": c.thread.as_ref().is_some_and(|t| t["public"] == true)});
        if let Some(e) = &c.employee_id {
            input["employee_id"] = json!(e);
        }
        if agent.sees_history {
            let mut history = conversations::messages(pool, tenant, c.id, None, 30).await?;
            history.reverse();
            input["history"] = history
                .iter()
                .filter(|m| m.direction != "note" && !m.body.is_empty() && !question.ends_with(&m.body))
                .map(|m| json!({"from": if m.direction == "in" { "them" } else { "us" }, "at": m.created_at, "text": m.body}))
                .collect();
        }
        let q = agents::Question {
            agent: key,
            who: match c.party.as_str() {
                "employee" => agents::As::Employee(c.employee_id.as_deref()),
                _ => agents::As::Customer,
            },
            text: if question.trim().is_empty() {
                "(a file, without a text)".into()
            } else {
                question
            },
            input,
            conversation: Some(c.id),
            parent: None,
            key: format!("answer:{message}"),
        };
        let t = agents::ask(pool, tenant, q, self.now()).await?;
        let mut advice = Advice {
            summary: format!("Suggested by {}", agent.name),
            intent: String::new(),
            language: String::new(),
            needs_person: t.needs_person,
            reason: t.reason.unwrap_or_default(),
            reply: t.answer.unwrap_or_default(),
            topic: String::new(),
        };
        match t.state.as_str() {
            "queued" | "working" => return Ok(None),
            "done" => {}
            _ => {
                advice.needs_person = true;
                advice.reason = format!("the agent {} did not answer", agent.name);
            }
        }
        if !advice.needs_person && !agent.may_answer {
            advice.needs_person = true;
            advice.reason = format!("an answer of {} to look at", agent.name);
        }
        Ok(Some(advice))
    }

    async fn answer(&self, tenant: Uuid, id: Uuid) -> Result<()> {
        let (pool, now) = (self.pool(), self.now());
        let c = conversations::get(pool, tenant, id).await?;
        let elsewhere = match c.channel.as_str() {
            "whatsapp" => None,
            _ => channels::of(pool, &c, tenant).await?,
        };
        let account = match &elsewhere {
            Some(a) => Some(a.like_whatsapp()),
            None => accounts::at(pool, tenant, Some(&c.phone_number_id)).await?,
        };
        let setup = account.as_ref().and_then(|a| a.config.assistant.clone());
        let (Some(account), Some(setup)) = (account, setup) else {
            return self.rest(id, None).await;
        };
        let Some(auto) = setup.auto.clone() else {
            return self.rest(id, None).await;
        };
        let taken = c.assigned_to.is_some() || c.handover_reason.is_some();
        if taken || !c.window_open(now) || conversations::may_share(pool, tenant, &c).await.is_err() {
            return self.rest(id, None).await;
        }
        // What nobody has answered yet; all of it is one question.
        let open: Vec<Asked> = sqlx::query_as(
            "SELECT id, seq, body FROM conversation_messages WHERE conversation_id=$1 AND direction='in' AND origin IS NULL AND deleted_at IS NULL
                AND seq > COALESCE((SELECT max(seq) FROM conversation_messages WHERE conversation_id=$1 AND direction='out' AND origin IS DISTINCT FROM 'history'
                    AND status NOT IN ('failed','cancelled') AND (scheduled_for IS NULL OR scheduled_for <= $2)), 0)
             ORDER BY seq",
        )
        .bind(id)
        .bind(now)
        .fetch_all(pool)
        .await?;
        let Some(last) = open.last() else {
            return self.rest(id, None).await;
        };
        if account.stops(&last.body) {
            return self.rest(id, Some(last.seq)).await;
        }
        let (today, noticed): (i64, bool) = sqlx::query_as(
            "SELECT count(*), COALESCE(bool_or(created_at > $3), false) FROM conversation_messages WHERE conversation_id=$1 AND direction='out'
                AND author=$2 AND request_key LIKE 'auto:%' AND created_at > $3",
        )
        .bind(id)
        .bind(NAME)
        .bind(now - Duration::hours(24))
        .fetch_one(pool)
        .await?;
        if today >= auto.answers_a_day {
            let why = "the assistant has answered often today";
            conversations::hand_over(pool, tenant, id, To::Inbox, why, NAME, now).await?;
            return self.rest(id, Some(last.seq)).await;
        }
        let staff = c.party == "employee";
        let mut c = c;
        if let Some(a) = elsewhere.as_ref().filter(|_| staff) {
            c.employee_id = self.introduce(a, &c).await?;
            if c.employee_id.is_none() && !auto.strangers {
                let why = "it is not known which employee this is";
                conversations::hand_over(pool, tenant, id, To::Inbox, why, NAME, now).await?;
                return self.rest(id, Some(last.seq)).await;
            }
        }
        let about = self.facts(tenant, &c, &auto).await?;
        let advice = match &auto.agent {
            None => self.advise(tenant, &c, &account, &setup, Some((&auto, about))).await?,
            Some(key) => {
                let said = open.iter().map(|a| a.body.as_str()).collect::<Vec<_>>().join("\n");
                match self.agent_advice(tenant, &c, key, last.id, said, about).await? {
                    Some(a) => a,
                    // It is looked at again when the agent has answered.
                    None => return self.await_agent(id).await,
                }
            }
        };
        let reply = advice.reply.trim();
        let topic = advice.topic.trim().to_lowercase();
        let said = open.iter().map(|a| a.body.as_str()).collect::<Vec<_>>().join("\n");
        let doubt = if advice.needs_person {
            Some(match advice.reason.trim() {
                "" => "the assistant asks for a person".to_string(),
                why => why.to_string(),
            })
        } else if reply.is_empty() {
            Some("the assistant has no answer".into())
        } else if auto.agent.is_none() && !auto.topics.iter().any(|t| t.trim().to_lowercase() == topic) {
            Some("not one of the topics it may answer by itself".into())
        // Colleagues may talk about prices, and link to their own tools.
        } else if !staff && (about_money(reply) || about_money(&said)) {
            Some("it is about money or a contract".into())
        } else if staff && reply.chars().count() > 4 * MAX_ANSWER
            || !staff && (reply.chars().count() > MAX_ANSWER || strange_address(reply, &setup.instructions))
        {
            Some("the answer needs a look".into())
        } else {
            None
        };
        if let Some(why) = doubt {
            self.draft(tenant, &c, &advice, now).await?;
            conversations::hand_over(pool, tenant, id, To::Inbox, &why, NAME, now).await?;
            return self.rest(id, Some(last.seq)).await;
        }
        let body = if noticed {
            reply.to_string()
        } else {
            format!("{}\n\n{reply}", auto.notice.trim())
        };
        let r = NewReply {
            content: Outgoing::Text { body },
            reply_to: None,
            send_at: None,
        };
        let mut tx = pool.begin().await?;
        // Somebody may have taken over, or something new come in, while it was thinking.
        let still: Option<(i32,)> = sqlx::query_as(
            "SELECT unread FROM conversations c WHERE id=$1 AND assigned_to IS NULL AND handover_reason IS NULL AND NOT EXISTS (
                SELECT 1 FROM conversation_messages m WHERE m.conversation_id=c.id AND m.seq > $2 AND m.direction <> 'note'
                    AND m.status <> 'cancelled' AND (m.scheduled_for IS NULL OR m.scheduled_for <= $3)) FOR UPDATE",
        )
        .bind(id)
        .bind(last.seq)
        .bind(now)
        .fetch_optional(&mut *tx)
        .await?;
        let Some((unread,)) = still else {
            return self.rest(id, Some(last.seq)).await;
        };
        let key = format!("auto:{}", last.id);
        match self.reply_in(&mut tx, tenant, id, &r, Some(&key), NAME).await {
            Ok(_) => {}
            // Not allowed to write to them, or not now.
            Err(Error::Conflict(why)) => {
                drop(tx);
                conversations::hand_over(pool, tenant, id, To::Inbox, &why, NAME, now).await?;
                return self.rest(id, Some(last.seq)).await;
            }
            Err(e) => return Err(e),
        }
        // No person has read it yet.
        sqlx::query("UPDATE conversations SET unread=$2 WHERE id=$1")
            .bind(id)
            .bind(unread)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        self.rest(id, Some(last.seq)).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn money_and_strange_addresses_are_noticed() {
        for t in [
            "That is 20 €",
            "You get 10% off",
            "I will refund you",
            "Kostet 5 Euro",
            "Ihre Rechnung",
            "It costs 3 USD",
            "Quiero un reembolso",
        ] {
            assert!(about_money(t), "{t}");
        }
        for t in [
            "We are open from 9 to 5",
            "Yes, we have green tea",
            "Our shop is in Bonn",
        ] {
            assert!(!about_money(t), "{t}");
        }
        let notes = "See https://tea.example/hours or write to hi@tea.example.";
        assert!(!strange_address("Look at https://tea.example/hours.", notes));
        assert!(
            strange_address("Look at https://evil.example", notes)
                && strange_address("Write to me@evil.example", notes)
        );
        assert!(!strange_address("We open at 9:00.", notes));
    }

    #[test]
    fn it_knows_only_what_was_named() {
        let a: Auto =
            serde_json::from_value(json!({"topics": ["hours"], "facts": {"plan": ["a", "plan"], "all": ["a"]}}))
                .unwrap();
        a.check().unwrap();
        assert_eq!(
            a.about(&json!({"a": {"plan": "gold", "phone": "1"}})),
            json!({"plan": "gold"})
        );
        let bad: Auto = serde_json::from_value(json!({"topics": []})).unwrap();
        assert!(bad.check().is_err());
    }
}
