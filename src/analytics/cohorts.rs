//! Which people convert, how many of them, and how fast.

use std::collections::{BTreeMap, HashMap};

use chrono::Duration;
use serde::Serialize;
use serde_json::{json, Value};

use super::members::{dimensions, label, Dimension, Start, Wanted};
use super::stats::{percentile, Curve};
use super::{add_money, Money, Report};
use crate::{Error, Result};

const DAY: f64 = 86_400.0;

/// Seconds from the start to the first conversion, over those who converted.
#[derive(Debug, Serialize)]
pub struct Speed {
    pub average_seconds: f64,
    pub median_seconds: f64,
    pub p75_seconds: f64,
    pub p90_seconds: f64,
}

#[derive(Debug, Serialize)]
pub struct Cohort {
    pub group: BTreeMap<String, String>,
    pub members: u64,
    pub converted: u64,
    /// Converted so far, out of all members.
    pub conversion_rate: f64,
    /// Members who have not converted but still have time to.
    pub still_open: u64,
    /// The rate to expect once everyone's time is up.
    pub expected_rate: f64,
    pub conversions: u64,
    pub revenue: Money,
    pub revenue_per_member: Money,
    pub time_to_convert: Option<Speed>,
    /// Share of all members who converted within this time.
    pub converted_within: BTreeMap<&'static str, f64>,
}

/// Adds people up without keeping them.
pub struct Tally {
    members: u64,
    still_open: u64,
    conversions: u64,
    revenue: Money,
    times: Vec<f64>,
    pub curve: Curve,
}

impl Tally {
    fn new(window_days: i64) -> Self {
        Tally {
            members: 0,
            still_open: 0,
            conversions: 0,
            revenue: Money::new(),
            times: vec![],
            curve: Curve::new(window_days),
        }
    }

    pub(super) fn finish(&mut self, group: BTreeMap<String, String>, window_days: i64) -> Cohort {
        self.times.sort_by(f64::total_cmp);
        let t = &self.times;
        let n = self.members.max(1) as f64;
        let within = [("24h", 1), ("7d", 7), ("30d", 30)];
        Cohort {
            group,
            members: self.members,
            converted: t.len() as u64,
            conversion_rate: t.len() as f64 / n,
            still_open: self.still_open,
            expected_rate: self.curve.points().last().map_or(0.0, |p| p.share),
            conversions: self.conversions,
            revenue: self.revenue.clone(),
            revenue_per_member: self.revenue.iter().map(|(c, v)| (c.clone(), v / n)).collect(),
            time_to_convert: (!t.is_empty()).then(|| Speed {
                average_seconds: t.iter().sum::<f64>() / t.len() as f64,
                median_seconds: percentile(t, 0.5),
                p75_seconds: percentile(t, 0.75),
                p90_seconds: percentile(t, 0.9),
            }),
            converted_within: within
                .into_iter()
                .filter(|(_, d)| *d <= window_days)
                .map(|(name, d)| (name, t.partition_point(|s| *s <= d as f64 * DAY) as f64 / n))
                .collect(),
        }
    }
}

impl Report<'_> {
    /// One tally per group, and one over each person once.
    pub async fn tallies(
        &mut self,
        start: &Start,
        by: &[(String, Dimension)],
        window_days: i64,
    ) -> Result<(HashMap<Vec<String>, Tally>, Tally)> {
        let goal = self.goal().await?;
        let (now, window) = (self.now, Duration::days(window_days));
        let mut groups: HashMap<Vec<String>, Tally> = HashMap::new();
        let mut all = Tally::new(window_days);
        // Grouped by journey, a person can come up more than once.
        let repeats = by
            .iter()
            .any(|b| matches!(b.1, Dimension::Journey | Dimension::Version));
        let mut seen = std::collections::HashSet::new();
        let wanted = Wanted {
            start,
            goal: Some(&goal),
            window_days,
            by,
        };
        self.members(wanted, |m| {
            let first = !repeats || seen.insert(m.person);
            let took = m.converted_at.map(|c| (c - m.at).num_milliseconds() as f64 / 1000.0);
            let watched = (now - m.at).min(window).num_milliseconds().max(0) as f64 / 1000.0;
            let group = groups.entry(m.group).or_insert_with(|| Tally::new(window_days));
            for t in [Some(group), first.then_some(&mut all)].into_iter().flatten() {
                t.members += 1;
                t.conversions += m.conversions as u64;
                t.still_open += u64::from(took.is_none() && now < m.at + window);
                add_money(&mut t.revenue, &m.revenue, 1.0);
                t.curve.add(took, watched);
                t.times.extend(took);
            }
        })
        .await?;
        Ok((groups, all))
    }

    fn cohort_start(&self) -> Result<Start> {
        Start::parse(self.p.start.as_deref().unwrap_or("first_touch"))
    }

    pub async fn cohorts(&mut self) -> Result<Value> {
        let (start, by) = (self.cohort_start()?, dimensions(self.p.by.as_deref())?);
        let window = self.window_days()?;
        let (groups, mut all) = self.tallies(&start, &by, window).await?;
        let total = groups.len();
        let mut rows: Vec<Cohort> = groups
            .into_iter()
            .map(|(g, mut t)| t.finish(label(&by, &g), window))
            .collect();
        sort(&mut rows, self.p.by.as_deref());
        rows.truncate(self.p.limit.unwrap_or(100));
        Ok(json!({
            "from": self.from, "to": self.to, "window_days": window,
            "overall": all.finish(BTreeMap::new(), window),
            "groups": if by.is_empty() { vec![] } else { rows },
            "groups_total": if by.is_empty() { 0 } else { total },
        }))
    }

    /// How the share of converted people grows with time since the start.
    pub async fn velocity(&mut self) -> Result<Value> {
        let (start, by) = (self.cohort_start()?, dimensions(self.p.by.as_deref())?);
        let window = self.window_days()?;
        let (groups, all) = self.tallies(&start, &by, window).await?;
        let mut rows: Vec<_> = groups.into_iter().collect();
        rows.sort_by(|a, b| b.1.members.cmp(&a.1.members).then(a.0.cmp(&b.0)));
        rows.truncate(self.p.limit.unwrap_or(20));
        if matches!(by.first(), Some((_, Dimension::Period(_)))) {
            rows.sort_by(|a, b| a.0.cmp(&b.0));
        }
        let curves: Vec<Value> = rows
            .into_iter()
            .filter(|_| !by.is_empty())
            .map(|(g, t)| json!({"group": label(&by, &g), "members": t.members, "curve": t.curve.points()}))
            .collect();
        Ok(json!({
            "from": self.from, "to": self.to, "window_days": window,
            "overall": {"members": all.members, "curve": all.curve.points()}, "groups": curves,
        }))
    }

    /// Of the people who started in a week, how many came back in the weeks
    /// after. Weeks count from each person's own start.
    pub async fn retention(&mut self) -> Result<Value> {
        let start = self.cohort_start()?;
        let event = self
            .p
            .event
            .clone()
            .ok_or_else(|| Error::Invalid("name the returning 'event', or * for any".into()))?;
        let weeks = (self.p.window_days.unwrap_or(56) / 7).clamp(1, 52) as usize;
        let by = dimensions(Some("week"))?;
        let mut people: HashMap<String, (String, chrono::DateTime<chrono::Utc>)> = HashMap::new();
        let wanted = Wanted {
            start: &start,
            goal: None,
            window_days: 1,
            by: &by,
        };
        self.members(wanted, |m| {
            people.insert(m.person, (m.group[0].clone(), m.at));
        })
        .await?;
        let mut size: BTreeMap<String, Vec<u64>> = BTreeMap::new();
        for (week, at) in people.values() {
            // Only people whose week has fully passed can be judged on it.
            let passed = ((self.now - *at).num_days() / 7).clamp(0, weeks as i64) as usize;
            let row = size.entry(week.clone()).or_insert_with(|| vec![0; weeks + 1]);
            row[0] += 1;
            (1..=passed).for_each(|w| row[w] += 1);
        }
        let mut back: HashMap<(String, usize), u64> = HashMap::new();
        {
            use futures::TryStreamExt;
            // Which 7-day weeks each person was active in, worked out here
            // because the start differs per person.
            let mut rows = sqlx::query_as::<_, (String, Vec<chrono::DateTime<chrono::Utc>>)>(
                "SELECT person, array_agg(DISTINCT occurred_at) FROM analytics WHERE tenant_id=$1
                 AND origin <> 'pyoutreach' AND ($2='*' OR event_name=$2) AND occurred_at >= $3 AND occurred_at < $4 GROUP BY person",
            )
            .bind(self.tenant)
            .bind(&event)
            .bind(self.from)
            .bind(self.to + Duration::days(7 * (weeks as i64 + 1)))
            .fetch(&mut *self.tx);
            while let Some((person, times)) = rows.try_next().await? {
                let Some((week, at)) = people.get(&person) else {
                    continue;
                };
                let passed = (self.now - *at).num_days() / 7;
                let active: std::collections::BTreeSet<i64> = times
                    .iter()
                    .map(|t| (*t - *at).num_days() / 7)
                    .filter(|w| (1..=passed.min(weeks as i64)).contains(w))
                    .collect();
                for w in active {
                    *back.entry((week.clone(), w as usize)).or_default() += 1;
                }
            }
        }
        let rows: Vec<Value> = size
            .iter()
            .map(|(week, n)| {
                let kept: Vec<Value> = (1..=weeks)
                    .filter(|w| n[*w] > 0)
                    .map(|w| {
                        let returned = back.get(&(week.clone(), w)).copied().unwrap_or(0);
                        json!({"week": w, "members": n[w], "returned": returned, "rate": returned as f64 / n[w] as f64})
                    })
                    .collect();
                json!({"cohort": week, "members": n[0], "weeks": kept})
            })
            .collect();
        Ok(json!({"from": self.from, "to": self.to, "event": event, "cohorts": rows}))
    }
}

/// Over time when that is the first cut, otherwise the largest first.
fn sort(rows: &mut [Cohort], by: Option<&str>) {
    let period =
        ["day", "week", "month"].contains(&by.unwrap_or_default().split(',').next().unwrap_or_default().trim());
    if period {
        rows.sort_by(|a, b| a.group.cmp(&b.group));
    } else {
        rows.sort_by(|a, b| b.members.cmp(&a.members).then(a.group.cmp(&b.group)));
    }
}
