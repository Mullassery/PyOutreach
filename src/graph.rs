//! The journey graph: what a published journey *is*. A draft may be any JSON;
//! only a graph that passes `parse_and_validate` can be published, so the
//! runtime never meets a missing node, an empty split or an endless loop.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::condition::{Condition, Source};
use crate::timing::Wait;
use uuid::Uuid;

pub const MAX_NODES: usize = 500;
/// Longest single delay or event timeout: one year.
pub const MAX_WAIT_SECONDS: i64 = 366 * 24 * 3600;
pub const AUDIENCE_ENTERED: &str = "audience.entered";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Graph {
    pub trigger: Trigger,
    #[serde(default)]
    pub reentry: Reentry,
    /// Brake for wrong data upstream: entries past this are held for review.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entry_limit: Option<EntryLimit>,
    /// This many in 100 customers are kept out, chosen at random but always
    /// the same people, to measure what the journey changes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub holdout_percent: Option<u32>,
    pub entry: String,
    pub nodes: Vec<Node>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EntryLimit {
    pub max_entries: i64,
    pub window_seconds: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Trigger {
    Event {
        event_type: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        condition: Option<Condition>,
        /// Path in the event data that identifies one instance, such as
        /// `["appointment_id"]`. Each value gets its own execution, and event
        /// waits only react to events carrying the same value.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        key: Option<Vec<String>>,
        /// Events that happened longer ago than this, as when data comes in
        /// late or history is loaded, are recorded but start nothing.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_event_age_hours: Option<u32>,
    },
    /// PyCustomerHub reports that the customer entered this audience.
    AudienceEntered { audience_id: String },
    /// Only the trigger API starts this journey.
    Api,
    /// Any system posts to this journey's own secret address. The body is
    /// the event; the customer's id is at `customer_path` in it.
    Webhook {
        #[serde(default = "customer_id_path")]
        customer_path: Vec<String>,
    },
    /// At a time, and again every so often, for everyone in an audience, or
    /// every customer kept here.
    Schedule {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        audience_id: Option<String>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        everyone: bool,
        /// The first run.
        start: chrono::DateTime<chrono::Utc>,
        /// Then every `every` `unit`s, until `until` if given.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        every: Option<i64>,
        #[serde(default)]
        unit: crate::timing::Unit,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        until: Option<chrono::DateTime<chrono::Utc>>,
    },
    /// When a customer finishes another journey: `completed`, `exited` or
    /// `failed`, or any of them.
    JourneyFinished {
        journey_id: Uuid,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        status: Option<String>,
    },
}

fn customer_id_path() -> Vec<String> {
    vec!["customer_id".into()]
}

pub const JOURNEY_FINISHED: &str = "journey.finished";

impl Trigger {
    pub fn key_path(&self) -> Option<&[String]> {
        match self {
            Trigger::Event { key, .. } => key.as_deref(),
            _ => None,
        }
    }

    /// `(kind, key)` as stored on the version, for indexed lookup.
    pub fn index(&self) -> (&'static str, &str) {
        match self {
            Trigger::Event { event_type, .. } => ("event", event_type),
            Trigger::AudienceEntered { audience_id } => ("audience_entered", audience_id),
            Trigger::Api => ("api", ""),
            Trigger::Webhook { .. } => ("webhook", ""),
            Trigger::Schedule { .. } => ("schedule", ""),
            Trigger::JourneyFinished { .. } => ("event", JOURNEY_FINISHED),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum Reentry {
    /// A customer enters this journey at most once, across all versions.
    Once,
    /// Not while already in it, and not until the cooldown after leaving.
    AfterExit {
        #[serde(default)]
        cooldown_seconds: i64,
    },
    /// Every qualifying event starts an execution, even in parallel.
    Always,
}

impl Default for Reentry {
    fn default() -> Self {
        Reentry::AfterExit { cooldown_seconds: 0 }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Node {
    pub id: String,
    /// Time to let pass before this step runs, on any step.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wait: Option<Wait>,
    #[serde(flatten)]
    pub kind: NodeKind,
}

/// How far a message must get before the journey goes on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Reached {
    Sent,
    /// Needs the provider's delivery reports, posted as `<channel>.delivered`.
    Delivered,
    Opened,
    Clicked,
}

impl Reached {
    pub fn as_str(self) -> &'static str {
        match self {
            Reached::Sent => "sent",
            Reached::Delivered => "delivered",
            Reached::Opened => "opened",
            Reached::Clicked => "clicked",
        }
    }
    /// Events that show it, for a message on `channel`. A click shows an
    /// open, and an open shows delivery.
    pub fn events(self, channel: Channel) -> Vec<String> {
        self.events_on(channel.as_str())
    }
    /// The same, for a channel named as stored.
    pub fn events_on(self, channel: &str) -> Vec<String> {
        let shows: &[&str] = match self {
            Reached::Sent => &[],
            Reached::Delivered => &["delivered", "opened", "clicked"],
            Reached::Opened => &["opened", "clicked"],
            Reached::Clicked => &["clicked"],
        };
        shows.iter().map(|s| format!("{channel}.{s}")).collect()
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum Method {
    #[default]
    Post,
    Put,
    Patch,
}

fn is_zero(n: &u32) -> bool {
    *n == 0
}
/// The most an event may be reported late and still count.
pub const MAX_LATE_MINUTES: u32 = 1440;

fn hundred() -> usize {
    100
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum NodeKind {
    Delay {
        #[serde(flatten)]
        wait: Wait,
        next: String,
    },
    Condition {
        condition: Condition,
        if_true: String,
        if_false: String,
    },
    /// The same customer always takes the same branch of a given split.
    Split { branches: Vec<SplitBranch> },
    /// Takes the first branch matched by an incoming event, or `on_timeout`.
    WaitForEvent {
        branches: Vec<EventBranch>,
        timeout_seconds: i64,
        on_timeout: String,
        /// Events reported this many minutes late still count, if they
        /// happened before the timeout. The timeout branch waits that long.
        #[serde(default, skip_serializing_if = "is_zero")]
        late_minutes: u32,
    },
    Message {
        channel: Channel,
        template: String,
        #[serde(default)]
        purpose: Purpose,
        /// A marketing message about this topic goes only to customers whose
        /// preferences allow it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        topic: Option<String>,
        /// Go on only once the message got this far...
        #[serde(default, skip_serializing_if = "Option::is_none")]
        wait_for: Option<Reached>,
        /// ...within this long, or take `on_timeout`. Also taken at once if
        /// the message is not sent at all.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        within: Option<Wait>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        on_timeout: Option<String>,
        /// Opens within two minutes of sending, or marked by the provider as
        /// machine opens, are mail scanners and do not count.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        ignore_scanner_opens: bool,
        /// Opens and clicks reported this many minutes late still count, if
        /// they happened in time. `on_timeout` waits that long.
        #[serde(default, skip_serializing_if = "is_zero")]
        late_minutes: u32,
        next: String,
    },
    /// Collects events of a type for a while, then goes on once with all of
    /// them in `vars.digest`, so many become one message.
    Digest {
        event_type: String,
        window: Wait,
        #[serde(default = "hundred")]
        max: usize,
        next: String,
    },
    /// Calls another system. Strings in `url`, `headers` and `body` may use
    /// Liquid. A JSON answer can be kept in `vars.<save_as>`.
    Webhook {
        url: String,
        #[serde(default)]
        method: Method,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        headers: BTreeMap<String, String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        body: Option<Value>,
        /// `PYOUTREACH_SECRET_<NAME>`: signs the body, so the receiver knows it is us.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        signing_secret: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        save_as: Option<String>,
        /// Where to go when the call is refused or keeps failing. Without it,
        /// the execution fails and shows why.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        on_failure: Option<String>,
        next: String,
    },
    /// Finished normally.
    End,
    /// Left early, with a reason operators can filter on.
    Exit { reason: String },
}

/// Why a message is sent, which decides what permission it needs.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Purpose {
    /// Needs the customer's consent and counts against contact limits.
    #[default]
    Marketing,
    /// Part of serving the customer, such as a receipt. Only a restriction of
    /// all processing stops it.
    Transactional,
}
impl Purpose {
    pub fn as_str(self) -> &'static str {
        match self {
            Purpose::Marketing => "marketing",
            Purpose::Transactional => "transactional",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SplitBranch {
    pub weight: u32,
    pub next: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EventBranch {
    pub event_type: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub condition: Option<Condition>,
    /// In a keyed journey, set to false to accept this event whatever its key.
    #[serde(default = "yes")]
    pub same_key: bool,
    pub next: String,
}

fn yes() -> bool {
    true
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Channel {
    Email,
    Sms,
    Push,
    Whatsapp,
}

impl TryFrom<String> for Channel {
    type Error = String;
    fn try_from(s: String) -> Result<Self, String> {
        serde_json::from_value(Value::String(s)).map_err(|e| e.to_string())
    }
}

impl Channel {
    pub fn as_str(self) -> &'static str {
        match self {
            Channel::Email => "email",
            Channel::Sms => "sms",
            Channel::Push => "push",
            Channel::Whatsapp => "whatsapp",
        }
    }
}

impl NodeKind {
    pub fn name(&self) -> &'static str {
        match self {
            NodeKind::Delay { .. } => "delay",
            NodeKind::Condition { .. } => "condition",
            NodeKind::Split { .. } => "split",
            NodeKind::WaitForEvent { .. } => "wait_for_event",
            NodeKind::Message { .. } => "message",
            NodeKind::Digest { .. } => "digest",
            NodeKind::Webhook { .. } => "webhook",
            NodeKind::End => "end",
            NodeKind::Exit { .. } => "exit",
        }
    }

    pub fn targets(&self) -> Vec<&str> {
        match self {
            NodeKind::Delay { next, .. } | NodeKind::Digest { next, .. } => vec![next],
            NodeKind::Message { next, on_timeout, .. } => [Some(next), on_timeout.as_ref()]
                .into_iter()
                .flatten()
                .map(String::as_str)
                .collect(),
            NodeKind::Webhook { next, on_failure, .. } => [Some(next), on_failure.as_ref()]
                .into_iter()
                .flatten()
                .map(String::as_str)
                .collect(),
            NodeKind::Condition { if_true, if_false, .. } => vec![if_true, if_false],
            NodeKind::Split { branches } => branches.iter().map(|b| b.next.as_str()).collect(),
            NodeKind::WaitForEvent {
                branches, on_timeout, ..
            } => branches
                .iter()
                .map(|b| b.next.as_str())
                .chain([on_timeout.as_str()])
                .collect(),
            NodeKind::End | NodeKind::Exit { .. } => vec![],
        }
    }

    pub fn conditions(&self) -> Vec<&Condition> {
        match self {
            NodeKind::Condition { condition, .. } => vec![condition],
            NodeKind::WaitForEvent { branches, .. } => branches.iter().filter_map(|b| b.condition.as_ref()).collect(),
            _ => vec![],
        }
    }

    pub fn needs_profile(&self) -> bool {
        self.conditions().iter().any(|c| c.uses(Source::Profile))
            || match self {
                NodeKind::Delay { wait, .. } | NodeKind::Digest { window: wait, .. } => wait.needs_profile(),
                NodeKind::Message { within: Some(w), .. } => w.needs_profile(),
                NodeKind::Webhook { .. } => true,
                _ => false,
            }
    }

    /// Passing through always takes time or uses up an event, so a loop
    /// containing one of these cannot spin.
    fn is_wait(&self) -> bool {
        matches!(
            self,
            NodeKind::Delay { .. }
                | NodeKind::WaitForEvent { .. }
                | NodeKind::Digest { .. }
                | NodeKind::Message { wait_for: Some(_), .. }
        )
    }
}

/// One thing to fix before publishing. `node` lets the designer highlight it.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Issue {
    pub code: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub node: Option<String>,
    pub message: String,
}

impl Graph {
    pub fn node(&self, id: &str) -> Option<&Node> {
        self.nodes.iter().find(|n| n.id == id)
    }

    /// Every audience this journey depends on.
    pub fn audiences(&self) -> BTreeSet<String> {
        let mut out = BTreeSet::new();
        match &self.trigger {
            Trigger::AudienceEntered { audience_id } => {
                out.insert(audience_id.clone());
            }
            Trigger::Event { condition: Some(c), .. } => c.audiences(&mut out),
            _ => {}
        }
        self.nodes
            .iter()
            .flat_map(|n| n.kind.conditions())
            .for_each(|c| c.audiences(&mut out));
        out
    }

    /// Events from outside that this journey reacts to.
    pub fn event_types(&self) -> BTreeSet<String> {
        let mut out = BTreeSet::new();
        if let Trigger::Event { event_type, .. } = &self.trigger {
            out.insert(event_type.clone());
        }
        for n in &self.nodes {
            match &n.kind {
                NodeKind::WaitForEvent { branches, .. } => out.extend(branches.iter().map(|b| b.event_type.clone())),
                NodeKind::Digest { event_type, .. } => {
                    out.insert(event_type.clone());
                }
                _ => {}
            }
        }
        out
    }

    /// Topics, and the steps that send about each.
    pub fn topics(&self) -> BTreeMap<&str, Vec<&str>> {
        let mut out: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
        for n in &self.nodes {
            if let NodeKind::Message { topic: Some(t), .. } = &n.kind {
                out.entry(t).or_default().push(&n.id);
            }
        }
        out
    }

    /// Template key to the steps and channels that use it.
    pub fn templates(&self) -> BTreeMap<&str, Vec<(&str, Channel)>> {
        let mut out: BTreeMap<&str, Vec<(&str, Channel)>> = BTreeMap::new();
        for n in &self.nodes {
            if let NodeKind::Message { channel, template, .. } = &n.kind {
                out.entry(template).or_default().push((&n.id, *channel));
            }
        }
        out
    }

    pub fn parse_and_validate(raw: &Value) -> Result<Graph, Vec<Issue>> {
        let graph: Graph = serde_json::from_value(raw.clone()).map_err(|e| {
            vec![Issue {
                code: "invalid_graph",
                node: None,
                message: e.to_string(),
            }]
        })?;
        let issues = graph.issues();
        if issues.is_empty() {
            Ok(graph)
        } else {
            Err(issues)
        }
    }

    fn issues(&self) -> Vec<Issue> {
        let mut out = vec![];
        let mut add = |code, node: Option<&str>, message: String| {
            out.push(Issue {
                code,
                node: node.map(String::from),
                message,
            })
        };

        if self.nodes.len() > MAX_NODES {
            add(
                "too_many_nodes",
                None,
                format!("a journey can have at most {MAX_NODES} steps"),
            );
            return out;
        }
        let mut by_id: HashMap<&str, &Node> = HashMap::new();
        for n in &self.nodes {
            if n.id.trim().is_empty() {
                add("empty_id", None, "a step has no id".into());
            }
            if by_id.insert(&n.id, n).is_some() {
                add(
                    "duplicate_id",
                    Some(&n.id),
                    format!("more than one step is called '{}'", n.id),
                );
            }
        }

        match &self.trigger {
            Trigger::Event {
                event_type,
                condition,
                key,
                max_event_age_hours,
            } => {
                if max_event_age_hours.is_some_and(|h| !(1..=8784).contains(&h)) {
                    add("trigger", None, "max_event_age_hours must be 1 to 8784 (a year)".into());
                }
                if key
                    .as_ref()
                    .is_some_and(|k| k.is_empty() || k.iter().any(|p| p.is_empty()))
                {
                    add("trigger", None, "the journey key has no field path".into());
                }
                if event_type.trim().is_empty() {
                    add("trigger", None, "choose the event that starts this journey".into());
                }
                if let Some(c) = condition {
                    if c.uses(Source::Profile) || c.uses(Source::Vars) {
                        add(
                            "trigger",
                            None,
                            "the trigger can only test the event itself; use a condition step for profile data".into(),
                        );
                    }
                    let mut p = vec![];
                    c.problems(&mut p);
                    p.into_iter().for_each(|m| add("condition", None, m));
                    let mut e = vec![];
                    c.engagements(&mut e);
                    if !e.is_empty() {
                        add(
                            "condition",
                            None,
                            "the trigger cannot ask about a message; use a condition step".into(),
                        );
                    }
                }
            }
            Trigger::AudienceEntered { audience_id } if audience_id.trim().is_empty() => {
                add("trigger", None, "choose the audience that starts this journey".into())
            }
            Trigger::Webhook { customer_path }
                if customer_path.is_empty() || customer_path.iter().any(|p| p.is_empty()) =>
            {
                add(
                    "trigger",
                    None,
                    "say where the customer's id is in what is posted".into(),
                )
            }
            Trigger::Schedule {
                audience_id,
                everyone,
                start,
                every,
                until,
                unit,
            } => {
                match (audience_id.as_deref().map(str::trim), everyone) {
                    (Some(""), _) | (None, false) => add("trigger", None, "choose an audience, or everyone".into()),
                    (Some(_), true) => add("trigger", None, "choose an audience or everyone, not both".into()),
                    _ => {}
                }
                if let Some(n) = every {
                    let next = unit.add(*start, *n);
                    if *n < 1 || next.is_none_or(|t| t - *start < chrono::Duration::hours(1)) {
                        add("trigger", None, "a schedule repeats at most every hour".into());
                    }
                }
                if until.is_some_and(|u| u < *start) {
                    add("trigger", None, "the schedule ends before it starts".into());
                }
            }
            Trigger::JourneyFinished { status: Some(s), .. }
                if !["completed", "exited", "failed"].contains(&s.as_str()) =>
            {
                add("trigger", None, "the status is completed, exited or failed".into())
            }
            _ => {}
        }
        if matches!(self.reentry, Reentry::AfterExit { cooldown_seconds } if cooldown_seconds < 0) {
            add("reentry", None, "the re-entry cooldown cannot be negative".into());
        }

        if self
            .entry_limit
            .is_some_and(|l| l.max_entries < 1 || !(1..=MAX_WAIT_SECONDS).contains(&l.window_seconds))
        {
            add(
                "entry_limit",
                None,
                "the entry limit needs at least 1 entry and 1 second".into(),
            );
        }

        if let Some(p) = self.holdout_percent {
            if !(1..=50).contains(&p) {
                add("holdout", None, "the holdout must be 1 to 50 percent".into());
            }
            let service = |n: &&Node| {
                matches!(
                    n.kind,
                    NodeKind::Message {
                        purpose: Purpose::Transactional,
                        ..
                    }
                )
            };
            if let Some(n) = self.nodes.iter().find(service) {
                let why =
                    "held-out customers would not get this transactional message; take it out or drop the holdout";
                add("holdout", Some(&n.id), why.into());
            }
        }

        for n in &self.nodes {
            let id = Some(n.id.as_str());
            let bad_wait = |s: i64| !(1..=MAX_WAIT_SECONDS).contains(&s);
            if let Some(w) = &n.wait {
                if w.is_empty() {
                    add(
                        "wait",
                        id,
                        "say how long to wait before this step, or take the wait out".into(),
                    );
                }
                w.problems().into_iter().for_each(|m| add("wait", id, m));
            }
            if let NodeKind::Message {
                wait_for,
                within,
                on_timeout,
                ignore_scanner_opens,
                late_minutes,
                ..
            } = &n.kind
            {
                if wait_for.is_none() && (*ignore_scanner_opens || *late_minutes > 0) {
                    add(
                        "wait_for",
                        id,
                        "ignore_scanner_opens and late_minutes are for waiting for a message: add wait_for".into(),
                    );
                }
                if *late_minutes > MAX_LATE_MINUTES {
                    add("wait_for", id, format!("late_minutes is at most {MAX_LATE_MINUTES}"));
                }
                match (wait_for, within, on_timeout) {
                    (None, None, None) => {}
                    (Some(_), Some(w), Some(_)) => {
                        if w.is_empty() {
                            add("wait_for", id, "say how long to wait for the message".into());
                        }
                        w.problems().into_iter().for_each(|m| add("wait_for", id, m));
                        if w.best_time.is_some() {
                            add(
                                "wait_for",
                                id,
                                "best_time is for the wait before a step, not for how long to wait for a message"
                                    .into(),
                            );
                        }
                    }
                    _ => add(
                        "wait_for",
                        id,
                        "waiting for a message needs wait_for, within and on_timeout together".into(),
                    ),
                }
            }
            match &n.kind {
                NodeKind::Delay { wait, .. } => {
                    if wait.is_empty() {
                        add("wait_length", id, "say how long to wait".into());
                    }
                    wait.problems().into_iter().for_each(|m| add("wait_length", id, m));
                }
                NodeKind::Digest {
                    event_type,
                    window,
                    max,
                    ..
                } => {
                    if event_type.trim().is_empty() {
                        add("digest", id, "choose which events to collect".into());
                    }
                    if window.is_empty() {
                        add("digest", id, "say how long to collect for".into());
                    }
                    window.problems().into_iter().for_each(|m| add("digest", id, m));
                    if window.best_time.is_some() {
                        add(
                            "digest",
                            id,
                            "best_time is for the wait before a step, not a digest's window".into(),
                        );
                    }
                    if !(1..=1000).contains(max) {
                        add("digest", id, "collect 1 to 1000 events".into());
                    }
                }
                NodeKind::Webhook {
                    url,
                    headers,
                    save_as,
                    signing_secret,
                    ..
                } => {
                    let fixed = url.split("{{").next().unwrap_or_default();
                    if !(fixed.starts_with("https://") || fixed.starts_with("http://")) || fixed.len() < 10 {
                        add(
                            "webhook",
                            id,
                            "the address must start with https:// and name a host".into(),
                        );
                    }
                    if headers
                        .keys()
                        .any(|h| h.parse::<reqwest::header::HeaderName>().is_err())
                    {
                        add("webhook", id, "a header name is not valid".into());
                    }
                    let good = |s: &str| !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
                    if save_as.as_deref().is_some_and(|s| !good(s) || s == "digest") {
                        add(
                            "webhook",
                            id,
                            "save_as is a name of letters, digits and _, other than digest".into(),
                        );
                    }
                    if signing_secret.as_deref().is_some_and(|s| !good(s)) {
                        add(
                            "webhook",
                            id,
                            "signing_secret names PYOUTREACH_SECRET_<NAME>: give the NAME".into(),
                        );
                    }
                }
                NodeKind::Split { branches } => {
                    if branches.iter().map(|b| b.weight as u64).sum::<u64>() == 0 {
                        add(
                            "split",
                            id,
                            "a split needs at least one branch with a weight above 0".into(),
                        );
                    }
                }
                NodeKind::WaitForEvent {
                    branches,
                    timeout_seconds,
                    late_minutes,
                    ..
                } => {
                    if branches.is_empty() || branches.iter().any(|b| b.event_type.trim().is_empty()) {
                        add("event", id, "choose which events to wait for".into());
                    }
                    if *late_minutes > MAX_LATE_MINUTES {
                        add("wait_length", id, format!("late_minutes is at most {MAX_LATE_MINUTES}"));
                    }
                    let mut e = vec![];
                    branches
                        .iter()
                        .filter_map(|b| b.condition.as_ref())
                        .for_each(|c| c.engagements(&mut e));
                    if !e.is_empty() {
                        add(
                            "condition",
                            id,
                            "an event wait cannot ask about a message; put a condition step after it".into(),
                        );
                    }
                    if bad_wait(*timeout_seconds) {
                        add(
                            "wait_length",
                            id,
                            "the timeout must be between 1 second and 1 year".into(),
                        );
                    }
                }
                NodeKind::Message { template, .. } if template.trim().is_empty() => {
                    add("template", id, "choose a template".into())
                }
                NodeKind::Message {
                    topic: Some(_),
                    purpose: Purpose::Transactional,
                    ..
                } => add(
                    "topic",
                    id,
                    "a transactional message goes regardless of topics; take the topic out".into(),
                ),
                _ => {}
            }
            for c in n.kind.conditions() {
                let mut p = vec![];
                c.problems(&mut p);
                p.into_iter().for_each(|m| add("condition", id, m));
            }
            if let NodeKind::Condition { condition, .. } = &n.kind {
                let mut e = vec![];
                condition.engagements(&mut e);
                for e in e {
                    let is_message = by_id
                        .get(e.step.as_str())
                        .is_some_and(|m| matches!(m.kind, NodeKind::Message { .. }));
                    if !is_message && !e.step.trim().is_empty() {
                        add(
                            "condition",
                            id,
                            format!("'{}' is not a message step of this journey", e.step),
                        );
                    }
                }
            }
            for t in n.kind.targets() {
                if !by_id.contains_key(t) {
                    add(
                        "missing_target",
                        id,
                        format!("this step leads to '{t}', which does not exist"),
                    );
                }
            }
        }
        if !by_id.contains_key(self.entry.as_str()) {
            add("entry", None, format!("the first step '{}' does not exist", self.entry));
        }
        // Path checks are only meaningful once every link resolves.
        if !out.is_empty() {
            return out;
        }

        let mut reached = HashSet::new();
        let mut todo = vec![self.entry.as_str()];
        while let Some(id) = todo.pop() {
            if reached.insert(id) {
                todo.extend(by_id[id].kind.targets());
            }
        }
        let mut finishes: HashSet<&str> = self
            .nodes
            .iter()
            .filter(|n| n.kind.targets().is_empty())
            .map(|n| n.id.as_str())
            .collect();
        loop {
            let before = finishes.len();
            for n in &self.nodes {
                if n.kind.targets().iter().any(|t| finishes.contains(t)) {
                    finishes.insert(&n.id);
                }
            }
            if finishes.len() == before {
                break;
            }
        }
        for n in &self.nodes {
            let id = n.id.as_str();
            let mut issue = |code, message: &str| {
                out.push(Issue {
                    code,
                    node: Some(id.into()),
                    message: message.into(),
                })
            };
            if !reached.contains(id) {
                issue("unreachable", "no path leads to this step");
            } else if !finishes.contains(id) {
                issue("no_exit", "customers who reach this step can never leave the journey");
            }
            if !n.waits() && self.loops_without_waiting(id, &by_id) {
                issue(
                    "endless_loop",
                    "this step loops back to itself without a delay or event wait",
                );
            }
        }
        out
    }

    fn loops_without_waiting(&self, start: &str, by_id: &HashMap<&str, &Node>) -> bool {
        let mut seen = HashSet::new();
        let mut todo = by_id[start].kind.targets();
        while let Some(id) = todo.pop() {
            if id == start {
                return true;
            }
            let node = by_id[id];
            if !node.waits() && seen.insert(node.id.as_str()) {
                todo.extend(node.kind.targets());
            }
        }
        false
    }
}

impl Node {
    fn waits(&self) -> bool {
        self.kind.is_wait() || self.wait.as_ref().is_some_and(|w| !w.is_empty())
    }
    pub fn needs_profile(&self) -> bool {
        self.kind.needs_profile() || self.wait.as_ref().is_some_and(Wait::needs_profile)
    }
}

/// The journey key carried by an event. Only text and numbers can be keys.
pub fn key_value(path: &[String], data: &Value) -> Option<String> {
    match path.iter().try_fold(data, |v, k| v.get(k))? {
        Value::String(s) if !s.is_empty() => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

/// The same people every time, and not the ones another journey holds out.
pub fn held_out(percent: u32, customer: &str, journey: uuid::Uuid) -> bool {
    fnv(&format!("holdout:{journey}:{customer}")) % 100 < u64::from(percent)
}

pub(crate) fn fnv(text: &str) -> u64 {
    text.bytes().fold(0xcbf29ce484222325, |hash, byte| {
        (hash ^ byte as u64).wrapping_mul(0x100000001b3)
    })
}

/// Deterministic weighted choice, carried over from PyCustomerHub: FNV-1a of
/// customer and node, so a customer always lands in the same branch.
/// Returns `None` only for a split with no weight, which cannot be published.
pub fn choose_branch<'a>(branches: &'a [SplitBranch], customer: &str, node: &str) -> Option<&'a SplitBranch> {
    let hash = fnv(&format!("{customer}:{node}"));
    let total: u64 = branches.iter().map(|b| b.weight as u64).sum();
    let mut point = hash.checked_rem(total)?;
    branches.iter().find(|b| {
        let hit = point < b.weight as u64;
        if !hit {
            point -= b.weight as u64;
        }
        hit
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn codes(nodes: Value) -> Vec<&'static str> {
        let g = json!({"trigger": {"kind": "api"}, "entry": "a", "nodes": nodes});
        match Graph::parse_and_validate(&g) {
            Ok(_) => vec![],
            Err(i) => i.into_iter().map(|i| i.code).collect(),
        }
    }

    #[test]
    fn valid_graph_with_a_reminder_loop() {
        assert!(codes(json!([
            {"id": "a", "kind": "message", "channel": "email", "template": "t", "next": "w"},
            {"id": "w", "kind": "wait_for_event", "timeout_seconds": 60, "on_timeout": "a",
             "branches": [{"event_type": "paid", "next": "e"}]},
            {"id": "e", "kind": "end"}
        ]))
        .is_empty());
    }

    #[test]
    fn defects_from_the_old_engine_cannot_be_published() {
        // J6: link to a step that does not exist.
        assert_eq!(
            codes(json!([{"id": "a", "kind": "delay", "seconds": 1, "next": "nope"}])),
            ["missing_target"]
        );
        // J7: split with no branches.
        assert_eq!(codes(json!([{"id": "a", "kind": "split", "branches": []}])), ["split"]);
        // J8: loop that never waits.
        let c = codes(json!([{"id": "a", "kind": "split", "branches": [
            {"weight": 1, "next": "a"}, {"weight": 1, "next": "e"}]}, {"id": "e", "kind": "end"}]));
        assert_eq!(c, ["endless_loop"]);
    }

    #[test]
    fn other_problems() {
        let end = json!({"id": "e", "kind": "end"});
        assert_eq!(codes(json!([end])), ["entry"]);
        assert_eq!(codes(json!([{"id": "a", "kind": "end"}, end])), ["unreachable"]);
        assert_eq!(
            codes(json!([{"id": "a", "kind": "end"}, {"id": "a", "kind": "end"}])),
            ["duplicate_id"]
        );
        assert_eq!(
            codes(json!([{"id": "a", "kind": "delay", "seconds": 5, "next": "a"}])),
            ["no_exit"]
        );
        assert_eq!(
            codes(json!([{"id": "a", "kind": "delay", "seconds": 0, "next": "e"}, end])),
            ["wait_length"]
        );
        assert_eq!(codes(json!([{"id": "a", "kind": "teleport"}])), ["invalid_graph"]);
        assert_eq!(
            codes(
                json!([{"id": "a", "kind": "wait_for_event", "branches": [], "timeout_seconds": 5, "on_timeout": "e"}, end])
            ),
            ["event"]
        );
    }

    #[test]
    fn trigger_cannot_read_the_profile() {
        let g = json!({"trigger": {"kind": "event", "event_type": "x", "condition":
            {"compare": {"source": "profile", "path": ["a"], "op": "exists"}}},
            "entry": "a", "nodes": [{"id": "a", "kind": "end"}]});
        assert_eq!(Graph::parse_and_validate(&g).unwrap_err()[0].code, "trigger");
    }

    #[test]
    fn split_is_stable_and_follows_weights() {
        let b = |w: &[u32]| -> Vec<SplitBranch> {
            w.iter()
                .enumerate()
                .map(|(i, w)| SplitBranch {
                    weight: *w,
                    next: i.to_string(),
                })
                .collect()
        };
        let branches = b(&[80, 0, 20]);
        let mut counts = [0; 3];
        for i in 0..10_000 {
            let c = format!("customer-{i}");
            let pick = &choose_branch(&branches, &c, "s").unwrap().next;
            assert_eq!(pick, &choose_branch(&branches, &c, "s").unwrap().next);
            counts[pick.parse::<usize>().unwrap()] += 1;
        }
        assert_eq!(counts[1], 0);
        assert!((7_700..8_300).contains(&counts[0]), "{counts:?}");
        assert!(choose_branch(&[], "c", "s").is_none());
        assert!(choose_branch(&b(&[0]), "c", "s").is_none());
    }
}
