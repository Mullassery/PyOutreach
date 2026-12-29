//! Meta's approved templates. The list is copied from Meta and never edited
//! here. A PyOutreach template can be tied to one: it then says, in Liquid,
//! what goes into each variable, so journeys, versions and sandboxes work
//! with it as with any other template.

use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sqlx::PgPool;
use uuid::Uuid;

use super::{accounts, Button, Filled, Header, MediaKind, Param, Provider};
use crate::graph::Channel;
use crate::templates::{self, Data, NewTemplate, Rendered, Template};
use crate::{audit, Error, Result};

/// Meta's own limit for one variable.
const MAX_PARAM: usize = 1024;

#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct MetaTemplate {
    pub name: String,
    pub language: String,
    pub meta_id: String,
    /// `APPROVED`, `PENDING`, `REJECTED`, `PAUSED`, `DISABLED`...
    pub status: String,
    /// `MARKETING`, `UTILITY` or `AUTHENTICATION`.
    pub category: String,
    pub quality: Option<String>,
    pub parameter_format: String,
    pub components: Value,
    pub synced_at: Option<DateTime<Utc>>,
}

const COLS: &str = "name, language, meta_id, status, category, quality, parameter_format, components, synced_at";

impl MetaTemplate {
    pub fn read(v: &Value) -> Option<MetaTemplate> {
        let text = |k: &str| v[k].as_str().map(String::from);
        Some(MetaTemplate {
            name: text("name")?,
            language: text("language")?,
            meta_id: text("id")?,
            status: text("status")?.to_uppercase(),
            category: text("category").unwrap_or_default().to_uppercase(),
            quality: v["quality_score"]["score"].as_str().map(String::from),
            parameter_format: text("parameter_format").unwrap_or_else(|| "POSITIONAL".into()),
            components: v["components"].clone(),
            synced_at: None,
        })
    }

    fn component(&self, kind: &str) -> Option<&Value> {
        self.components
            .as_array()?
            .iter()
            .find(|c| c["type"].as_str().is_some_and(|t| t.eq_ignore_ascii_case(kind)))
    }

    /// The body as Meta holds it, with `{{1}}` or `{{name}}` in it.
    pub fn body(&self) -> &str {
        self.component("BODY")
            .and_then(|b| b["text"].as_str())
            .unwrap_or_default()
    }

    /// What has to be filled in, or why it cannot be sent from here.
    pub fn slots(&self) -> Result<Slots, String> {
        let mut slots = Slots {
            named: self.parameter_format.eq_ignore_ascii_case("NAMED"),
            body: variables(self.body()),
            ..Default::default()
        };
        if let Some(h) = self.component("HEADER") {
            slots.header = match h["format"].as_str().unwrap_or("TEXT") {
                "TEXT" => variables(h["text"].as_str().unwrap_or_default())
                    .pop()
                    .map(HeaderSlot::Text),
                "IMAGE" => Some(HeaderSlot::Media(MediaKind::Image)),
                "VIDEO" => Some(HeaderSlot::Media(MediaKind::Video)),
                "DOCUMENT" => Some(HeaderSlot::Media(MediaKind::Document)),
                other => return Err(format!("templates with a {other} header are not supported")),
            };
        }
        let known = ["HEADER", "BODY", "FOOTER", "BUTTONS"];
        for c in self.components.as_array().into_iter().flatten() {
            let kind = c["type"].as_str().unwrap_or_default().to_uppercase();
            if !known.contains(&kind.as_str()) {
                return Err(format!("templates with a {kind} part are not supported"));
            }
        }
        let buttons = self.component("BUTTONS").and_then(|b| b["buttons"].as_array());
        for (index, b) in buttons.into_iter().flatten().enumerate() {
            let kind = match b["type"].as_str().unwrap_or_default() {
                "QUICK_REPLY" | "PHONE_NUMBER" => continue,
                "URL" if variables(b["url"].as_str().unwrap_or_default()).is_empty() => continue,
                // The code of an authentication template goes in as an address.
                "URL" | "OTP" => "url",
                "COPY_CODE" => "copy_code",
                other => return Err(format!("templates with a {other} button are not supported")),
            };
            slots.buttons.push((index, kind));
        }
        Ok(slots)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Slots {
    pub named: bool,
    pub header: Option<HeaderSlot>,
    /// In the order they first appear.
    pub body: Vec<String>,
    pub buttons: Vec<(usize, &'static str)>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum HeaderSlot {
    Text(String),
    Media(MediaKind),
}

/// The names between `{{` and `}}`, each once.
fn variables(text: &str) -> Vec<String> {
    let mut out: Vec<String> = vec![];
    for part in text.split("{{").skip(1) {
        if let Some((name, _)) = part.split_once("}}") {
            let name = name.trim().to_string();
            if !out.contains(&name) {
                out.push(name);
            }
        }
    }
    // `{{2}}` may come before `{{1}}`, but Meta reads the values in order.
    if out.iter().all(|n| n.parse::<u32>().is_ok()) {
        out.sort_by_key(|n| n.parse::<u32>().unwrap_or_default());
    }
    out
}

/// Puts a value in place of each variable, in one pass: a value that itself
/// looks like a variable stays as it is.
fn put(text: &str, value: impl Fn(&str) -> Option<String>) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find("{{") {
        out.push_str(&rest[..at]);
        let Some(end) = rest[at..].find("}}").map(|e| at + e) else {
            break;
        };
        match value(rest[at + 2..end].trim()) {
            Some(v) => out.push_str(&v),
            None => out.push_str(&rest[at..end + 2]),
        }
        rest = &rest[end + 2..];
    }
    out.push_str(rest);
    out
}

/// What somebody fills in when tying a template to Meta's.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Binding {
    /// The name at Meta.
    pub name: String,
    /// For customers whose own language has no approved version.
    pub language: String,
    /// Liquid: the header's variable, or the https address of its file.
    #[serde(default)]
    pub header: Option<String>,
    /// Liquid for each variable of the body, by its name or number.
    #[serde(default)]
    pub body: BTreeMap<String, String>,
    /// Liquid for each button that has a variable, by its place from 0.
    #[serde(default)]
    pub buttons: BTreeMap<usize, String>,
}

/// A binding as it is stored with a template version. It keeps Meta's text,
/// so an old version still shows what was sent.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Bound {
    pub name: String,
    pub language: String,
    pub category: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub header: Option<BoundHeader>,
    #[serde(default)]
    pub named: bool,
    pub body: Vec<(String, String)>,
    pub buttons: Vec<Button>,
    /// Meta's body text in each language.
    pub texts: BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BoundHeader {
    /// Set for a file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub media: Option<MediaKind>,
    pub name: String,
    pub value: String,
}

/// Meta refuses line breaks, tabs and long gaps inside a variable.
fn tidy(what: &str, s: &str) -> Result<String, String> {
    let s = s.split_whitespace().collect::<Vec<_>>().join(" ");
    match s.chars().count() {
        0 => Err(format!("{what} is empty")),
        n if n > MAX_PARAM => Err(format!("{what} is longer than {MAX_PARAM} characters")),
        _ => Ok(s),
    }
}

fn https(what: &str, s: &str) -> Result<String, String> {
    let s = s.trim();
    match reqwest::Url::parse(s) {
        Ok(u) if u.scheme() == "https" => Ok(s.into()),
        _ => Err(format!("{what} must be an https address")),
    }
}

impl Bound {
    fn new(b: &Binding, versions: &[MetaTemplate]) -> Result<Bound, String> {
        let own = versions.iter().find(|t| t.language == b.language).ok_or_else(|| {
            format!(
                "Meta has no template '{}' in '{}'; sync the templates first",
                b.name, b.language
            )
        })?;
        let slots = own.slots()?;
        let header = match (&slots.header, &b.header) {
            (None, None) => None,
            (None, Some(_)) => return Err("this template's header has nothing to fill in".into()),
            (Some(_), None) => return Err("say what goes into the header, in 'header'".into()),
            (Some(HeaderSlot::Text(name)), Some(v)) => Some(BoundHeader {
                media: None,
                name: name.clone(),
                value: v.clone(),
            }),
            (Some(HeaderSlot::Media(kind)), Some(v)) => Some(BoundHeader {
                media: Some(*kind),
                name: String::new(),
                value: v.clone(),
            }),
        };
        let mut body = vec![];
        for name in &slots.body {
            let value = b.body.get(name).filter(|v| !v.trim().is_empty());
            body.push((
                name.clone(),
                value
                    .ok_or_else(|| format!("say what goes into {{{{{name}}}}} of the body"))?
                    .clone(),
            ));
        }
        if let Some(extra) = b.body.keys().find(|k| !slots.body.contains(k)) {
            return Err(format!("the template's body has no {{{{{extra}}}}}"));
        }
        let mut buttons = vec![];
        for (index, kind) in &slots.buttons {
            let value = b
                .buttons
                .get(index)
                .ok_or_else(|| format!("say what goes into button {index}"))?;
            buttons.push(Button {
                index: *index,
                kind: kind.to_string(),
                value: value.clone(),
            });
        }
        if let Some(extra) = b.buttons.keys().find(|k| slots.buttons.iter().all(|s| s.0 != **k)) {
            return Err(format!("button {extra} has nothing to fill in"));
        }
        // Another language counts only if the same values fit it.
        let texts = versions
            .iter()
            .filter(|t| t.language == b.language || (t.status == "APPROVED" && t.slots().as_ref() == Ok(&slots)))
            .map(|t| (t.language.clone(), t.body().to_string()))
            .collect();
        Ok(Bound {
            name: b.name.clone(),
            language: b.language.clone(),
            category: own.category.clone(),
            header,
            named: slots.named,
            body,
            buttons,
            texts,
        })
    }

    /// The body with the Liquid in place of Meta's variables, for people to
    /// read and for finding out what data it needs.
    fn readable(&self) -> String {
        let text = self.texts.get(&self.language).map(String::as_str).unwrap_or_default();
        put(text, |n| self.body.iter().find(|b| b.0 == n).map(|b| b.1.clone()))
    }

    /// All its Liquid.
    pub fn liquid(&self) -> impl Iterator<Item = &str> {
        self.header
            .iter()
            .map(|h| h.value.as_str())
            .chain(self.body.iter().map(|b| b.1.as_str()))
            .chain(self.buttons.iter().map(|b| b.value.as_str()))
    }

    /// `de-AT` gets `de_AT`, then `de`, then the default.
    fn language_for(&self, wanted: &str) -> &str {
        let wanted = wanted.replace('-', "_").to_ascii_lowercase();
        let short = wanted.split('_').next().unwrap_or_default().to_string();
        [wanted, short]
            .iter()
            .find_map(|w| self.texts.keys().find(|l| l.to_ascii_lowercase() == *w))
            .unwrap_or(&self.language)
    }

    /// The finished message, or why it cannot be sent.
    pub fn render(&self, data: &Data) -> Result<Rendered, String> {
        let c = templates::customer(data.customer_id, data.profile);
        let language = ["language", "locale", "preferred_language"]
            .iter()
            .find_map(|k| c[*k].as_str());
        let language = self.language_for(language.unwrap_or_default());
        let fill = |what: &str, liquid: &str| templates::render_plain(liquid, data).map_err(|e| format!("{what}: {e}"));
        let param = |name: &str, liquid: &str| -> Result<Param, String> {
            let what = format!("variable {name}");
            Ok(Param {
                name: self.named.then(|| name.to_string()),
                text: tidy(&what, &fill(&what, liquid)?)?,
            })
        };
        let header = match &self.header {
            None => None,
            Some(h) => Some(match h.media {
                Some(kind) => Header::Media {
                    kind,
                    link: https("the header's file", &fill("the header", &h.value)?)?,
                },
                None => Header::Text(param(&h.name, &h.value)?),
            }),
        };
        let body = self
            .body
            .iter()
            .map(|(n, l)| param(n, l))
            .collect::<Result<Vec<_>, _>>()?;
        let mut buttons = vec![];
        for b in &self.buttons {
            let what = format!("button {}", b.index);
            buttons.push(Button {
                value: tidy(&what, &fill(&what, &b.value)?)?,
                ..b.clone()
            });
        }
        let text = self.texts.get(language).map(String::as_str).unwrap_or_default();
        let shown = put(text, |n| {
            let at = self.body.iter().position(|b| b.0 == n)?;
            Some(body[at].text.clone())
        });
        Ok(Rendered {
            body: shown,
            whatsapp: Some(Filled {
                name: self.name.clone(),
                language: language.into(),
                header,
                body,
                buttons,
            }),
            ..Default::default()
        })
    }
}

pub async fn list(pool: &PgPool, tenant: Uuid) -> Result<Vec<MetaTemplate>> {
    Ok(sqlx::query_as(&format!(
        "SELECT {COLS} FROM whatsapp_templates WHERE tenant_id=$1 ORDER BY name, language"
    ))
    .bind(tenant)
    .fetch_all(pool)
    .await?)
}

async fn versions(pool: &PgPool, tenant: Uuid, name: &str) -> Result<Vec<MetaTemplate>> {
    Ok(sqlx::query_as(&format!(
        "SELECT {COLS} FROM whatsapp_templates WHERE tenant_id=$1 AND name=$2 ORDER BY language"
    ))
    .bind(tenant)
    .bind(name)
    .fetch_all(pool)
    .await?)
}

pub async fn one(pool: &PgPool, tenant: Uuid, name: &str, language: &str) -> Result<Option<MetaTemplate>> {
    Ok(sqlx::query_as(&format!(
        "SELECT {COLS} FROM whatsapp_templates WHERE tenant_id=$1 AND name=$2 AND language=$3"
    ))
    .bind(tenant)
    .bind(name)
    .bind(language)
    .fetch_optional(pool)
    .await?)
}

/// Makes the copy here equal to Meta's list.
pub async fn sync(pool: &PgPool, provider: &dyn Provider, tenant: Uuid, now: DateTime<Utc>) -> Result<usize> {
    let account = accounts::need(pool, tenant).await?;
    let found = match provider.templates(&account).await {
        Ok(t) => t,
        Err(f) => {
            accounts::note(pool, tenant, &f, now).await?;
            return Err(Error::Conflict(format!("Meta did not list the templates: {f}")));
        }
    };
    // A deleted and remade template can be listed twice.
    let mut wanted: BTreeMap<(String, String), MetaTemplate> = BTreeMap::new();
    for t in found {
        let key = (t.name.clone(), t.language.clone());
        if wanted.get(&key).is_none_or(|old| old.status != "APPROVED") {
            wanted.insert(key, t);
        }
    }
    let mut tx = pool.begin().await?;
    // Two syncs at once, or one while the account is taken away.
    let current: Option<String> =
        sqlx::query_scalar("SELECT waba_id FROM whatsapp_accounts WHERE tenant_id=$1 FOR UPDATE")
            .bind(tenant)
            .fetch_optional(&mut *tx)
            .await?;
    if current.as_deref() != Some(account.waba_id.as_str()) {
        return Err(Error::Conflict(
            "the WhatsApp settings changed meanwhile; try again".into(),
        ));
    }
    sqlx::query("DELETE FROM whatsapp_templates WHERE tenant_id=$1")
        .bind(tenant)
        .execute(&mut *tx)
        .await?;
    for t in wanted.values() {
        sqlx::query(
            "INSERT INTO whatsapp_templates (tenant_id, name, language, meta_id, status, category, quality, parameter_format,
                components, synced_at) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10)",
        )
        .bind(tenant)
        .bind(&t.name)
        .bind(&t.language)
        .bind(&t.meta_id)
        .bind(&t.status)
        .bind(&t.category)
        .bind(&t.quality)
        .bind(&t.parameter_format)
        .bind(&t.components)
        .bind(now)
        .execute(&mut *tx)
        .await?;
    }
    sqlx::query("UPDATE whatsapp_accounts SET templates_synced_at=$2 WHERE tenant_id=$1")
        .bind(tenant)
        .bind(now)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(wanted.len())
}

async fn bind(pool: &PgPool, tenant: Uuid, b: &Binding) -> Result<(Bound, NewTemplate)> {
    accounts::need(pool, tenant).await?;
    let bound = Bound::new(b, &versions(pool, tenant, &b.name).await?).map_err(Error::Invalid)?;
    for l in bound.liquid() {
        templates::check_liquid(l).map_err(Error::Invalid)?;
    }
    let content = NewTemplate {
        channel: Channel::Whatsapp,
        subject: None,
        body: bound.readable(),
        text: None,
        link: None,
    };
    Ok((bound, content))
}

/// Saves a PyOutreach template that stands for one of Meta's.
pub async fn save(
    pool: &PgPool,
    tenant: Uuid,
    key: &str,
    b: &Binding,
    actor: &str,
    now: DateTime<Utc>,
) -> Result<Template> {
    templates::check_key(key)?;
    let (bound, content) = bind(pool, tenant, b).await?;
    let mut tx = pool.begin().await?;
    let extra = templates::Extra::Whatsapp(&bound);
    let saved = templates::save_in(&mut tx, tenant, key, &content, extra, actor, now).await?;
    let detail = json!({"version": saved.version, "name": b.name, "language": b.language});
    audit(&mut tx, now, tenant, actor, "whatsapp.template", key, detail).await?;
    tx.commit().await?;
    Ok(saved)
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Try {
    pub template: Binding,
    #[serde(default)]
    pub profile: Value,
    #[serde(default)]
    pub event: Value,
    #[serde(default)]
    pub vars: Value,
}

/// What it would send for sample data.
pub async fn preview(pool: &PgPool, tenant: Uuid, t: &Try) -> Result<Rendered> {
    let (bound, _) = bind(pool, tenant, &t.template).await?;
    let data = Data {
        customer_id: "preview",
        profile: &t.profile,
        event: &t.event,
        vars: &t.vars,
        more: &Value::Null,
    };
    bound.render(&data).map_err(Error::Invalid)
}

/// Checks a template somebody filled in by hand, and returns it with the text
/// the customer will read.
pub async fn check_filled(pool: &PgPool, tenant: Uuid, f: &Filled) -> Result<(MetaTemplate, Filled, String)> {
    let invalid = |m: String| Error::Invalid(m);
    let t = one(pool, tenant, &f.name, &f.language)
        .await?
        .ok_or_else(|| invalid(format!("Meta has no template '{}' in '{}'", f.name, f.language)))?;
    if t.status != "APPROVED" {
        return Err(Error::Conflict(format!(
            "the template '{}' is {} at Meta",
            t.name,
            t.status.to_lowercase()
        )));
    }
    let slots = t.slots().map_err(invalid)?;
    if f.body.len() != slots.body.len() {
        return Err(invalid(format!("the body needs {} values", slots.body.len())));
    }
    let mut out = f.clone();
    for (p, name) in out.body.iter_mut().zip(&slots.body) {
        // Named values are put in the template's order, whoever sent them.
        if slots.named {
            let given = f.body.iter().find(|g| g.name.as_deref() == Some(name.as_str()));
            *p = given
                .ok_or_else(|| invalid(format!("say what goes into {{{{{name}}}}}")))?
                .clone();
        } else {
            p.name = None;
        }
        p.text = tidy(&format!("variable {name}"), &p.text).map_err(invalid)?;
    }
    match (&slots.header, &mut out.header) {
        (None, None) => {}
        (Some(HeaderSlot::Text(name)), Some(Header::Text(p))) => {
            p.name = slots.named.then(|| name.clone());
            p.text = tidy("the header", &p.text).map_err(invalid)?;
        }
        (Some(HeaderSlot::Media(kind)), Some(Header::Media { kind: given, link })) if kind == given => {
            *link = https("the header's file", link).map_err(invalid)?;
        }
        _ => return Err(invalid("the header does not fit the template".into())),
    }
    let given: Vec<(usize, &str)> = out.buttons.iter().map(|b| (b.index, b.kind.as_str())).collect();
    if given != slots.buttons {
        return Err(invalid(format!("{} buttons need a value", slots.buttons.len())));
    }
    for b in &mut out.buttons {
        b.value = tidy(&format!("button {}", b.index), &b.value).map_err(invalid)?;
    }
    let text = put(t.body(), |n| {
        slots.body.iter().position(|b| b == n).map(|i| out.body[i].text.clone())
    });
    Ok((t, out, text))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn meta(language: &str, body: &str) -> MetaTemplate {
        MetaTemplate::read(
            &json!({"id": "1", "name": "sale", "language": language, "status": "APPROVED",
            "category": "MARKETING", "components": [
                {"type": "HEADER", "format": "IMAGE"}, {"type": "BODY", "text": body},
                {"type": "BUTTONS", "buttons": [{"type": "QUICK_REPLY", "text": "Stop"},
                    {"type": "URL", "text": "Shop", "url": "https://shop.example/{{1}}"}]}]}),
        )
        .unwrap()
    }

    fn binding() -> Binding {
        serde_json::from_value(
            json!({"name": "sale", "language": "en_US", "header": "https://x.example/a.png",
            "body": {"1": "{{ customer.first_name }}", "2": "{{ event.code }}"}, "buttons": {"1": "{{ event.code }}"}}),
        )
        .unwrap()
    }

    #[test]
    fn a_binding_fills_the_customers_language() {
        let versions = [
            meta("en_US", "Hi {{1}}, use {{2}}"),
            meta("de", "{{2}} ist Ihr Code, {{1}}"),
            meta("fr", "Bonjour {{1}}"),
        ];
        let b = Bound::new(&binding(), &versions).unwrap();
        // French takes other values, so it is left out.
        assert_eq!(b.texts.keys().collect::<Vec<_>>(), ["de", "en_US"]);
        assert_eq!(b.readable(), "Hi {{ customer.first_name }}, use {{ event.code }}");
        let (profile, event) = (
            json!({"first_name": "Ann {{2}}\n B", "language": "de-AT"}),
            json!({"code": "X1"}),
        );
        let data = Data {
            customer_id: "c",
            profile: &profile,
            event: &event,
            vars: &Value::Null,
            more: &Value::Null,
        };
        let r = b.render(&data).unwrap();
        assert_eq!(r.body, "X1 ist Ihr Code, Ann {{2}} B");
        let f = r.whatsapp.unwrap();
        assert_eq!((f.language.as_str(), f.body[0].text.as_str()), ("de", "Ann {{2}} B"));
        assert_eq!(
            f.buttons,
            [Button {
                index: 1,
                kind: "url".into(),
                value: "X1".into()
            }]
        );
        let e = b
            .render(&Data {
                event: &Value::Null,
                ..data
            })
            .unwrap_err();
        assert!(e.contains("variable 2"), "{e}");
    }

    #[test]
    fn a_binding_must_fit() {
        let v = [meta("en_US", "Hi {{1}}, use {{2}}")];
        let mut b = binding();
        b.body.remove("2");
        assert!(Bound::new(&b, &v).unwrap_err().contains("{{2}}"));
        let mut b = binding();
        b.body.insert("3".into(), "x".into());
        assert!(Bound::new(&b, &v).unwrap_err().contains("{{3}}"));
        let mut b = binding();
        b.buttons.clear();
        assert!(Bound::new(&b, &v).unwrap_err().contains("button 1"));
        let mut b = binding();
        b.language = "es".into();
        assert!(Bound::new(&b, &v).is_err());
        let mut t = meta("en_US", "x");
        t.components = json!([{"type": "CAROUSEL"}]);
        assert!(t.slots().is_err());
    }
}
