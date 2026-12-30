//! Answers read from other products, such as "how is the customer sync
//! going?" from PyReverseETL. Which question leads to which address is
//! written down by an administrator. It only reads, only through the
//! product's API, and only for employees, staff and their agents.

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use super::agents::Agent;
use super::protocols::Said;
use super::{done, Connect, PATIENCE};
use crate::channels::Failure;
use crate::outbox::SendError;
use crate::templates::{self, Data};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Lookup {
    /// It is about this if any of these is in the question.
    pub words: Vec<String>,
    /// Below the product's address. `{value}` is the one that was named.
    pub get: String,
    /// What people call the things one can ask about, and what the product
    /// calls them.
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    pub values: Map<String, Value>,
    /// Liquid, with `data`, `name` and `value`.
    pub answer: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub lookups: Vec<Lookup>,
    /// As for every agent; see `agents`.
    #[serde(default, rename = "deadline_seconds")]
    _deadline: Option<i64>,
}

pub fn check(config: &Value) -> Result<(), String> {
    let c: Config = serde_json::from_value(config.clone()).map_err(|e| format!("config: {e}"))?;
    if !(1..=50).contains(&c.lookups.len()) {
        return Err("config.lookups has 1 to 50 entries".into());
    }
    for l in &c.lookups {
        if l.words.is_empty() || l.words.iter().any(|w| w.trim().len() < 2) {
            return Err("every lookup needs words of at least two characters".into());
        }
        if !l.get.starts_with('/') || l.get.starts_with("//") || l.get.contains(['\\', '#']) || l.get.contains("..") {
            return Err(format!("'{}' must be a path that starts with /", l.get));
        }
        if l.get.contains("{value}") == l.values.is_empty() {
            return Err("{value} in 'get' and 'values' belong together".into());
        }
        if l.values.values().any(|v| !v.is_string()) {
            return Err("values are texts".into());
        }
        templates::check_liquid(&l.answer)?;
    }
    Ok(())
}

fn said(text: String) -> Said {
    Said {
        text,
        ..Said::default()
    }
}

/// What was named, as people call it and as the product does.
type Named<'a> = Option<(&'a String, &'a str)>;

/// `Err` is what to say when it is not clear what was asked.
fn choose<'a>(all: &'a [Lookup], question: &str) -> Result<(&'a Lookup, Named<'a>), Said> {
    let q = question.to_lowercase();
    let hits = |l: &Lookup| l.words.iter().filter(|w| q.contains(&w.trim().to_lowercase())).count();
    let best = all.iter().map(|l| (hits(l), l)).rev().max_by_key(|x| x.0);
    let Some((_, l)) = best.filter(|b| b.0 > 0) else {
        let about: Vec<&str> = all.iter().filter_map(|l| l.words.first()).map(String::as_str).collect();
        return Err(Said {
            text: format!("I can only answer questions about: {}.", about.join(", ")),
            needs_person: true,
            reason: "not something it can look up".into(),
        });
    };
    if l.values.is_empty() {
        return Ok((l, None));
    }
    // The longest name, so that "orders EU" is not taken for "orders".
    let named = l
        .values
        .iter()
        .filter(|(n, _)| q.contains(&n.to_lowercase()))
        .max_by_key(|(n, _)| n.len());
    match named {
        Some((n, v)) => Ok((l, Some((n, v.as_str().unwrap_or_default())))),
        None => {
            let names: Vec<&str> = l.values.keys().map(String::as_str).collect();
            Err(said(format!("Which one do you mean: {}?", names.join(", "))))
        }
    }
}

pub async fn answer(cx: &Connect, a: &Agent, question: &str) -> Result<Said, Failure> {
    let no = |e: String| Failure::from(SendError::Rejected(e));
    let c: Config = serde_json::from_value(a.config.clone()).map_err(|e| no(e.to_string()))?;
    let (l, named) = match choose(&c.lookups, question) {
        Ok(x) => x,
        Err(s) => return Ok(s),
    };
    let (path, query) = l.get.split_once('?').unwrap_or((&l.get, ""));
    let mut url = a.url().map_err(no)?;
    let value = named.map_or("", |n| n.1);
    {
        let mut segments = url.path_segments_mut().map_err(|_| no("not a web address".into()))?;
        // Each part on its own, so a value cannot lead anywhere else.
        segments
            .pop_if_empty()
            .extend(path.split('/').skip(1).map(|s| s.replace("{value}", value)));
    }
    let query = reqwest::Url::parse(&format!("http://x/?{query}")).map_err(|e| no(e.to_string()))?;
    for (k, v) in query.query_pairs() {
        url.query_pairs_mut().append_pair(&k, &v.replace("{value}", value));
    }
    let mut r = cx.http_to(&url, PATIENCE).await?.get(url);
    if let Some(s) = a.secret().map_err(super::refused_us)? {
        r = r.bearer_auth(s);
    }
    let v = match done(r.header("accept", "application/json")).await {
        Ok(v) => v.json(),
        Err(f) if matches!(&f.kind, SendError::Rejected(t) if t.starts_with("404")) => {
            return Ok(said("There is nothing about that yet.".into()));
        }
        // It only reads, so it can simply be tried again.
        Err(Failure {
            kind: SendError::NoAnswer(t),
            ..
        }) => return Err(SendError::NotAccepted(t).into()),
        Err(f) => return Err(f),
    };
    // Our products' versioned APIs put the answer in an envelope.
    let data = match v["success"].is_boolean() {
        true => v["data"].clone(),
        false => v,
    };
    let more = json!({"data": data, "value": value, "name": named.map(|n| n.0)});
    let null = Value::Null;
    let d = Data {
        customer_id: "",
        profile: &null,
        event: &null,
        vars: &null,
        more: &more,
    };
    let text = templates::render_plain(&l.answer, &d).map_err(|e| no(format!("the answer's text: {e}")))?;
    Ok(said(text.trim().to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_question_decides_where_to_look() {
        let c: Config = serde_json::from_value(json!({"lookups": [
            {"words": ["sync", "migration"], "get": "/runs?job={value}", "values": {"orders": "o", "orders eu": "oe"}, "answer": "x"},
            {"words": ["queue"], "get": "/queue", "answer": "y"}]}))
        .unwrap();
        let ok = |q: &str| choose(&c.lookups, q).map(|(l, v)| (l.get.clone(), v.map(|v| v.1.to_string())));
        assert_eq!(
            ok("How is the Orders EU migration?").unwrap(),
            ("/runs?job={value}".into(), Some("oe".into()))
        );
        assert_eq!(ok("how long is the queue").unwrap(), ("/queue".into(), None));
        assert!(ok("is the sync done?").unwrap_err().text.contains("orders eu"));
        assert!(ok("what's for lunch?").unwrap_err().needs_person);
        let bad = |get: &str| check(&json!({"lookups": [{"words": ["ab"], "get": get, "answer": "x"}]}));
        assert!(bad("/runs").is_ok());
        for b in ["runs", "//evil.example/", "/../admin", "/x/{value}"] {
            assert!(bad(b).is_err(), "{b}");
        }
    }
}
