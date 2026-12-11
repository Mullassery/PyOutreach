//! Message templates, written in Liquid. Saving one makes a new version; a
//! published journey keeps the versions it was published with, so editing a
//! template never changes a running journey.
//!
//! Templates see `profile`, `event`, `vars` and `customer_id`:
//!
//! ```liquid
//! Hi {{ profile["core/person@1.0"].first_name | default: "there" }},
//! {% for item in event.items %}- {{ item.name }}
//! {% endfor %}
//! ```
//!
//! Two deliberate differences from plain Liquid. A value that is missing and
//! has no `default` stops the message, so nobody gets "Hi ,". And in an email
//! body every value is HTML-escaped already. Guard a list that may be absent
//! with `{% if event.items %}`, since looping over nothing stops it too.

// Liquid's own traits still use the alias it deprecated.
#![allow(deprecated)]

use std::collections::BTreeMap;
use std::fmt;
use std::sync::OnceLock;

use liquid_core::{
    Display_filter, Expression, Filter, FilterParameters, FilterReflection, FromFilterParameters, ParseFilter, Runtime,
};

use chrono::{DateTime, Utc};
use liquid::model::{ArrayView, DisplayCow, KStringCow, ObjectView, ScalarCow, State, Value as LiquidValue, ValueView};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sqlx::PgPool;
use uuid::Uuid;

use crate::graph::Channel;
use crate::{audit, Error, Result};

#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct Template {
    pub key: String,
    pub version: i32,
    #[sqlx(flatten)]
    #[serde(flatten)]
    pub content: NewTemplate,
    pub created_by: String,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize, sqlx::FromRow)]
#[serde(deny_unknown_fields)]
pub struct NewTemplate {
    #[sqlx(try_from = "String")]
    pub channel: Channel,
    /// Email subject or push title.
    pub subject: Option<String>,
    /// HTML for email, plain text for everything else.
    pub body: String,
    /// Plain-text alternative for email.
    pub text: Option<String>,
    /// Opened when a push is tapped.
    pub link: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Rendered {
    pub subject: Option<String>,
    pub body: String,
    pub text: Option<String>,
    pub link: Option<String>,
}

const COLS: &str = "key, version, channel, subject, body, text, link, created_by, created_at";

pub async fn save(
    pool: &PgPool,
    tenant: Uuid,
    key: &str,
    t: &NewTemplate,
    actor: &str,
    now: DateTime<Utc>,
) -> Result<Template> {
    if key.trim().is_empty() || key.len() > 200 {
        return Err(Error::Invalid(
            "a template needs a key of at most 200 characters".into(),
        ));
    }
    t.check()?;
    let mut tx = pool.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 2))")
        .bind(format!("{tenant}:{key}"))
        .execute(&mut *tx)
        .await?;
    let saved: Template = sqlx::query_as(&format!(
        "INSERT INTO templates (tenant_id, key, version, channel, subject, body, text, link, created_by, created_at)
         VALUES ($1,$2,(SELECT COALESCE(MAX(version),0)+1 FROM templates WHERE tenant_id=$1 AND key=$2),$3,$4,$5,$9,$6,$7,$8) RETURNING {COLS}"
    ))
    .bind(tenant)
    .bind(key)
    .bind(t.channel.as_str())
    .bind(&t.subject)
    .bind(&t.body)
    .bind(&t.link)
    .bind(actor)
    .bind(now)
    .bind(&t.text)
    .fetch_one(&mut *tx)
    .await?;
    audit(
        &mut tx,
        now,
        tenant,
        actor,
        "template.save",
        key,
        json!({"version": saved.version}),
    )
    .await?;
    tx.commit().await?;
    Ok(saved)
}

/// The latest version of every template.
pub async fn list(pool: &PgPool, tenant: Uuid) -> Result<Vec<Template>> {
    Ok(sqlx::query_as(&format!(
        "SELECT DISTINCT ON (key) {COLS} FROM templates WHERE tenant_id=$1 ORDER BY key, version DESC"
    ))
    .bind(tenant)
    .fetch_all(pool)
    .await?)
}

/// One version, or the latest.
pub async fn get(pool: &PgPool, tenant: Uuid, key: &str, version: Option<i32>) -> Result<Template> {
    sqlx::query_as(&format!(
        "SELECT {COLS} FROM templates WHERE tenant_id=$1 AND key=$2 AND ($3::int IS NULL OR version=$3) ORDER BY version DESC LIMIT 1"
    ))
    .bind(tenant)
    .bind(key)
    .bind(version)
    .fetch_optional(pool)
    .await?
    .ok_or(Error::NotFound("template"))
}

// ---- Rendering ----

/// Marks output that came from a missing value. A private-use character, so
/// it survives filters such as `upcase` and cannot occur in real text.
const MISSING: &str = "\u{F8FF}";

/// Liquid data that answers "missing" instead of failing, so `default` and
/// `if` work on absent fields the way they do in Liquid everywhere else.
#[derive(Debug, Clone)]
struct View {
    value: LiquidValue,
    inner: Inner,
}
#[derive(Debug, Clone)]
enum Inner {
    Missing,
    Scalar,
    Object(BTreeMap<String, View>),
    Array(Vec<View>),
}

fn missing() -> &'static View {
    static M: OnceLock<View> = OnceLock::new();
    M.get_or_init(|| View {
        value: LiquidValue::Nil,
        inner: Inner::Missing,
    })
}

impl View {
    /// Null and blank count as missing.
    fn new(v: &Value, text: &dyn Fn(&str) -> String) -> View {
        let inner = match v {
            Value::Null => return missing().clone(),
            Value::String(s) if s.trim().is_empty() => return missing().clone(),
            Value::Object(o) => Inner::Object(o.iter().map(|(k, v)| (k.clone(), View::new(v, text))).collect()),
            Value::Array(a) => Inner::Array(a.iter().map(|v| View::new(v, text)).collect()),
            Value::String(s) => {
                return View {
                    value: LiquidValue::scalar(text(s)),
                    inner: Inner::Scalar,
                }
            }
            _ => Inner::Scalar,
        };
        let value = match &inner {
            Inner::Object(o) => {
                // Left out, so reading it inside a loop is an error, not a blank.
                let present = o.iter().filter(|(_, v)| !v.is_missing());
                LiquidValue::Object(present.map(|(k, v)| (k.clone().into(), v.value.clone())).collect())
            }
            Inner::Array(a) => LiquidValue::Array(a.iter().map(|v| v.value.clone()).collect()),
            _ => liquid::model::to_value(v).unwrap_or_default(),
        };
        View { value, inner }
    }
    fn is_missing(&self) -> bool {
        matches!(self.inner, Inner::Missing)
    }
}

impl ValueView for View {
    fn as_debug(&self) -> &dyn fmt::Debug {
        self
    }
    fn render(&self) -> DisplayCow<'_> {
        if self.is_missing() {
            DisplayCow::Borrowed(&MISSING)
        } else {
            self.value.render()
        }
    }
    fn source(&self) -> DisplayCow<'_> {
        self.value.source()
    }
    fn type_name(&self) -> &'static str {
        self.value.type_name()
    }
    fn query_state(&self, state: State) -> bool {
        self.value.query_state(state)
    }
    fn to_kstr(&self) -> KStringCow<'_> {
        if self.is_missing() {
            KStringCow::from_static(MISSING)
        } else {
            self.value.to_kstr()
        }
    }
    // Liquid copies a value before printing or filtering it, but looks at
    // the original for `if` and `for`. So the copy carries the mark.
    fn to_value(&self) -> LiquidValue {
        if self.is_missing() {
            LiquidValue::scalar(MISSING)
        } else {
            self.value.clone()
        }
    }
    fn as_scalar(&self) -> Option<ScalarCow<'_>> {
        self.value.as_scalar()
    }
    fn as_array(&self) -> Option<&dyn ArrayView> {
        matches!(self.inner, Inner::Array(_)).then_some(self)
    }
    fn as_object(&self) -> Option<&dyn ObjectView> {
        matches!(self.inner, Inner::Object(_) | Inner::Missing).then_some(self)
    }
}

impl View {
    fn items(&self) -> &[View] {
        match &self.inner {
            Inner::Array(a) => a,
            _ => &[],
        }
    }
    fn fields(&self) -> impl Iterator<Item = (&String, &View)> {
        match &self.inner {
            Inner::Object(o) => Some(o.iter()),
            _ => None,
        }
        .into_iter()
        .flatten()
    }
}

impl ArrayView for View {
    fn as_value(&self) -> &dyn ValueView {
        self
    }
    fn size(&self) -> i64 {
        self.items().len() as i64
    }
    fn values<'k>(&'k self) -> Box<dyn Iterator<Item = &'k dyn ValueView> + 'k> {
        Box::new(self.items().iter().map(|v| v as &dyn ValueView))
    }
    fn contains_key(&self, _: i64) -> bool {
        true
    }
    fn get(&self, index: i64) -> Option<&dyn ValueView> {
        let n = self.items().len() as i64;
        let i = if index < 0 { index + n } else { index };
        Some(
            usize::try_from(i)
                .ok()
                .and_then(|i| self.items().get(i))
                .unwrap_or(missing()),
        )
    }
}

impl ObjectView for View {
    fn as_value(&self) -> &dyn ValueView {
        self
    }
    fn size(&self) -> i64 {
        self.fields().count() as i64
    }
    fn keys<'k>(&'k self) -> Box<dyn Iterator<Item = KStringCow<'k>> + 'k> {
        Box::new(self.fields().map(|(k, _)| KStringCow::from_ref(k)))
    }
    fn values<'k>(&'k self) -> Box<dyn Iterator<Item = &'k dyn ValueView> + 'k> {
        Box::new(self.fields().map(|(_, v)| v as &dyn ValueView))
    }
    fn iter<'k>(&'k self) -> Box<dyn Iterator<Item = (KStringCow<'k>, &'k dyn ValueView)> + 'k> {
        Box::new(
            self.fields()
                .map(|(k, v)| (KStringCow::from_ref(k), v as &dyn ValueView)),
        )
    }
    fn contains_key(&self, _: &str) -> bool {
        true
    }
    fn get<'s>(&'s self, key: &str) -> Option<&'s dyn ValueView> {
        Some(match &self.inner {
            Inner::Object(o) => o.get(key).unwrap_or(missing()),
            _ => missing(),
        })
    }
}

/// In an email body these characters travel through Liquid as private-use
/// stand-ins and become entities at the very end. Filters then see one
/// character each, and no template can forget to escape.
const HTML: [(char, char, &str, &str); 5] = [
    ('&', '\u{F8F0}', "&amp;", "%26"),
    ('<', '\u{F8F1}', "&lt;", "%3C"),
    ('>', '\u{F8F2}', "&gt;", "%3E"),
    ('"', '\u{F8F3}', "&quot;", "%22"),
    ('\'', '\u{F8F4}', "&#39;", "%27"),
];

fn mark_html(s: &str) -> String {
    s.chars()
        .map(|c| HTML.iter().find(|h| h.0 == c).map_or(c, |h| h.1))
        .collect()
}

fn finish_html(mut s: String) -> String {
    for (_, mark, entity, encoded) in HTML {
        // After `url_encode` the stand-in itself has been percent-encoded.
        let bytes: String = mark.to_string().bytes().map(|b| format!("%{b:02X}")).collect();
        s = s.replace(mark, entity).replace(&bytes, encoded);
    }
    s
}

/// How a piece of text will be used.
#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Plain,
    /// Subject or title: a value with a line break could add an email header.
    OneLine,
    Html,
    Link,
}

#[derive(Debug, FilterParameters)]
struct DefaultArgs {
    #[parameter(description = "Used when the value is missing.", arg_type = "any")]
    fallback: Expression,
}
#[derive(Clone, ParseFilter, FilterReflection)]
#[filter(
    name = "default",
    description = "Supplies a value when there is none.",
    parameters(DefaultArgs),
    parsed(DefaultFilter)
)]
struct Fallback;
#[derive(Debug, FromFilterParameters, Display_filter)]
#[name = "default"]
struct DefaultFilter {
    #[parameters]
    args: DefaultArgs,
}
impl Filter for DefaultFilter {
    fn evaluate(&self, input: &dyn ValueView, runtime: &dyn Runtime) -> liquid_core::Result<LiquidValue> {
        if input.to_kstr() == MISSING || input.query_state(State::DefaultValue) {
            Ok(self.args.evaluate(runtime)?.fallback.to_value())
        } else {
            Ok(input.to_value())
        }
    }
}

/// `{{ x | default: y | ... }}` means `{% if x %}{{ x | ... }}{% else %}{{ y
/// | ... }}{% endif %}`. Written out that way it also works for a field that
/// is absent from a loop item, where the library gives up before any filter.
fn expand_defaults(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some((before, tag, after)) = rest
        .split_once("{{")
        .and_then(|(b, r)| r.split_once("}}").map(|(t, a)| (b, t, a)))
    {
        out.push_str(before);
        rest = after;
        let (open, inner) = tag.strip_prefix('-').map_or(("", tag), |t| ("-", t));
        let (close, inner) = inner.strip_suffix('-').map_or(("", inner), |t| ("-", t));
        // Split at each `|` that is not inside quotes.
        let mut quote = None;
        let parts: Vec<&str> = inner
            .split(|c| {
                match quote {
                    Some(q) if c == q => quote = None,
                    None if c == '"' || c == '\'' => quote = Some(c),
                    _ => {}
                }
                c == '|' && quote.is_none()
            })
            .collect();
        match parts.as_slice() {
            [x, first, more @ ..] if first.trim_start().starts_with("default:") => {
                let y = first.trim_start().trim_start_matches("default:");
                let more: String = more.iter().map(|m| format!("|{m}")).collect();
                out.push_str(&format!(
                    "{{%{open} if {x} %}}{{{{{x}{more}}}}}{{% else %}}{{{{{y}{more}}}}}{{% endif {close}%}}"
                ));
            }
            _ => out.push_str(&format!("{{{{{tag}}}}}")),
        }
    }
    out + rest
}

fn parse(text: &str) -> Result<liquid::Template, String> {
    static PARSER: OnceLock<liquid::Parser> = OnceLock::new();
    PARSER
        .get_or_init(|| {
            liquid::ParserBuilder::with_stdlib()
                .filter(Fallback)
                .build()
                .expect("the standard library is valid")
        })
        .parse(&expand_defaults(text))
        .map_err(|e| e.to_string())
}

/// Renders Liquid outside a template, such as an unsubscribe address.
pub fn render_link(text: &str, data: &Data) -> Result<String, String> {
    fill(text, Kind::Link, data)
}

fn fill(text: &str, kind: Kind, data: &Data) -> Result<String, String> {
    let prepare = move |s: &str| match kind {
        Kind::Html => mark_html(s),
        Kind::OneLine => s.replace(['\r', '\n'], " "),
        _ => s.to_string(),
    };
    let root =
        json!({"profile": data.profile, "event": data.event, "vars": data.vars, "customer_id": data.customer_id});
    let View { inner, .. } = View::new(&root, &prepare);
    let Inner::Object(globals) = inner else {
        unreachable!("built from an object")
    };
    let globals = View {
        value: LiquidValue::Nil,
        inner: Inner::Object(globals),
    };
    let show = |text: &str| {
        parse(text)?
            .render(&globals as &dyn ObjectView)
            .map_err(|e| e.to_string())
    };
    let out = show(text)?;
    if out.contains(MISSING) {
        // Say which, by trying each output tag alone.
        let tags: Vec<&str> = text
            .split("{{")
            .skip(1)
            .filter_map(|t| Some(t.split_once("}}")?.0.trim_matches('-').trim()))
            .filter(|t| show(&format!("{{{{ {t} }}}}")).is_ok_and(|o| o.contains(MISSING)))
            .collect();
        return Err(format!(
            "no value for: {}",
            if tags.is_empty() {
                "a field in a loop or tag".into()
            } else {
                tags.join(", ")
            }
        ));
    }
    if kind == Kind::Link && !safe_link(out.trim()) {
        return Err("the link does not start with https:// or an app scheme://".into());
    }
    Ok(if kind == Kind::Link || kind == Kind::OneLine {
        out.trim().to_string()
    } else if kind == Kind::Html {
        finish_html(out)
    } else {
        out
    })
}

fn safe_link(link: &str) -> bool {
    let Some((scheme, _)) = link.split_once("://") else {
        return false;
    };
    let mut chars = scheme.chars();
    chars.next().is_some_and(|c| c.is_ascii_lowercase())
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || "+-.".contains(c))
        && !link.contains(|c: char| c.is_whitespace() || c.is_control())
        && !["http", "javascript", "data", "file", "vbscript"].contains(&scheme)
}

#[derive(Clone, Copy)]
pub struct Data<'a> {
    pub customer_id: &'a str,
    pub profile: &'a Value,
    pub event: &'a Value,
    pub vars: &'a Value,
}

impl NewTemplate {
    fn parts(&self) -> [(&'static str, Option<&str>, Kind); 4] {
        let body = if self.channel == Channel::Email {
            Kind::Html
        } else {
            Kind::Plain
        };
        [
            ("subject", self.subject.as_deref(), Kind::OneLine),
            ("body", Some(&self.body), body),
            ("text", self.text.as_deref(), Kind::Plain),
            ("link", self.link.as_deref(), Kind::Link),
        ]
    }

    fn check(&self) -> Result<()> {
        if self.body.trim().is_empty() {
            return Err(Error::Invalid("a template needs a body".into()));
        }
        if matches!(self.channel, Channel::Email | Channel::Push)
            && self.subject.as_deref().unwrap_or_default().trim().is_empty()
        {
            return Err(Error::Invalid(
                "email needs a subject, and push a title in 'subject'".into(),
            ));
        }
        for (name, text, _) in self.parts() {
            if let Some(t) = text {
                parse(t).map_err(|e| Error::Invalid(format!("{name}: {e}")))?;
            }
        }
        Ok(())
    }

    /// Cheap and may say yes needlessly; it never says no wrongly.
    pub fn needs_profile(&self) -> bool {
        self.parts()
            .iter()
            .any(|(_, t, _)| t.is_some_and(|t| t.contains("profile")))
    }

    /// The finished message, or why it cannot be sent.
    pub fn render(&self, data: &Data) -> Result<Rendered, String> {
        let [subject, body, text, link] = self.parts().map(|(name, text, kind)| {
            text.map(|t| fill(t, kind, data).map_err(|e| format!("{name}: {e}")))
                .transpose()
        });
        Ok(Rendered {
            subject: subject?,
            body: body?.unwrap_or_default(),
            text: text?,
            link: link?,
        })
    }
}

/// What a template produces for sample data, without saving or sending it.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Preview {
    pub template: NewTemplate,
    #[serde(default)]
    pub profile: Value,
    #[serde(default)]
    pub event: Value,
    #[serde(default)]
    pub vars: Value,
}

impl Preview {
    pub fn run(&self) -> Result<Rendered> {
        self.template.check()?;
        let data = Data {
            customer_id: "preview",
            profile: &self.profile,
            event: &self.event,
            vars: &self.vars,
        };
        self.template.render(&data).map_err(Error::Invalid)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn template(channel: Channel, subject: &str, body: &str, link: Option<&str>) -> NewTemplate {
        NewTemplate {
            channel,
            subject: Some(subject.into()),
            body: body.into(),
            text: None,
            link: link.map(Into::into),
        }
    }

    #[test]
    fn liquid_rendering() {
        let profile = json!({"core/person@1.0": {"first_name": "<Ann>\nBcc: x", "blank": " "}});
        let event = json!({"items": [{"n": "a&b"}, {"n": "c"}], "total": 12.5, "id": "a b/c&d", "n": null});
        let vars = json!({"plan": "pro"});
        let data = Data {
            customer_id: "c1",
            profile: &profile,
            event: &event,
            vars: &vars,
        };
        let body = |b: &str| template(Channel::Email, "s", b, None).render(&data).map(|r| r.body);
        for (text, expected) in [
            ("{{ profile[\"core/person@1.0\"].first_name }}", "&lt;Ann&gt;\nBcc: x"),
            (
                "{{ profile[\"core/person@1.0\"].first_name | upcase | escape }}",
                "&lt;ANN&gt;\nBCC: X",
            ),
            ("{% for i in event.items %}{{ i.n }};{% endfor %}", "a&amp;b;c;"),
            (
                "{{ event.items[0].n | truncate: 2, '' | escape }}|{{ event.items.size }} {{ event.items[1].n }} {{ event.total | times: 2 }}",
                "a&amp;|2 c 25",
            ),
            ("{{ event.nope.deep | default: 'there' }}", "there"),
            (
                "{{ profile[\"core/person@1.0\"].blank | default: 'x' }}{{ event.n | default: 'y' }}",
                "xy",
            ),
            (
                "{% for i in event.items %}{{ i.price | default: 'free' | upcase }},{% endfor %}", "FREE,FREE,"),
            ("{% assign x = event.n | default: 'a|b' %}{{ x }}{{- event.q | default: \"c|d\" -}} e", "a|bc|de"),
            ("{% for i in event.items %}{% if i.sale %}x{% else %}-{% endif %}{% endfor %}", "--"),
            ("{% if event.nope.x == 'q' %}a{% elsif vars.plan == 'pro' %}b{% endif %}",
                "b",
            ),
            ("{% if event.nope %}{% for i in event.nope %}x{% endfor %}{% else %}none{% endif %}",
                "none",),
            ("{{ event.id | url_encode }}", "a%20b%2Fc%26d"),
        ] {
            assert_eq!(body(text).as_deref(), Ok(expected), "{text}");
        }
        for text in [
            "Hi {{ event.nope }}",
            "Hi {{ event.n | upcase }}",
            "{{ event.n | escape }}",
            "{{ event.items[9].n }}",
            "{{ typo.x }}",
        ] {
            let e = body(text).unwrap_err();
            assert!(e.contains("no value for"), "{text}: {e}");
        }
        for text in [
            "{% for i in event.items %}{{ i.price }}{% endfor %}",
            "{% assign x = event.n %}{{ x }}",
            "{% for i in event.nope %}x{% endfor %}",
        ] {
            assert!(body(text).is_err(), "{text}");
        }
        assert!(body("{{ event.total }} {{ event.nope }}")
            .unwrap_err()
            .ends_with("event.nope"));

        let r = template(
            Channel::Push,
            "Hi {{ profile[\"core/person@1.0\"].first_name }}",
            "a & b",
            Some("app://x/{{ event.id | url_encode }}"),
        );
        let r = r.render(&data).unwrap();
        assert_eq!(
            (r.subject.as_deref(), r.body.as_str()),
            (Some("Hi <Ann> Bcc: x"), "a & b")
        );
        assert_eq!(r.link.as_deref(), Some("app://x/a%20b%2Fc%26d"));
        for link in [
            "http://x",
            "javascript://x",
            "/x",
            "{{ event.id }}",
            "https://x/{{ event.id }}",
        ] {
            assert!(
                template(Channel::Push, "t", "b", Some(link)).render(&data).is_err(),
                "{link}"
            );
        }
        assert!(template(Channel::Email, "s", "{{ bad", None).check().is_err());
        assert!(template(Channel::Email, "s", "{{ a | nofilter }}", None)
            .check()
            .is_err());
        assert!(template(Channel::Email, " ", "x", None).check().is_err());
    }
}
