//! The intelligent variant picker: adaptive experiments.
//!
//! A fixed experiment splits people by its weights for as long as it runs.
//! An adaptive one starts the same way, then sends more people to the
//! variant most likely to be best, by Thompson sampling: each variant's rate
//! of opens or clicks is a Beta distribution over what was seen, and each
//! variant's share is the chance that it is the best one. `explore_percent`
//! of people are still spread evenly, so a variant that started badly can
//! recover, and nobody ever gets nothing.
//!
//! * Each customer keeps the variant they were first given
//!   (`variant_assignments`), so nobody sees two versions of one email.
//! * Only messages sent at least `MATURE_HOURS` ago count, so a variant just
//!   given more people does not look worse for not having been read yet.
//! * Opens and clicks within two minutes of sending are mail scanners and
//!   are left out.
//! * Until every variant has `WARM_UP` people counted, the weights hold.
//!
//! Shifting people this way means the experiment report's comparison is no
//! longer between equal random groups; its rates are still right, but take
//! its confidence intervals as a guide. It is the price of losing fewer
//! people to the worse variant.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration as Elapsed, Instant};

use chrono::{DateTime, Duration, Utc};
use serde::Serialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use crate::studio::design::{Experiment, Metric, Mode};
use crate::templates::Template;
use crate::Result;

pub const MATURE_HOURS: i64 = 12;
pub const WARM_UP: u64 = 30;
const DRAWS: usize = 4000;
const SHARES_TTL: Elapsed = Elapsed::from_secs(300);

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Arm {
    pub variant: String,
    /// People counted: sent at least `MATURE_HOURS` ago.
    pub people: u64,
    /// Of them, who opened or clicked, as the experiment measures.
    pub hits: u64,
    pub rate: f64,
    /// The chance that this is the best variant.
    pub chance_best: f64,
    /// The share of new people it gets now.
    pub share: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Shares {
    /// `warming_up` until every variant has enough people, then `adaptive`.
    pub phase: &'static str,
    pub arms: Vec<Arm>,
}

/// The experiment in a published studio email, if it is adaptive.
pub fn adaptive(template: &Template) -> Option<Experiment> {
    let design = &template.studio.as_ref()?.design;
    let e: Experiment = serde_json::from_value(design.get("experiment")?.clone()).ok()?;
    (e.mode == Mode::Adaptive).then_some(e)
}

/// `A` and then the other variants, with their weights.
fn weights(e: &Experiment) -> Vec<(String, f64)> {
    [("A".to_string(), e.weight as f64)]
        .into_iter()
        .chain(e.variants.iter().map(|v| (v.name.clone(), v.weight as f64)))
        .collect()
}

/// Works out the shares from what each variant got so far.
pub fn decide(e: &Experiment, seen: &HashMap<String, (u64, u64)>, seed: u64) -> Shares {
    let w = weights(e);
    let total: f64 = w.iter().map(|x| x.1).sum::<f64>().max(1.0);
    let counts: Vec<(u64, u64)> = w.iter().map(|(v, _)| seen.get(v).copied().unwrap_or((0, 0))).collect();
    let warm = counts.iter().all(|c| c.0 >= WARM_UP);
    let mut chance = vec![0.0; w.len()];
    if warm {
        let mut rng = Rng(seed | 1);
        for _ in 0..DRAWS {
            let mut best = (0, f64::MIN);
            for (i, (people, hits)) in counts.iter().enumerate() {
                let hits = (*hits).min(*people) as f64;
                let x = rng.beta(1.0 + hits, 1.0 + *people as f64 - hits);
                if x > best.1 {
                    best = (i, x);
                }
            }
            chance[best.0] += 1.0 / DRAWS as f64;
        }
    }
    let explore = e.explore_percent.min(100) as f64 / 100.0;
    let n = w.len() as f64;
    let arms = w
        .iter()
        .zip(&counts)
        .zip(&chance)
        .map(|(((variant, weight), (people, hits)), chance)| Arm {
            variant: variant.clone(),
            people: *people,
            hits: *hits,
            rate: if *people == 0 {
                0.0
            } else {
                *hits as f64 / *people as f64
            },
            chance_best: if warm { *chance } else { 0.0 },
            share: if warm {
                explore / n + (1.0 - explore) * chance
            } else {
                weight / total
            },
        })
        .collect();
    Shares {
        phase: if warm { "adaptive" } else { "warming_up" },
        arms,
    }
}

/// People per variant of one email, and who opened or clicked.
pub async fn seen(
    db: &mut PgConnection,
    tenant: Uuid,
    template: &str,
    metric: Metric,
    now: DateTime<Utc>,
) -> Result<HashMap<String, (u64, u64)>> {
    let events: &[&str] = match metric {
        Metric::Opened => &["message.opened", "message.clicked"],
        _ => &["message.clicked"],
    };
    let rows: Vec<(String, i64, i64)> = sqlx::query_as(
        "SELECT o.variant, count(DISTINCT o.customer_id),
            count(DISTINCT o.customer_id) FILTER (WHERE EXISTS (SELECT 1 FROM analytics a
                WHERE a.tenant_id=o.tenant_id AND a.person=o.customer_id AND a.message_id=o.id AND a.event_name=ANY($3)
                  AND NOT EXISTS (SELECT 1 FROM analytics s WHERE s.tenant_id=a.tenant_id AND s.person=a.person
                      AND s.message_id=a.message_id AND s.event_name='message.sent'
                      AND extract(epoch FROM a.occurred_at - s.occurred_at) < $5)))
         FROM outbox_messages o
         WHERE o.tenant_id=$1 AND o.template=$2 AND o.status='sent' AND o.variant IS NOT NULL
           AND COALESCE(o.finished_at, o.created_at) <= $4
         GROUP BY 1",
    )
    .bind(tenant)
    .bind(template)
    .bind(events)
    .bind(now - Duration::hours(MATURE_HOURS))
    .bind(crate::sendtime::SCANNER_SECONDS as f64)
    .fetch_all(db)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(v, people, hits)| (v, (people as u64, hits as u64)))
        .collect())
}

/// The shares now, as the report shows them.
pub async fn shares(
    db: &mut PgConnection,
    tenant: Uuid,
    key: &str,
    e: &Experiment,
    now: DateTime<Utc>,
) -> Result<Shares> {
    let seen = seen(db, tenant, key, e.metric, now).await?;
    // The same results give the same shares. A HashMap's order is not
    // stable, so sort them first.
    let mut sorted: Vec<_> = seen.iter().collect();
    sorted.sort();
    let mut h = Sha256::new();
    h.update(format!("{tenant}:{key}:{sorted:?}").as_bytes());
    let seed = u64::from_be_bytes(h.finalize()[..8].try_into().expect("8 bytes"));
    Ok(decide(e, &seen, seed))
}

type Key = (Uuid, String);
type Cached = HashMap<Key, (Instant, Shares)>;
static CACHE: Mutex<Option<Cached>> = Mutex::new(None);

/// The variant this customer gets of an adaptive experiment: the one they
/// got before, or a new pick by the current shares, kept from now on.
/// `None` for anything else, which chooses as before.
pub async fn assigned(
    pool: &PgPool,
    tenant: Uuid,
    template: &Template,
    customer: &str,
    now: DateTime<Utc>,
) -> Result<Option<String>> {
    let Some(e) = adaptive(template) else {
        return Ok(None);
    };
    let had: Option<String> = sqlx::query_scalar(
        "SELECT variant FROM variant_assignments WHERE tenant_id=$1 AND template=$2 AND customer_id=$3",
    )
    .bind(tenant)
    .bind(&template.key)
    .bind(customer)
    .fetch_optional(pool)
    .await?;
    let names: Vec<String> = weights(&e).into_iter().map(|w| w.0).collect();
    if let Some(v) = had.filter(|v| names.contains(v)) {
        return Ok(Some(v));
    }
    let key = (tenant, template.key.clone());
    let cached = {
        let g = CACHE.lock().expect("not poisoned");
        g.as_ref()
            .and_then(|m| m.get(&key))
            .filter(|(at, s)| at.elapsed() < SHARES_TTL && s.arms.len() == names.len())
            .map(|(_, s)| s.clone())
    };
    let s = match cached {
        Some(s) => s,
        None => {
            let s = shares(&mut *pool.acquire().await?, tenant, &template.key, &e, now).await?;
            CACHE
                .lock()
                .expect("not poisoned")
                .get_or_insert_with(HashMap::new)
                .insert(key, (Instant::now(), s.clone()));
            s
        }
    };
    let variant = pick(&s, &format!("adaptive:{}:{customer}", template.key));
    let kept: String = sqlx::query_scalar(
        "INSERT INTO variant_assignments (tenant_id, template, customer_id, variant, assigned_at) VALUES ($1,$2,$3,$4,$5)
         ON CONFLICT (tenant_id, template, customer_id) DO UPDATE SET variant=variant_assignments.variant RETURNING variant",
    )
    .bind(tenant)
    .bind(&template.key)
    .bind(customer)
    .bind(&variant)
    .bind(now)
    .fetch_one(pool)
    .await?;
    Ok(Some(kept))
}

/// A place in the shares from a hash, so the same customer at the same
/// shares lands on the same variant.
fn pick(s: &Shares, by: &str) -> String {
    let point = (crate::graph::fnv(by) % 1_000_000) as f64 / 1_000_000.0;
    let total: f64 = s.arms.iter().map(|a| a.share).sum();
    let mut at = 0.0;
    for a in &s.arms {
        at += a.share / total.max(f64::MIN_POSITIVE);
        if point < at {
            return a.variant.clone();
        }
    }
    s.arms.last().map_or_else(|| "A".into(), |a| a.variant.clone())
}

/// Forgets the shares, for tests that change history.
pub fn forget() {
    *CACHE.lock().expect("not poisoned") = None;
}

/// Shares as JSON, for the experiment report.
pub fn report(s: &Shares) -> Value {
    serde_json::to_value(s).unwrap_or(Value::Null)
}

/// A small generator: the draws only need to be spread, not secret.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        // xorshift64*
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545F4914F6CDD1D)
    }
    fn uniform(&mut self) -> f64 {
        ((self.next() >> 11) as f64 + 0.5) / (1u64 << 53) as f64
    }
    fn normal(&mut self) -> f64 {
        let (u, v) = (self.uniform(), self.uniform());
        (-2.0 * u.ln()).sqrt() * (2.0 * std::f64::consts::PI * v).cos()
    }
    /// Marsaglia and Tsang; `shape` is at least 1 here.
    fn gamma(&mut self, shape: f64) -> f64 {
        let d = shape - 1.0 / 3.0;
        let c = 1.0 / (9.0 * d).sqrt();
        loop {
            let x = self.normal();
            let v = (1.0 + c * x).powi(3);
            if v <= 0.0 {
                continue;
            }
            let u = self.uniform();
            if u.ln() < 0.5 * x * x + d - d * v + d * v.ln() {
                return d * v;
            }
        }
    }
    fn beta(&mut self, a: f64, b: f64) -> f64 {
        let x = self.gamma(a);
        x / (x + self.gamma(b))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn experiment(explore: u32) -> Experiment {
        serde_json::from_value(json!({"weight": 50, "mode": "adaptive", "explore_percent": explore,
            "variants": [{"name": "B", "weight": 50, "subject": "Other"}]}))
        .unwrap()
    }

    #[test]
    fn weights_hold_while_warming_up() {
        let seen = HashMap::from([("A".to_string(), (100, 10)), ("B".to_string(), (5, 4))]);
        let s = decide(&experiment(20), &seen, 7);
        assert_eq!(s.phase, "warming_up");
        assert_eq!(s.arms.iter().map(|a| a.share).collect::<Vec<_>>(), [0.5, 0.5]);
    }

    #[test]
    fn the_better_variant_gets_more_but_never_all() {
        let seen = HashMap::from([("A".to_string(), (1000, 50)), ("B".to_string(), (1000, 90))]);
        let s = decide(&experiment(20), &seen, 7);
        assert_eq!(s.phase, "adaptive");
        let (a, b) = (&s.arms[0], &s.arms[1]);
        assert!(b.chance_best > 0.99, "{s:?}");
        // 10% each from exploring, the rest to the likely best.
        assert!((a.share - 0.1).abs() < 0.01 && (b.share - 0.9).abs() < 0.01, "{s:?}");
        assert!((a.share + b.share - 1.0).abs() < 1e-9);
    }

    #[test]
    fn close_results_stay_close() {
        let seen = HashMap::from([("A".to_string(), (200, 20)), ("B".to_string(), (200, 21))]);
        let s = decide(&experiment(0), &seen, 11);
        assert!(s.arms.iter().all(|a| a.share > 0.3 && a.share < 0.7), "{s:?}");
    }

    #[test]
    fn beta_draws_have_the_right_mean() {
        let mut r = Rng(42);
        let n = 20_000;
        let mean: f64 = (0..n).map(|_| r.beta(3.0, 7.0)).sum::<f64>() / n as f64;
        assert!((mean - 0.3).abs() < 0.01, "{mean}");
    }

    #[test]
    fn picks_follow_the_shares() {
        let s = Shares {
            phase: "adaptive",
            arms: vec![
                Arm {
                    variant: "A".into(),
                    people: 0,
                    hits: 0,
                    rate: 0.0,
                    chance_best: 0.0,
                    share: 0.2,
                },
                Arm {
                    variant: "B".into(),
                    people: 0,
                    hits: 0,
                    rate: 0.0,
                    chance_best: 0.0,
                    share: 0.8,
                },
            ],
        };
        let b = (0..5000).filter(|i| pick(&s, &format!("c{i}")) == "B").count();
        assert!((3800..4200).contains(&b), "{b}");
    }
}
