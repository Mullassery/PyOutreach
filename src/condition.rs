//! Conditions are data, never code. One evaluator serves triggers, condition
//! nodes and event waits, and returns the values it compared so an operator
//! can see why a branch was taken.

use std::collections::{BTreeSet, HashSet};

use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    /// PyCustomerHub profile mixins, e.g. `["core/person@1.0", "first_name"]`.
    Profile,
    /// `data` of the event being considered.
    Event,
    /// Variables supplied when the execution started.
    Vars,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Op {
    Eq,
    Ne,
    Gt,
    Gte,
    Lt,
    Lte,
    Contains,
    StartsWith,
    In,
    Exists,
    NotExists,
    /// Date operators take an RFC 3339 string or `{"now_offset_seconds": n}`.
    Before,
    After,
}

/// Externally tagged: `{"compare": {...}}`, `{"all": [...]}`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Condition {
    All(Vec<Condition>),
    Any(Vec<Condition>),
    Not(Box<Condition>),
    Compare(Compare),
    /// The customer is in this audience now. Retired audiences have no members.
    InAudience {
        audience_id: String,
    },
    /// What became of the message an earlier step of this journey run sent:
    /// `{"engaged": {"step": "welcome", "reached": "opened"}}`. Only in
    /// condition steps.
    Engaged(Engaged),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Engaged {
    /// The message step.
    pub step: String,
    /// `sent`, `delivered`, `opened` or `clicked`. A click counts as an open,
    /// and either as delivery.
    pub reached: crate::graph::Reached,
    /// Opens within two minutes of sending, or marked by the provider as
    /// machine opens, are mail scanners and do not count.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub ignore_scanner_opens: bool,
}

impl Engaged {
    /// How it is found in `Context::engaged`.
    pub fn key(&self) -> String {
        format!("{}:{}:{}", self.step, self.reached.as_str(), self.ignore_scanner_opens)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Compare {
    pub source: Source,
    /// Keys from the root of the source. A list, because mixin names contain dots.
    pub path: Vec<String>,
    pub op: Op,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<Value>,
}

pub struct Context<'a> {
    pub profile: &'a Value,
    pub event: &'a Value,
    pub vars: &'a Value,
    /// Audiences the customer is in, of those the condition mentions.
    pub audiences: &'a HashSet<String>,
    /// The engagement checks that hold, by `Engaged::key`, of those the
    /// condition mentions.
    pub engaged: &'a HashSet<String>,
    pub now: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Trace {
    pub result: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub compared: Option<Value>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub children: Vec<Trace>,
}

impl Condition {
    /// Every child is evaluated (no short-circuit) so the trace is complete.
    /// Evaluation is pure, so this only costs a few comparisons.
    pub fn evaluate(&self, ctx: &Context) -> Trace {
        let group = |cs: &[Condition], all: bool| {
            let children: Vec<Trace> = cs.iter().map(|c| c.evaluate(ctx)).collect();
            let result = if all {
                children.iter().all(|c| c.result)
            } else {
                children.iter().any(|c| c.result)
            };
            Trace {
                result,
                compared: None,
                children,
            }
        };
        match self {
            Condition::All(cs) => group(cs, true),
            Condition::Any(cs) => group(cs, false),
            Condition::Not(c) => {
                let child = c.evaluate(ctx);
                Trace {
                    result: !child.result,
                    compared: None,
                    children: vec![child],
                }
            }
            Condition::InAudience { audience_id } => Trace {
                result: ctx.audiences.contains(audience_id),
                compared: Some(serde_json::json!({"in_audience": audience_id})),
                children: vec![],
            },
            Condition::Engaged(e) => Trace {
                result: ctx.engaged.contains(&e.key()),
                compared: Some(serde_json::json!({"engaged": e})),
                children: vec![],
            },
            Condition::Compare(c) => {
                let root = match c.source {
                    Source::Profile => ctx.profile,
                    Source::Event => ctx.event,
                    Source::Vars => ctx.vars,
                };
                let actual = c
                    .path
                    .iter()
                    .try_fold(root, |v, key| v.get(key))
                    .filter(|v| !v.is_null());
                Trace {
                    result: compare(c.op, actual, c.value.as_ref(), ctx.now),
                    compared: Some(serde_json::json!({
                        "source": c.source, "path": c.path, "op": c.op,
                        "expected": c.value, "actual": actual,
                    })),
                    children: vec![],
                }
            }
        }
    }

    pub fn uses(&self, source: Source) -> bool {
        match self {
            Condition::All(cs) | Condition::Any(cs) => cs.iter().any(|c| c.uses(source)),
            Condition::Not(c) => c.uses(source),
            Condition::Compare(c) => c.source == source,
            Condition::InAudience { .. } | Condition::Engaged(_) => false,
        }
    }

    /// The engagement checks it makes.
    pub fn engagements<'a>(&'a self, out: &mut Vec<&'a Engaged>) {
        match self {
            Condition::All(cs) | Condition::Any(cs) => cs.iter().for_each(|c| c.engagements(out)),
            Condition::Not(c) => c.engagements(out),
            Condition::Engaged(e) => out.push(e),
            Condition::Compare(_) | Condition::InAudience { .. } => {}
        }
    }

    pub fn audiences(&self, out: &mut BTreeSet<String>) {
        match self {
            Condition::All(cs) | Condition::Any(cs) => cs.iter().for_each(|c| c.audiences(out)),
            Condition::Not(c) => c.audiences(out),
            Condition::InAudience { audience_id } => {
                out.insert(audience_id.clone());
            }
            Condition::Compare(_) | Condition::Engaged(_) => {}
        }
    }

    /// Problems that would make the condition meaningless at run time.
    pub fn problems(&self, out: &mut Vec<String>) {
        match self {
            Condition::All(cs) | Condition::Any(cs) => {
                if cs.is_empty() {
                    out.push("a condition group is empty".into());
                }
                cs.iter().for_each(|c| c.problems(out));
            }
            Condition::Not(c) => c.problems(out),
            Condition::InAudience { audience_id } => {
                if audience_id.trim().is_empty() {
                    out.push("an audience check names no audience".into());
                }
            }
            Condition::Engaged(e) => {
                if e.step.trim().is_empty() {
                    out.push("an engagement check names no message step".into());
                }
            }
            Condition::Compare(c) => {
                if c.path.is_empty() || c.path.iter().any(|p| p.is_empty()) {
                    out.push("a comparison has no field path".into());
                }
                let v = c.value.as_ref().filter(|v| !v.is_null());
                let problem = match c.op {
                    Op::Exists | Op::NotExists => None,
                    _ if v.is_none() => Some("needs a value"),
                    Op::Gt | Op::Gte | Op::Lt | Op::Lte if !v.unwrap().is_number() => Some("needs a number"),
                    Op::In if !v.unwrap().is_array() => Some("needs a list"),
                    Op::StartsWith if !v.unwrap().is_string() => Some("needs text"),
                    Op::Before | Op::After if expected_time(v.unwrap(), Utc::now()).is_none() => {
                        Some("needs an RFC 3339 date or {\"now_offset_seconds\": n}")
                    }
                    _ => None,
                };
                if let Some(p) = problem {
                    out.push(format!("comparison on '{}' {p}", c.path.join(" > ")));
                }
            }
        }
    }
}

/// A missing field equals nothing: it satisfies only `ne` and `not_exists`.
fn compare(op: Op, actual: Option<&Value>, expected: Option<&Value>, now: DateTime<Utc>) -> bool {
    match op {
        Op::Exists => return actual.is_some(),
        Op::NotExists => return actual.is_none(),
        Op::Ne => return !matches!((actual, expected), (Some(a), Some(e)) if same(a, e)),
        _ => {}
    }
    let (Some(a), Some(e)) = (actual, expected) else {
        return false;
    };
    let number = |f: fn(f64, f64) -> bool| match (a.as_f64(), e.as_f64()) {
        (Some(a), Some(e)) => f(a, e),
        _ => false,
    };
    let time =
        |f: fn(DateTime<Utc>, DateTime<Utc>) -> bool| match (a.as_str().and_then(parse_time), expected_time(e, now)) {
            (Some(a), Some(e)) => f(a, e),
            _ => false,
        };
    match op {
        Op::Eq => same(a, e),
        Op::Gt => number(|a, e| a > e),
        Op::Gte => number(|a, e| a >= e),
        Op::Lt => number(|a, e| a < e),
        Op::Lte => number(|a, e| a <= e),
        Op::Contains => match (a, e) {
            (Value::String(a), Value::String(e)) => a.contains(e.as_str()),
            (Value::Array(a), e) => a.iter().any(|x| same(x, e)),
            _ => false,
        },
        Op::StartsWith => matches!((a, e), (Value::String(a), Value::String(e)) if a.starts_with(e.as_str())),
        Op::In => e.as_array().is_some_and(|l| l.iter().any(|x| same(a, x))),
        Op::Before => time(|a, e| a < e),
        Op::After => time(|a, e| a > e),
        Op::Ne | Op::Exists | Op::NotExists => unreachable!("handled above"),
    }
}

/// JSON equality, except that 1 and 1.0 are the same number.
fn same(a: &Value, b: &Value) -> bool {
    a == b || (a.is_number() && b.is_number() && (a.is_f64() || b.is_f64()) && a.as_f64() == b.as_f64())
}

fn parse_time(s: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(s).ok().map(|t| t.with_timezone(&Utc))
}

fn expected_time(v: &Value, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
    match v {
        Value::String(s) => parse_time(s),
        Value::Object(o) => {
            let secs = o.get("now_offset_seconds")?.as_i64()?;
            now.checked_add_signed(Duration::try_seconds(secs)?)
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn eval(cond: Value, profile: Value, event: Value) -> Trace {
        let c: Condition = serde_json::from_value(cond).unwrap();
        let mut p = vec![];
        c.problems(&mut p);
        assert!(p.is_empty(), "{p:?}");
        c.evaluate(&Context {
            profile: &profile,
            event: &event,
            vars: &json!({"plan": "pro"}),
            audiences: &HashSet::from(["vip".to_string()]),
            engaged: &HashSet::from(["welcome:opened:false".to_string()]),
            now: "2026-01-10T00:00:00Z".parse().unwrap(),
        })
    }
    fn op(op: &str, value: Value, actual: Value) -> bool {
        eval(
            json!({"compare": {"source": "event", "path": ["x"], "op": op, "value": value}}),
            json!({}),
            json!({"x": actual}),
        )
        .result
    }

    #[test]
    fn engagement_with_an_earlier_message() {
        let c = |r: &str| json!({"engaged": {"step": "welcome", "reached": r}});
        assert!(eval(c("opened"), json!({}), json!({})).result);
        assert!(!eval(c("clicked"), json!({}), json!({})).result);
        let scanners = json!({"engaged": {"step": "welcome", "reached": "opened", "ignore_scanner_opens": true}});
        assert!(!eval(scanners, json!({}), json!({})).result);
    }

    #[test]
    fn audience_membership() {
        let c = |a: &str| json!({"in_audience": {"audience_id": a}});
        assert!(eval(json!({"all": [c("vip"), {"not": c("other")}]}), json!({}), json!({})).result);
    }

    #[test]
    fn operators() {
        assert!(op("eq", json!(1), json!(1.0)));
        assert!(op("eq", json!("a"), json!("a")));
        assert!(!op("eq", json!("1"), json!(1)));
        // Beyond f64 precision these differ only in the last digit.
        assert!(!op("eq", json!(9007199254740993i64), json!(9007199254740992i64)));
        assert!(op("ne", json!("a"), json!("b")));
        assert!(op("gt", json!(5), json!(5.5)) && !op("gt", json!(5), json!(5)));
        assert!(op("gte", json!(5), json!(5)) && op("lte", json!(5), json!(5)));
        assert!(op("lt", json!(5), json!(4)) && !op("lt", json!(5), json!("4")));
        assert!(op("contains", json!("bc"), json!("abcd")));
        assert!(op("contains", json!(2), json!([1, 2])));
        assert!(op("starts_with", json!("ab"), json!("abc")));
        assert!(op("in", json!(["IN", "US"]), json!("IN")));
        assert!(op(
            "before",
            json!("2026-01-01T00:00:00Z"),
            json!("2025-12-31T23:59:59Z")
        ));
        // Compared as instants, not text: 01:00+05:30 is the previous day in UTC.
        assert!(op(
            "before",
            json!("2026-01-01T00:00:00Z"),
            json!("2026-01-01T01:00:00+05:30")
        ));
        assert!(op(
            "after",
            json!({"now_offset_seconds": -86400}),
            json!("2026-01-09T12:00:00Z")
        ));
        assert!(!op("after", json!({"now_offset_seconds": -86400}), json!("not a date")));
    }

    #[test]
    fn missing_and_null_are_the_same() {
        for v in [json!({}), json!({"x": null})] {
            let t = |op: &str, value: Value| {
                eval(
                    json!({"compare": {"source": "event", "path": ["x"], "op": op, "value": value}}),
                    json!({}),
                    v.clone(),
                )
                .result
            };
            assert!(t("not_exists", json!(null)) && t("ne", json!("a")));
            assert!(!t("exists", json!(null)) && !t("eq", json!("a")) && !t("lt", json!(1)));
        }
    }

    #[test]
    fn nested_groups_across_sources_with_trace() {
        let t = eval(
            json!({"all": [
                {"compare": {"source": "profile", "path": ["core/person@1.0", "country"], "op": "eq", "value": "IN"}},
                {"any": [
                    {"compare": {"source": "event", "path": ["cart", "total"], "op": "gt", "value": 100}},
                    {"not": {"compare": {"source": "vars", "path": ["plan"], "op": "eq", "value": "free"}}}
                ]}
            ]}),
            json!({"core/person@1.0": {"country": "IN"}}),
            json!({"cart": {"total": 40}}),
        );
        assert!(t.result);
        assert_eq!(t.children[1].children[0].compared.as_ref().unwrap()["actual"], 40);
        assert!(!t.children[1].children[0].result);
    }

    #[test]
    fn problems_are_reported() {
        for bad in [
            json!({"all": []}),
            json!({"compare": {"source": "event", "path": [], "op": "exists"}}),
            json!({"compare": {"source": "event", "path": ["x"], "op": "eq"}}),
            json!({"compare": {"source": "event", "path": ["x"], "op": "gt", "value": "5"}}),
            json!({"compare": {"source": "event", "path": ["x"], "op": "in", "value": "5"}}),
            json!({"not": {"compare": {"source": "event", "path": ["x"], "op": "before", "value": "soon"}}}),
        ] {
            let mut p = vec![];
            serde_json::from_value::<Condition>(bad.clone())
                .unwrap()
                .problems(&mut p);
            assert_eq!(p.len(), 1, "{bad}");
        }
    }
}
