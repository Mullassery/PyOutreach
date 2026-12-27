//! How journeys perform, side by side and step by step, and how they interact.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use serde_json::{json, Value};
use uuid::Uuid;

use super::members::{Dimension, Start};
use super::{Query, Report};
use crate::{Error, Result};

const OUTCOMES: [&str; 14] = [
    "sent",
    "failed",
    "suppressed",
    "unknown",
    "expired",
    "cancelled",
    "delivered",
    "displayed",
    "opened",
    "clicked",
    "replied",
    "bounced",
    "complained",
    "unsubscribed",
];

fn rate(part: i64, whole: i64) -> Option<f64> {
    (whole > 0).then_some(part as f64 / whole as f64)
}

impl Report<'_> {
    /// Every journey entered in the period, or each version of them. With a
    /// goal, also how they convert and how fast.
    pub async fn journeys(&mut self) -> Result<Value> {
        let per_version = match self.p.by.as_deref() {
            None | Some("journey") => false,
            Some("version") => true,
            _ => return Err(Error::Invalid("'by' is journey or version here".into())),
        };
        let v = if per_version { "e.journey_version" } else { "NULL::int" };
        let ids = self.journey_ids()?;
        type Row = (
            Uuid,
            String,
            Option<i32>,
            i64,
            i64,
            i64,
            i64,
            i64,
            i64,
            i64,
            Option<f64>,
        );
        let mut q = Query::new(format!(
            "SELECT e.journey_id, COALESCE(j.name, 'deleted'), {v}, count(*), count(DISTINCT e.person),
                count(*) FILTER (WHERE f.completed), count(*) FILTER (WHERE f.exited AND NOT f.completed),
                count(*) FILTER (WHERE f.failed AND NOT f.completed AND NOT f.exited),
                count(*) FILTER (WHERE f.cancelled), count(*) FILTER (WHERE f.completed IS NULL),
                avg(extract(epoch FROM f.completed_at - e.occurred_at))::float8
             FROM analytics e LEFT JOIN journeys j ON j.id=e.journey_id
             LEFT JOIN (SELECT execution_id, bool_or(event_name='journey.completed') completed, bool_or(event_name='journey.exited') exited,
                    bool_or(event_name='journey.failed') failed, bool_or(event_name='journey.cancelled') cancelled,
                    max(occurred_at) FILTER (WHERE event_name='journey.completed') completed_at
                FROM analytics WHERE origin='pyoutreach' AND event_name IN ('journey.completed','journey.exited','journey.failed','journey.cancelled')
                AND tenant_id="
        ));
        q.push_bind(self.tenant)
            .push(" GROUP BY execution_id) f ON f.execution_id=e.execution_id WHERE e.origin='pyoutreach' AND e.event_name='journey.entered' AND e.tenant_id=")
            .push_bind(self.tenant);
        q.push(" AND e.occurred_at >= ")
            .push_bind(self.from)
            .push(" AND e.occurred_at < ")
            .push_bind(self.to);
        if !ids.is_empty() {
            q.push(" AND e.journey_id=ANY(").push_bind(ids.clone()).push(")");
        }
        q.push(" GROUP BY 1,2,3 ORDER BY 4 DESC, 2, 3");
        let rows: Vec<Row> = q.build_query_as().fetch_all(&mut *self.tx).await?;

        // Messages of those same runs, whenever they were sent or opened.
        let mut q = Query::new(format!(
            "SELECT e.journey_id, {v}, m.channel, substr(m.event_name, 9), count(DISTINCT m.message_id)
             FROM analytics e JOIN analytics m ON m.execution_id=e.execution_id AND m.tenant_id=e.tenant_id
                AND m.origin='pyoutreach' AND m.event_name LIKE 'message.%'
             WHERE e.origin='pyoutreach' AND e.event_name='journey.entered' AND e.tenant_id="
        ));
        q.push_bind(self.tenant);
        q.push(" AND e.occurred_at >= ")
            .push_bind(self.from)
            .push(" AND e.occurred_at < ")
            .push_bind(self.to);
        if !ids.is_empty() {
            q.push(" AND e.journey_id=ANY(").push_bind(ids).push(")");
        }
        q.push(" GROUP BY 1,2,3,4");
        let counts: Vec<(Uuid, Option<i32>, String, String, i64)> = q.build_query_as().fetch_all(&mut *self.tx).await?;
        type ByStep<'a> = BTreeMap<String, BTreeMap<&'a str, i64>>;
        let mut channels: HashMap<(Uuid, Option<i32>), ByStep> = HashMap::new();
        for (id, version, channel, what, n) in &counts {
            if OUTCOMES.contains(&what.as_str()) {
                let c = channels
                    .entry((*id, *version))
                    .or_default()
                    .entry(channel.clone())
                    .or_default();
                c.insert(what.as_str(), *n);
            }
        }

        let mut converts = HashMap::new();
        let window = self.window_days()?;
        if self.p.goal.is_some() {
            // Named by journey, which is unique.
            let mut by = vec![("journey".to_string(), Dimension::Journey)];
            if per_version {
                by.push(("version".into(), Dimension::Version));
            }
            let cohorts = self.cohorts_by(&Start::JourneyEntry, &by, window).await?;
            for c in cohorts {
                let version = c.group.get("version").and_then(|v| v.parse::<i32>().ok());
                converts.insert((c.group["journey"].clone(), version), c);
            }
        }
        let out: Vec<Value> = rows
            .into_iter()
            .map(|(id, name, version, entries, customers, completed, exited, failed, cancelled, active, seconds)| {
                let messages: BTreeMap<String, Value> = channels
                    .remove(&(id, version))
                    .unwrap_or_default()
                    .into_iter()
                    .map(|(channel, n)| {
                        let of = |k: &str| n.get(k).copied().unwrap_or(0);
                        let tried = of("sent") + of("failed") + of("unknown");
                        let mut v = json!({
                            "accepted_rate": rate(of("sent"), tried), "open_rate": rate(of("opened"), of("sent")),
                            "click_rate": rate(of("clicked"), of("sent")), "reply_rate": rate(of("replied"), of("sent")),
                            "unsubscribe_rate": rate(of("unsubscribed"), of("sent")),
                        });
                        OUTCOMES.iter().for_each(|k| v[*k] = json!(of(k)));
                        (channel, v)
                    })
                    .collect();
                let mut row = json!({
                    "journey_id": id, "journey": name, "entries": entries, "customers": customers, "active": active,
                    "completed": completed, "exited": exited, "failed": failed, "cancelled": cancelled,
                    "completion_rate": rate(completed, entries), "average_seconds_to_complete": seconds, "messages": messages,
                });
                if per_version {
                    row["version"] = json!(version);
                }
                if self.p.goal.is_some() {
                    row["conversion"] = json!(converts.remove(&(name, version)));
                }
                row
            })
            .collect();
        Ok(json!({"from": self.from, "to": self.to, "window_days": window, "journeys": out}))
    }

    /// Where people go inside one version of a journey, and where they stop.
    pub async fn steps(&mut self) -> Result<Value> {
        let (id, name, version, graph) = self.journey().await?;
        let goal = match self.p.goal {
            Some(_) => Some(self.goal().await?),
            None => None,
        };
        let window = self.window_days()?;
        let mut q = Query::new("WITH ");
        match &goal {
            Some(g) => super::push_conversions(&mut q, self.tenant, g),
            None => {
                q.push("conv AS (SELECT ''::text AS person, now() AS at WHERE false)");
            }
        }
        q.push(", runs AS MATERIALIZED (SELECT e.execution_id, e.person, EXISTS (SELECT 1 FROM analytics f WHERE f.execution_id=e.execution_id
                AND f.event_name IN ('journey.completed','journey.exited','journey.failed','journey.cancelled')) AS over
              FROM analytics e WHERE e.origin='pyoutreach' AND e.event_name='journey.entered' AND e.tenant_id=").push_bind(self.tenant);
        q.push(" AND e.journey_id=")
            .push_bind(id)
            .push(" AND e.journey_version=")
            .push_bind(version);
        q.push(" AND e.occurred_at >= ")
            .push_bind(self.from)
            .push(" AND e.occurred_at < ")
            .push_bind(self.to);
        // A loop can pass a step many times; a run still counts once.
        q.push("), at AS MATERIALIZED (SELECT r.execution_id, r.person, r.over, s.journey_step_id AS step, min(s.occurred_at) AS first_at,
                bool_or(s.event_name='journey.step_finished') AS finished,
                array_agg(DISTINCT s.properties->>'next') FILTER (WHERE s.properties->>'next' IS NOT NULL) AS nexts
              FROM runs r JOIN analytics s ON s.execution_id=r.execution_id AND s.origin='pyoutreach' AND s.event_name LIKE 'journey.step_%'
              GROUP BY 1,2,3,4)
            SELECT step, count(*), count(*) FILTER (WHERE finished), count(*) FILTER (WHERE NOT finished AND over),
                count(DISTINCT person), count(DISTINCT person) FILTER (WHERE EXISTS (SELECT 1 FROM conv c WHERE c.person=at.person
                    AND c.at >= at.first_at AND c.at < at.first_at + make_interval(days => ").push_bind(window as i32).push(")))
            FROM at GROUP BY step");
        let rows: Vec<(String, i64, i64, i64, i64, i64)> = q.build_query_as().fetch_all(&mut *self.tx).await?;
        let branches: Vec<(String, String, i64)> = sqlx::query_as(
            "SELECT s.journey_step_id, s.properties->>'next', count(DISTINCT s.execution_id) FROM analytics e
             JOIN analytics s ON s.execution_id=e.execution_id AND s.event_name='journey.step_finished' AND s.properties ? 'next'
             WHERE e.origin='pyoutreach' AND e.event_name='journey.entered' AND e.tenant_id=$1 AND e.journey_id=$2 AND e.journey_version=$3
               AND e.occurred_at >= $4 AND e.occurred_at < $5 GROUP BY 1,2",
        )
        .bind(self.tenant)
        .bind(id)
        .bind(version)
        .bind(self.from)
        .bind(self.to)
        .fetch_all(&mut *self.tx)
        .await?;
        let entries: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM analytics WHERE origin='pyoutreach' AND event_name='journey.entered' AND tenant_id=$1 AND journey_id=$2
             AND journey_version=$3 AND occurred_at >= $4 AND occurred_at < $5",
        )
        .bind(self.tenant)
        .bind(id)
        .bind(version)
        .bind(self.from)
        .bind(self.to)
        .fetch_one(&mut *self.tx)
        .await?;
        let found: HashMap<&str, _> = rows.iter().map(|r| (r.0.as_str(), r)).collect();
        let steps: Vec<Value> = graph
            .nodes
            .iter()
            .map(|n| {
                let (reached, finished, stopped, people, converted) = found
                    .get(n.id.as_str())
                    .map_or((0, 0, 0, 0, 0), |r| (r.1, r.2, r.3, r.4, r.5));
                let went: BTreeMap<&str, i64> = branches
                    .iter()
                    .filter(|b| b.0 == n.id)
                    .map(|b| (b.1.as_str(), b.2))
                    .collect();
                let mut v = json!({
                    "step": n.id, "kind": n.kind.name(), "reached": reached, "reached_share": rate(reached, entries),
                    "went_on_to": went, "waiting": reached - finished - stopped,
                    // Ended while here: cancelled, failed, restricted or erased.
                    "stopped_here": stopped,
                });
                if goal.is_some() {
                    v["customers"] = json!(people);
                    v["converted_after"] = json!(converted);
                    v["conversion_rate_after"] = json!(rate(converted, people));
                }
                v
            })
            .collect();
        Ok(json!({
            "journey_id": id, "journey": name, "version": version, "from": self.from, "to": self.to,
            "entries": entries, "steps": steps,
        }))
    }

    /// Who does one event, then the next, in order, each within the window
    /// after the first. Any event name works, `journey.entered` too.
    pub async fn funnel(&mut self) -> Result<Value> {
        let names: Vec<String> = self
            .p
            .steps
            .iter()
            .flat_map(|s| s.split(','))
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        if !(2..=10).contains(&names.len()) {
            return Err(Error::Invalid("name 2 to 10 event types in 'steps', in order".into()));
        }
        let window = self.window_days()?;
        let mut q = Query::new("WITH s0 AS MATERIALIZED (SELECT person, min(occurred_at) AS t0, min(occurred_at) AS at FROM analytics WHERE tenant_id=");
        q.push_bind(self.tenant).push(" AND event_name=").push_bind(&names[0]);
        q.push(" AND occurred_at >= ")
            .push_bind(self.from)
            .push(" AND occurred_at < ")
            .push_bind(self.to);
        q.push(" GROUP BY person)");
        for (i, name) in names.iter().enumerate().skip(1) {
            let before = i - 1;
            q.push(format!(", s{i} AS MATERIALIZED (SELECT p.person, p.t0, min(a.occurred_at) AS at FROM s{before} p JOIN analytics a
                ON a.person=p.person AND a.occurred_at > p.at AND a.occurred_at < p.t0 + make_interval(days => "));
            q.push_bind(window as i32)
                .push(") AND a.tenant_id=")
                .push_bind(self.tenant);
            q.push(" AND a.event_name=")
                .push_bind(name)
                .push(" GROUP BY p.person, p.t0)");
        }
        q.push(" SELECT * FROM (");
        for i in 0..names.len() {
            if i > 0 {
                q.push(" UNION ALL ");
            }
            // Median time from the step before.
            if i == 0 {
                q.push("SELECT 0 AS i, count(*) AS n, NULL::float8 AS median FROM s0");
            } else {
                q.push(format!(
                    "SELECT {i}, count(*), percentile_cont(0.5) WITHIN GROUP (ORDER BY extract(epoch FROM s{i}.at - b.at))::float8
                     FROM s{i} JOIN s{} b ON b.person=s{i}.person",
                    i - 1
                ));
            }
        }
        q.push(") x ORDER BY i");
        let rows: Vec<(i32, i64, Option<f64>)> = q.build_query_as().fetch_all(&mut *self.tx).await?;
        let mut before = rows[0].1;
        let steps: Vec<Value> = names
            .iter()
            .zip(&rows)
            .map(|(name, (_, n, median))| {
                let v = json!({
                    "event": name, "people": n, "share_of_first": rate(*n, rows[0].1), "share_of_previous": rate(*n, before),
                    "lost": before - n, "median_seconds_from_previous": median,
                });
                before = *n;
                v
            })
            .collect();
        Ok(json!({"from": self.from, "to": self.to, "window_days": window, "steps": steps}))
    }

    /// Which journeys reach the same people.
    pub async fn overlap(&mut self) -> Result<Value> {
        let rows: Vec<(Uuid, Uuid, i64)> = sqlx::query_as(
            "WITH p AS MATERIALIZED (SELECT DISTINCT person, journey_id FROM analytics WHERE tenant_id=$1 AND origin='pyoutreach'
                AND event_name='journey.entered' AND occurred_at >= $2 AND occurred_at < $3)
             SELECT a.journey_id, b.journey_id, count(*) FROM p a JOIN p b ON a.person=b.person AND a.journey_id <= b.journey_id
             GROUP BY 1,2",
        )
        .bind(self.tenant)
        .bind(self.from)
        .bind(self.to)
        .fetch_all(&mut *self.tx)
        .await?;
        let names: HashMap<Uuid, String> =
            sqlx::query_as::<_, (Uuid, String)>("SELECT id, name FROM journeys WHERE tenant_id=$1")
                .bind(self.tenant)
                .fetch_all(&mut *self.tx)
                .await?
                .into_iter()
                .collect();
        let size: HashMap<Uuid, i64> = rows.iter().filter(|r| r.0 == r.1).map(|r| (r.0, r.2)).collect();
        let mut pairs: Vec<_> = rows.iter().filter(|r| r.0 != r.1).collect();
        pairs.sort_by_key(|r| (-r.2, r.0, r.1));
        let pairs: Vec<Value> = pairs
            .into_iter()
            .take(self.p.limit.unwrap_or(100))
            .map(|(a, b, n)| {
                json!({"journeys": [names.get(a), names.get(b)], "journey_ids": [a, b], "customers": n,
                    "share_of_first": rate(*n, size[a]), "share_of_second": rate(*n, size[b])})
            })
            .collect();
        Ok(json!({"from": self.from, "to": self.to, "pairs": pairs}))
    }

    /// How people respond to being messaged more often. More messages go to
    /// more active people, so this shows saturation, not cause.
    pub async fn frequency(&mut self) -> Result<Value> {
        let goal = self.goal().await?;
        let mut q = Query::new("WITH ");
        super::push_conversions(&mut q, self.tenant, &goal);
        q.push(
            ", p AS (SELECT person, count(DISTINCT message_id) FILTER (WHERE event_name='message.sent') AS sent,
                count(DISTINCT message_id) FILTER (WHERE event_name='message.clicked') AS clicked,
                bool_or(event_name IN ('message.unsubscribed','message.complained')) AS left_us
              FROM analytics WHERE origin='pyoutreach' AND event_name LIKE 'message.%' AND tenant_id=",
        )
        .push_bind(self.tenant);
        q.push(" AND occurred_at >= ")
            .push_bind(self.from)
            .push(" AND occurred_at < ")
            .push_bind(self.to);
        q.push(" GROUP BY person) SELECT CASE WHEN sent <= 3 THEN sent WHEN sent <= 5 THEN 4 WHEN sent <= 10 THEN 6 ELSE 11 END::int8,
                count(*), sum(sent)::int8, sum(clicked)::int8, count(*) FILTER (WHERE left_us),
                count(*) FILTER (WHERE EXISTS (SELECT 1 FROM conv c WHERE c.person=p.person AND c.at >= ").push_bind(self.from);
        q.push(" AND c.at < ")
            .push_bind(self.to)
            .push(")) FROM p WHERE sent > 0 GROUP BY 1 ORDER BY 1");
        let rows: Vec<(i64, i64, i64, i64, i64, i64)> = q.build_query_as().fetch_all(&mut *self.tx).await?;
        let name = |b| match b {
            4 => "4-5".to_string(),
            6 => "6-10".into(),
            11 => "11+".into(),
            n => n.to_string(),
        };
        let rows: Vec<Value> = rows
            .into_iter()
            .map(|(b, people, sent, clicked, left, converted)| {
                json!({"messages": name(b), "customers": people, "converted": converted, "conversion_rate": rate(converted, people),
                    "clicks_per_message": rate(clicked, sent), "unsubscribed": left, "unsubscribe_rate": rate(left, people)})
            })
            .collect();
        Ok(json!({"from": self.from, "to": self.to, "groups": rows,
            "note": "Active people get more messages and buy more anyway. To learn what frequency causes, use a holdout."}))
    }

    /// The journeys and versions that a person can be sent by, as arms.
    pub(super) async fn cohorts_by(
        &mut self,
        start: &Start,
        by: &[(String, Dimension)],
        window: i64,
    ) -> Result<Vec<super::cohorts::Cohort>> {
        let (groups, _) = self.tallies(start, by, window).await?;
        Ok(groups
            .into_iter()
            .map(|(g, mut t)| t.finish(super::members::label(by, &g), window))
            .collect())
    }

    /// Event names seen in the period, for building reports.
    pub async fn event_names(&mut self) -> Result<Value> {
        let rows: Vec<(String, String, i64)> = sqlx::query_as(
            "SELECT event_name, origin, count(*) FROM analytics WHERE tenant_id=$1 AND occurred_at >= $2 AND occurred_at < $3
             GROUP BY 1,2 ORDER BY 3 DESC LIMIT 500",
        )
        .bind(self.tenant)
        .bind(self.from)
        .bind(self.to)
        .fetch_all(&mut *self.tx)
        .await?;
        let mut names: BTreeMap<String, (i64, BTreeSet<String>)> = BTreeMap::new();
        for (name, origin, n) in rows {
            let e = names.entry(name).or_default();
            e.0 += n;
            e.1.insert(origin);
        }
        let rows: Vec<Value> = names
            .into_iter()
            .map(|(name, (n, origins))| json!({"event_name": name, "count": n, "origins": origins}))
            .collect();
        Ok(json!({"from": self.from, "to": self.to, "events": rows}))
    }
}
