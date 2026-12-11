//! Did it cause anything? Compares people chosen at random: those a journey
//! held out, or the branches of a split.

use std::collections::{BTreeMap, HashMap};

use chrono::{DateTime, Duration, Utc};
use serde_json::{json, Value};

use super::{push_conversions, stats, Money, Query, Report};
use crate::graph::NodeKind;
use crate::{Error, Result};

const HELD_OUT: &str = "held_out";
const TREATED: &str = "journey";

#[derive(Default)]
struct Arm {
    customers: u64,
    converted: u64,
    still_open: u64,
    revenue: Money,
}

impl Report<'_> {
    /// Without `split`, the journey against its holdout. With it, the
    /// branches of that split, the first being the baseline.
    pub async fn lift(&mut self) -> Result<Value> {
        let (id, name, version, graph) = self.journey().await?;
        let goal = self.goal().await?;
        let window = self.window_days()?;
        let baseline = match self.p.split.as_deref() {
            None if graph.holdout_percent.is_none() => {
                return Err(Error::Invalid(format!(
                    "version {version} of this journey has no holdout; set holdout_percent, or name a 'split' step"
                )))
            }
            None => HELD_OUT.to_string(),
            Some(step) => match graph.node(step).map(|n| &n.kind) {
                Some(NodeKind::Split { branches }) => branches[0].next.clone(),
                _ => {
                    return Err(Error::Invalid(format!(
                        "'{step}' is not a split step of version {version}"
                    )))
                }
            },
        };

        let mut q = Query::new("WITH ");
        push_conversions(&mut q, self.tenant, &goal);
        q.push(", arm AS MATERIALIZED (SELECT DISTINCT ON (person) person, occurred_at AS at, ");
        match &self.p.split {
            None => q.push(format!(
                "CASE event_name WHEN 'journey.held_out' THEN '{HELD_OUT}' ELSE '{TREATED}' END AS arm
                 FROM analytics WHERE event_name IN ('journey.entered','journey.held_out')"
            )),
            Some(step) => q
                .push("properties->>'next' AS arm FROM analytics WHERE event_name='journey.step_finished' AND journey_step_id=")
                .push_bind(step.clone()),
        };
        q.push(" AND origin='pyoutreach' AND tenant_id=").push_bind(self.tenant);
        q.push(" AND journey_id=")
            .push_bind(id)
            .push(" AND journey_version=")
            .push_bind(version);
        // Anyone who was in an earlier version is already affected by it.
        q.push(" ORDER BY person, occurred_at, event_id), fresh AS (SELECT * FROM arm WHERE at >= ")
            .push_bind(self.from);
        q.push(" AND at < ").push_bind(self.to);
        q.push(" AND NOT EXISTS (SELECT 1 FROM analytics e WHERE e.person=arm.person AND e.origin='pyoutreach' AND e.event_name='journey.entered'
                AND e.journey_version <> ").push_bind(version).push(" AND e.occurred_at < arm.at AND e.journey_id=").push_bind(id);
        q.push(" AND e.tenant_id=").push_bind(self.tenant).push("))");
        q.push(" SELECT f.person, f.arm, f.at, c.currency, count(c.uid), sum(c.revenue)::float8 FROM fresh f LEFT JOIN conv c
                ON c.person=f.person AND c.at >= f.at AND c.at < f.at + make_interval(days => ").push_bind(window as i32);
        q.push(") GROUP BY 1,2,3,4 ORDER BY 1");
        type Row = (String, String, DateTime<Utc>, Option<String>, i64, Option<f64>);
        let rows: Vec<Row> = q.build_query_as().fetch_all(&mut *self.tx).await?;

        let mut arms: HashMap<String, Arm> = HashMap::new();
        let mut last = String::new();
        for (person, arm, at, currency, n, revenue) in rows {
            let a = arms.entry(arm).or_default();
            // One row per currency; the person counts once.
            if person != last {
                a.customers += 1;
                a.converted += u64::from(n > 0);
                a.still_open += u64::from(n == 0 && self.now < at + Duration::days(window));
                last = person;
            }
            if let (Some(c), Some(r)) = (currency, revenue) {
                *a.revenue.entry(c).or_default() += r;
            }
        }
        let base = arms.remove(&baseline).unwrap_or_default();
        let each = |a: &Arm| -> Money {
            let n = a.customers.max(1) as f64;
            a.revenue.iter().map(|(c, v)| (c.clone(), v / n)).collect()
        };
        let show = |name: &str, a: &Arm| {
            json!({"arm": name, "customers": a.customers, "converted": a.converted, "still_open": a.still_open,
                "conversion_rate": a.converted as f64 / a.customers.max(1) as f64,
                "revenue": a.revenue, "revenue_per_customer": each(a)})
        };
        let base_each = each(&base);
        let mut named: Vec<_> = arms.into_iter().collect();
        named.sort_by(|a, b| a.0.cmp(&b.0));
        let compared: Vec<Value> = named
            .iter()
            .map(|(name, a)| {
                let mut v = show(name, a);
                let l = stats::lift((a.converted, a.customers), (base.converted, base.customers));
                if let Some(l) = l {
                    v["incremental_conversions"] = json!(l.rate_difference * a.customers as f64);
                    let mut extra: BTreeMap<String, f64> = each(a);
                    base_each
                        .iter()
                        .for_each(|(c, b)| *extra.entry(c.clone()).or_default() -= b);
                    extra.values_mut().for_each(|x| *x *= a.customers as f64);
                    v["incremental_revenue"] = json!(extra);
                    v["lift"] = json!(l);
                }
                v
            })
            .collect();
        Ok(json!({
            "journey_id": id, "journey": name, "version": version, "from": self.from, "to": self.to, "window_days": window,
            "holdout_percent": graph.holdout_percent, "split": self.p.split,
            "baseline": show(&baseline, &base), "compared": compared,
        }))
    }
}
