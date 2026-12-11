//! How credit for conversions is shared between the touches before them, and
//! which routes people took.
//!
//! Credit is bookkeeping, not proof: every model here gives credit to a
//! message that a person would have bought without. `lift` measures that.

use std::collections::{BTreeMap, HashMap};

use chrono::{DateTime, Utc};
use futures::TryStreamExt;
use serde::Serialize;
use serde_json::{json, Value};
use sqlx::Row;

use super::stats::Model;
use super::{add_money, days, push_conversions, Money, Query, Report, VISIT};
use crate::{Error, Result};

/// The same touch again within this time is one touch: several page views of
/// one visit, or an opened and then clicked message.
const SAME_TOUCH_SECONDS: i64 = 30 * 60;

fn dimension(name: &str) -> Result<&'static str> {
    Ok(match name {
        "source" => "COALESCE(a.source, 'unknown')",
        "medium" => "COALESCE(a.medium, a.channel, 'unknown')",
        "campaign" => "COALESCE(a.campaign_id, 'none')",
        "channel" => "COALESCE(a.channel, a.medium, 'unknown')",
        "journey" => "COALESCE((SELECT name FROM journeys j WHERE j.id=a.journey_id), 'none')",
        "version" => "COALESCE(a.journey_version::text, 'none')",
        "step" => "COALESCE(a.journey_step_id, 'none')",
        // One readable name per touch, for paths.
        "touchpoint" => {
            "CASE WHEN a.journey_id IS NULL THEN concat_ws(' / ', a.source, a.medium, a.campaign_id)
                  ELSE concat_ws(' / ', (SELECT name FROM journeys j WHERE j.id=a.journey_id), a.channel) END"
        }
        _ => {
            return Err(Error::Invalid(format!(
            "unknown dimension '{name}': use source, medium, campaign, channel, journey, version, step or touchpoint"
        )))
        }
    })
}

struct Touch {
    at: DateTime<Utc>,
    label: Vec<String>,
}
struct Conversion {
    at: DateTime<Utc>,
    revenue: Money,
}

#[derive(Debug, Default, Serialize)]
struct Credit {
    conversions: f64,
    revenue: Money,
}

#[derive(Debug, Default)]
struct Line {
    touches: u64,
    /// Conversions with at least one of these touches before them.
    involved: u64,
    credit: BTreeMap<&'static str, Credit>,
}

impl Report<'_> {
    /// Calls `each` for every conversion in the period with the touches
    /// before it, oldest first.
    async fn journeys_to_conversion(
        &mut self,
        by: &[&str],
        mut each: impl FnMut(Conversion, Vec<Touch>),
    ) -> Result<i64> {
        let goal = self.goal().await?;
        let lookback = days("lookback_days", self.p.lookback_days, 30)?;
        let messages = match self.p.touch.as_deref().unwrap_or("engaged") {
            "visit" => "false",
            "engaged" => "a.event_name IN ('message.clicked','message.replied')",
            "seen" => "a.event_name IN ('message.clicked','message.replied','message.opened','message.displayed')",
            "sent" => {
                "a.event_name IN ('message.clicked','message.replied','message.opened','message.displayed','message.sent')"
            }
            other => {
                return Err(Error::Invalid(format!(
                    "unknown touch '{other}': use visit, engaged, seen or sent"
                )))
            }
        };
        let labels: Vec<&str> = by.iter().map(|d| dimension(d)).collect::<Result<_>>()?;
        let journeys = self.journey_ids()?;

        let mut q = Query::new("WITH ");
        push_conversions(&mut q, self.tenant, &goal);
        q.push(format!(
            ", touch AS MATERIALIZED (SELECT a.person, a.occurred_at AS at, a.event_id, ARRAY[{}]::text[] AS label
            FROM analytics a WHERE ({} OR (a.origin='pyoutreach' AND {messages})) AND a.tenant_id=",
            labels.join(", "),
            VISIT
        ));
        q.push_bind(self.tenant);
        q.push(" AND a.occurred_at < ").push_bind(self.to);
        q.push(" AND a.occurred_at >= ")
            .push_bind(self.from - chrono::Duration::days(lookback));
        if !journeys.is_empty() {
            q.push(" AND a.journey_id = ANY(").push_bind(journeys).push(")");
        }
        q.push(
            ") SELECT c.uid, c.at, c.revenue, c.currency, t.at AS touched_at, t.label FROM conv c
            LEFT JOIN touch t ON t.person=c.person AND t.at <= c.at AND t.at > c.at - make_interval(days => ",
        );
        q.push_bind(lookback as i32)
            .push(") WHERE c.at >= ")
            .push_bind(self.from);
        q.push(" AND c.at < ")
            .push_bind(self.to)
            .push(" ORDER BY c.uid, t.at, t.event_id");

        let mut rows = q.build().fetch(&mut *self.tx);
        let mut open: Option<(String, Conversion, Vec<Touch>)> = None;
        while let Some(r) = rows.try_next().await? {
            let uid: String = r.try_get("uid")?;
            if open.as_ref().is_none_or(|o| o.0 != uid) {
                if let Some((_, c, t)) = open.take() {
                    each(c, t);
                }
                let (amount, currency): (Option<f64>, String) = (r.try_get("revenue")?, r.try_get("currency")?);
                let revenue = amount.map(|a| Money::from([(currency, a)])).unwrap_or_default();
                open = Some((
                    uid,
                    Conversion {
                        at: r.try_get("at")?,
                        revenue,
                    },
                    vec![],
                ));
            }
            let at: Option<DateTime<Utc>> = r.try_get("touched_at")?;
            if let (Some(at), Some((_, _, touches))) = (at, open.as_mut()) {
                let label: Vec<String> = r.try_get("label")?;
                match touches.last_mut() {
                    Some(l) if l.label == label && (at - l.at).num_seconds() < SAME_TOUCH_SECONDS => l.at = at,
                    _ => touches.push(Touch { at, label }),
                }
            }
        }
        if let Some((_, c, t)) = open.take() {
            each(c, t);
        }
        Ok(lookback)
    }

    /// Every model side by side: where they disagree is the interesting part.
    pub async fn attribution(&mut self) -> Result<Value> {
        let by = self.p.by.clone().unwrap_or_else(|| "source".into());
        let by: Vec<&str> = by.split(',').map(str::trim).collect();
        let half_life_days = self.p.half_life_days.unwrap_or(7.0);
        if !(0.01..=366.0).contains(&half_life_days) {
            return Err(Error::Invalid("half_life_days must be 0.01 to 366".into()));
        }
        let mut models = vec![
            ("first_touch", Model::First),
            ("last_touch", Model::Last),
            ("linear", Model::Linear),
            ("time_decay", Model::TimeDecay { half_life_days }),
            ("position_based", Model::Position([0.4, 0.2, 0.4])),
        ];
        if let Some(w) = &self.p.weights {
            let given: Vec<f64> = w.split(',').filter_map(|s| s.trim().parse().ok()).collect();
            match given[..] {
                [a, b, c] if [a, b, c].iter().all(|x| (0.0..=1e6).contains(x)) && b > 0.0 => {
                    models.push(("custom", Model::Position([a, b, c])))
                }
                _ => {
                    return Err(Error::Invalid(
                        "weights must be three numbers for the first, middle and last touch, with the middle above 0"
                            .into(),
                    ))
                }
            }
        }
        let mut lines: HashMap<Vec<String>, Line> = HashMap::new();
        let (mut total, mut attributed) = (Credit::default(), Credit::default());
        let lookback = self
            .journeys_to_conversion(&by, |c, touches| {
                total.conversions += 1.0;
                add_money(&mut total.revenue, &c.revenue, 1.0);
                if touches.is_empty() {
                    return;
                }
                attributed.conversions += 1.0;
                add_money(&mut attributed.revenue, &c.revenue, 1.0);
                let ages: Vec<f64> = touches
                    .iter()
                    .map(|t| (c.at - t.at).num_seconds() as f64 / 86_400.0)
                    .collect();
                let mut counted = std::collections::HashSet::new();
                for t in &touches {
                    let line = lines.entry(t.label.clone()).or_default();
                    line.touches += 1;
                    line.involved += u64::from(counted.insert(&t.label));
                }
                for (name, model) in &models {
                    for (t, share) in touches.iter().zip(model.shares(&ages)) {
                        let credit = lines
                            .get_mut(&t.label)
                            .expect("added above")
                            .credit
                            .entry(name)
                            .or_default();
                        credit.conversions += share;
                        add_money(&mut credit.revenue, &c.revenue, share);
                    }
                }
            })
            .await?;
        let mut rows: Vec<_> = lines.into_iter().collect();
        rows.sort_by(|a, b| b.1.involved.cmp(&a.1.involved).then(a.0.cmp(&b.0)));
        let groups: Vec<Value> = rows
            .into_iter()
            .take(self.p.limit.unwrap_or(100))
            .map(|(label, l)| {
                let group: BTreeMap<&str, String> = by.iter().copied().zip(label).collect();
                json!({"group": group, "touches": l.touches, "conversions_involved": l.involved, "models": l.credit})
            })
            .collect();
        Ok(json!({
            "from": self.from, "to": self.to, "lookback_days": lookback,
            "touch": self.p.touch.as_deref().unwrap_or("engaged"),
            "total": total, "attributed": attributed, "groups": groups,
            "note": "Models divide credit between touches. They do not show that a touch caused a conversion: see /v1/analytics/lift.",
        }))
    }

    /// The most common routes to a conversion.
    pub async fn paths(&mut self) -> Result<Value> {
        let by = self.p.by.clone().unwrap_or_else(|| "touchpoint".into());
        let by: Vec<&str> = by.split(',').map(str::trim).collect();
        let mut paths: HashMap<Vec<String>, (u64, Money, f64)> = HashMap::new();
        let (mut conversions, mut direct) = (0u64, 0u64);
        self.journeys_to_conversion(&by, |c, touches| {
            conversions += 1;
            let Some(first) = touches.first().map(|t| t.at) else {
                direct += 1;
                return;
            };
            let mut steps: Vec<String> = touches.into_iter().map(|t| t.label.join(" / ")).collect();
            steps.dedup();
            // A very long route says little beyond its end.
            let skip = steps.len().saturating_sub(10);
            let path = paths.entry(steps.split_off(skip)).or_default();
            path.0 += 1;
            add_money(&mut path.1, &c.revenue, 1.0);
            path.2 += (c.at - first).num_seconds() as f64;
        })
        .await?;
        let distinct = paths.len();
        let mut rows: Vec<_> = paths.into_iter().collect();
        rows.sort_by(|a, b| b.1 .0.cmp(&a.1 .0).then(a.0.cmp(&b.0)));
        let rows: Vec<Value> = rows
            .into_iter()
            .take(self.p.limit.unwrap_or(50))
            .map(|(path, (n, revenue, seconds))| {
                json!({"path": path, "conversions": n, "revenue": revenue, "average_seconds": seconds / n as f64})
            })
            .collect();
        Ok(json!({
            "from": self.from, "to": self.to, "conversions": conversions, "without_touches": direct,
            "paths": rows, "paths_total": distinct,
        }))
    }
}
