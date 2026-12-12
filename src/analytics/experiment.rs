//! Which variant of a studio email does best. Each customer always gets the
//! same variant, so the variants are groups chosen at random.

use std::collections::BTreeMap;

use chrono::Duration;
use serde_json::{json, Value};

use super::{push_conversions, stats, Money, Query, Report};
use crate::studio::design::{Design, Metric};
use crate::{Error, Result};

#[derive(Default)]
struct Arm {
    people: u64,
    sent: u64,
    delivered: u64,
    opened: u64,
    clicked: u64,
    unsubscribed: u64,
    complained: u64,
    converted: u64,
    still_open: u64,
    revenue: Money,
}

impl Arm {
    fn hits(&self, m: Metric) -> u64 {
        match m {
            Metric::Opened => self.opened,
            Metric::Clicked => self.clicked,
            Metric::Converted => self.converted,
        }
    }
}

impl Report<'_> {
    pub async fn experiment(&mut self) -> Result<Value> {
        let key = self
            .p
            .template
            .clone()
            .ok_or_else(|| Error::Invalid("name the email as 'template'".into()))?;
        let found: Option<(i32, Value)> = sqlx::query_as(
            "SELECT version, studio->'design' FROM templates WHERE tenant_id=$1 AND key=$2 AND studio IS NOT NULL
               AND ($3::int IS NULL OR version=$3) ORDER BY version DESC LIMIT 1",
        )
        .bind(self.tenant)
        .bind(&key)
        .bind(self.p.version)
        .fetch_optional(&mut *self.tx)
        .await?;
        let (version, design) = found.ok_or(Error::NotFound("studio email"))?;
        let design: Design = serde_json::from_value(design).map_err(|e| Error::Invalid(e.to_string()))?;
        let e = design
            .experiment
            .ok_or_else(|| Error::Invalid(format!("version {version} of '{key}' tests no variants")))?;
        let window = self.window_days()?;
        let goal = match (self.p.goal.is_some(), e.metric) {
            (false, Metric::Converted) => {
                return Err(Error::Invalid(
                    "this experiment is decided by conversions: name a 'goal'".into(),
                ))
            }
            (false, _) => None,
            (true, _) => Some(self.goal().await?),
        };

        let mut q = Query::new("WITH ");
        if let Some(g) = &goal {
            push_conversions(&mut q, self.tenant, g);
            q.push(", ");
        }
        q.push("sent AS MATERIALIZED (SELECT message_id, person, occurred_at AS at, properties->>'variant' AS variant FROM analytics
                WHERE tenant_id=").push_bind(self.tenant);
        q.push(" AND origin='pyoutreach' AND event_name='message.sent' AND properties->>'template'=")
            .push_bind(key.clone());
        q.push(" AND (properties->>'template_version')::int=")
            .push_bind(version);
        q.push(" AND occurred_at >= ")
            .push_bind(self.from)
            .push(" AND occurred_at < ")
            .push_bind(self.to);
        q.push("), seen AS (SELECT message_id, array_agg(DISTINCT substr(event_name, 9)) AS verbs FROM analytics WHERE tenant_id=")
            .push_bind(self.tenant);
        q.push(" AND origin='pyoutreach' AND event_name IN ('message.delivered','message.opened','message.clicked','message.unsubscribed','message.complained')
                AND message_id IN (SELECT message_id FROM sent) GROUP BY 1),
              firsts AS (SELECT DISTINCT ON (person) person, variant, at FROM sent ORDER BY person, at)
              SELECT s.variant, s.person, count(*)::int8,
                count(*) FILTER (WHERE 'delivered' = ANY(v.verbs))::int8, count(*) FILTER (WHERE 'opened' = ANY(v.verbs))::int8,
                count(*) FILTER (WHERE 'clicked' = ANY(v.verbs))::int8, count(*) FILTER (WHERE 'unsubscribed' = ANY(v.verbs))::int8,
                count(*) FILTER (WHERE 'complained' = ANY(v.verbs))::int8, min(f.at) ");
        match &goal {
            None => q.push(", NULL::jsonb FROM sent s"),
            Some(_) => q.push(
                ", (SELECT jsonb_build_object('n', count(*), 'money', jsonb_object_agg(COALESCE(currency, 'unknown'), r))
                    FROM (SELECT c.currency, sum(c.revenue) r FROM conv c WHERE c.person=s.person AND c.at >= min(f.at)
                      AND c.at < min(f.at) + make_interval(days => ",
            ),
        };
        if goal.is_some() {
            q.push_bind(window as i32).push(")) GROUP BY 1) x) FROM sent s");
        }
        q.push(
            " LEFT JOIN seen v ON v.message_id=s.message_id JOIN firsts f ON f.person=s.person
                -- Someone who got two variants, across versions or by a change of weights, counts for the first.
                WHERE s.variant = f.variant GROUP BY 1, 2",
        );
        type Row = (
            Option<String>,
            String,
            i64,
            i64,
            i64,
            i64,
            i64,
            i64,
            chrono::DateTime<chrono::Utc>,
            Option<Value>,
        );
        let rows: Vec<Row> = q.build_query_as().fetch_all(&mut *self.tx).await?;

        let mut arms: BTreeMap<String, Arm> = BTreeMap::new();
        for (variant, _, sent, delivered, opened, clicked, unsub, complained, first, conv) in rows {
            let a = arms.entry(variant.unwrap_or_else(|| "A".into())).or_default();
            let any = |n: i64| u64::from(n > 0);
            a.people += 1;
            a.sent += sent as u64;
            a.delivered += any(delivered);
            a.opened += any(opened);
            a.clicked += any(clicked);
            a.unsubscribed += any(unsub);
            a.complained += any(complained);
            let converted = conv.as_ref().and_then(|c| c["n"].as_i64()).unwrap_or(0) > 0;
            a.converted += u64::from(converted);
            a.still_open += u64::from(!converted && self.now < first + Duration::days(window));
            for (currency, r) in conv.iter().flat_map(|c| c["money"].as_object()).flatten() {
                *a.revenue.entry(currency.clone()).or_default() += r.as_f64().unwrap_or(0.0);
            }
        }
        let names: Vec<String> = std::iter::once("A".to_string())
            .chain(e.variants.iter().map(|v| v.name.clone()))
            .collect();
        let base = arms.remove("A").unwrap_or_default();
        let rate = |x: u64, n: u64| x as f64 / n.max(1) as f64;
        // Several comparisons at once: each must clear a higher bar.
        let alpha = (1.0 - e.confidence) / (names.len() - 1).max(1) as f64;
        let enough = |a: &Arm| a.people >= e.min_people as u64;
        let show = |name: &str, a: &Arm, vs: Option<&Arm>| {
            let mut v = json!({"variant": name, "people": a.people, "messages": a.sent,
                "delivery_rate": rate(a.delivered, a.people), "open_rate": rate(a.opened, a.people),
                "click_rate": rate(a.clicked, a.people), "unsubscribe_rate": rate(a.unsubscribed, a.people),
                "complaint_rate": rate(a.complained, a.people), "conversion_rate": goal.as_ref().map(|_| rate(a.converted, a.people)),
                "still_open": a.still_open, "revenue": a.revenue,
                "revenue_per_recipient": a.revenue.iter().map(|(c, r)| (c.clone(), r / a.people.max(1) as f64)).collect::<Money>()});
            if let Some(b) = vs {
                v["compared_with_a"] = json!(stats::lift((a.hits(e.metric), a.people), (b.hits(e.metric), b.people)));
            }
            v
        };
        let mut shown = vec![show("A", &base, None)];
        let mut winner = None;
        let mut why = if enough(&base) {
            None
        } else {
            Some(format!("A has {} of the {} people needed", base.people, e.min_people))
        };
        let mut best = rate(base.hits(e.metric), base.people);
        let mut beaten_a = false;
        for name in names.iter().skip(1) {
            let a = arms.remove(name).unwrap_or_default();
            if why.is_none() && !enough(&a) {
                why = Some(format!("{name} has {} of the {} people needed", a.people, e.min_people));
            }
            let l = stats::lift((a.hits(e.metric), a.people), (base.hits(e.metric), base.people));
            if let Some(l) = l.filter(|l| l.p_value < alpha) {
                if l.rate_difference > 0.0 && rate(a.hits(e.metric), a.people) > best {
                    (winner, best) = (Some(name.clone()), rate(a.hits(e.metric), a.people));
                }
                beaten_a |= l.rate_difference < 0.0;
            }
            shown.push(show(name, &a, Some(&base)));
        }
        // A wins only by beating every other variant.
        if winner.is_none() && beaten_a && names.len() == 2 {
            winner = Some("A".into());
        }
        let (winner, reason) = match (why, winner) {
            (Some(w), _) => (None, w),
            (None, Some(w)) => (
                Some(w),
                format!(
                    "better {} rate at {:.0}% confidence",
                    metric(e.metric),
                    e.confidence * 100.0
                ),
            ),
            (None, None) => (None, "no variant is clearly better yet".into()),
        };
        let mut out = json!({"template": key, "version": version, "metric": metric(e.metric), "confidence": e.confidence,
            "min_people": e.min_people, "window_days": window, "from": self.from, "to": self.to,
            "variants": shown, "winner": winner, "reason": reason, "mode": e.mode});
        if e.mode == crate::studio::design::Mode::Adaptive {
            let s = crate::variants::shares(&mut self.tx, self.tenant, &key, &e, self.now).await?;
            out["adaptive"] = crate::variants::report(&s);
            out["note"] = json!("People are shifted towards the variant doing best, so the groups are not equal random samples: read the confidence intervals as a guide.");
        }
        Ok(out)
    }
}

fn metric(m: Metric) -> &'static str {
    match m {
        Metric::Opened => "open",
        Metric::Clicked => "click",
        Metric::Converted => "conversion",
    }
}
