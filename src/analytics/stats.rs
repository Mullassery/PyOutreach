//! The arithmetic behind the reports.

use serde::Serialize;

/// How long conversion took, over people who may still convert.
///
/// Someone who joined yesterday has not failed to convert within 30 days, so
/// counting them as a "no" makes every recent cohort look worse than it is.
/// The Kaplan-Meier estimate uses each person only for as long as they have
/// been watched.
#[derive(Debug, Clone)]
pub struct Curve {
    converted: Vec<u64>,
    /// Still unconverted when their time of being watched ended.
    left: Vec<u64>,
    bucket: f64,
}

#[derive(Debug, Serialize, PartialEq)]
pub struct Point {
    /// Days since the start.
    pub day: f64,
    /// People still being watched, and not converted, when this step began.
    pub at_risk: u64,
    pub converted: u64,
    /// Share expected to have converted by now.
    pub share: f64,
    pub low: f64,
    pub high: f64,
}

impl Curve {
    /// One step a day, or an hour for windows of up to two days.
    pub fn new(window_days: i64) -> Self {
        let (steps, bucket) = if window_days <= 2 {
            (window_days * 24, 3600.0)
        } else {
            (window_days, 86_400.0)
        };
        Curve {
            converted: vec![0; steps as usize],
            left: vec![0; steps as usize],
            bucket,
        }
    }

    /// Seconds to the conversion, or seconds watched without one.
    pub fn add(&mut self, converted: Option<f64>, watched: f64) {
        let last = self.converted.len() - 1;
        let step = |s: f64| ((s / self.bucket) as usize).min(last);
        match converted {
            Some(s) => self.converted[step(s)] += 1,
            None => self.left[step(watched)] += 1,
        }
    }

    pub fn points(&self) -> Vec<Point> {
        let mut at_risk: u64 = self.converted.iter().chain(&self.left).sum();
        let (mut stay, mut variance) = (1.0f64, 0.0f64);
        let mut out = vec![];
        for (i, (&d, &c)) in self.converted.iter().zip(&self.left).enumerate() {
            if at_risk == 0 {
                break;
            }
            let n = at_risk as f64;
            stay *= 1.0 - d as f64 / n;
            if at_risk > d {
                variance += d as f64 / (n * (n - d as f64));
            }
            // Greenwood, on the log-log scale so it stays within 0 and 1.
            let (low, high) = if stay > 0.0 && stay < 1.0 {
                let half = 1.96 * variance.sqrt() / stay.ln().abs();
                (1.0 - stay.powf((-half).exp()), 1.0 - stay.powf(half.exp()))
            } else {
                (1.0 - stay, 1.0 - stay)
            };
            out.push(Point {
                day: (i + 1) as f64 * self.bucket / 86_400.0,
                at_risk,
                converted: d,
                share: 1.0 - stay,
                low,
                high,
            });
            at_risk -= d + c;
        }
        out
    }
}

/// With linear interpolation, like Postgres' `percentile_cont`. `sorted` must
/// not be empty.
pub fn percentile(sorted: &[f64], p: f64) -> f64 {
    let at = p * (sorted.len() - 1) as f64;
    let (low, high) = (sorted[at.floor() as usize], sorted[at.ceil() as usize]);
    low + (high - low) * at.fract()
}

pub fn median(values: &[f64]) -> f64 {
    let mut v = values.to_vec();
    v.sort_by(f64::total_cmp);
    percentile(&v, 0.5)
}

#[derive(Debug, Serialize)]
pub struct Lift {
    /// Difference in conversion rate.
    pub rate_difference: f64,
    /// 95% confidence interval of that difference.
    pub low: f64,
    pub high: f64,
    /// `null` when nobody in the baseline converted.
    pub relative: Option<f64>,
    pub p_value: f64,
    /// `higher`, `lower`, `no_difference_shown` or `too_few_people`.
    pub verdict: &'static str,
}

/// Compares two conversion rates: converted and total, then the baseline's.
pub fn lift((x1, n1): (u64, u64), (x0, n0): (u64, u64)) -> Option<Lift> {
    if n1 == 0 || n0 == 0 {
        return None;
    }
    let (a, b, na, nb) = (x1 as f64, x0 as f64, n1 as f64, n0 as f64);
    let (pa, pb) = (a / na, b / nb);
    // Agresti-Caffo: holds up with few conversions, where the textbook
    // interval is far too narrow.
    let (qa, qb) = ((a + 1.0) / (na + 2.0), (b + 1.0) / (nb + 2.0));
    let half = 1.96 * (qa * (1.0 - qa) / (na + 2.0) + qb * (1.0 - qb) / (nb + 2.0)).sqrt();
    let (low, high) = (qa - qb - half, qa - qb + half);
    let pooled = (a + b) / (na + nb);
    let se = (pooled * (1.0 - pooled) * (1.0 / na + 1.0 / nb)).sqrt();
    let p_value = if se > 0.0 { two_sided((pa - pb) / se) } else { 1.0 };
    let enough = n1.min(n0) >= 100 && x1 + x0 >= 10;
    Some(Lift {
        rate_difference: pa - pb,
        low,
        high,
        relative: (pb > 0.0).then_some(pa / pb - 1.0),
        p_value,
        verdict: match (enough, low > 0.0, high < 0.0) {
            (false, _, _) => "too_few_people",
            (_, true, _) => "higher",
            (_, _, true) => "lower",
            _ => "no_difference_shown",
        },
    })
}

/// Chance of a standard normal value at least this far from 0 (Numerical
/// Recipes' complementary error function, good to about 1e-7).
fn two_sided(z: f64) -> f64 {
    let x = z.abs() / std::f64::consts::SQRT_2;
    let t = 1.0 / (1.0 + 0.5 * x);
    let c = [
        -1.26551223,
        1.00002368,
        0.37409196,
        0.09678418,
        -0.18628806,
        0.27886807,
        -1.13520398,
        1.48851587,
        -0.82215223,
        0.17087277,
    ];
    let poly = c.iter().rev().fold(0.0, |sum, k| sum * t + k);
    t * (-x * x + poly).exp()
}

/// Shares of credit for touches, oldest first, that add up to 1.
#[derive(Debug, Clone, Copy)]
pub enum Model {
    First,
    Last,
    Linear,
    /// Half the credit for every so many days before the conversion.
    TimeDecay {
        half_life_days: f64,
    },
    /// First, shared by the middle, last.
    Position([f64; 3]),
}

impl Model {
    /// `ages` are days before the conversion, and must not be empty.
    pub fn shares(self, ages: &[f64]) -> Vec<f64> {
        let n = ages.len();
        let mut w: Vec<f64> = match self {
            Model::First => (0..n).map(|i| f64::from(i == 0)).collect(),
            Model::Last => (0..n).map(|i| f64::from(i == n - 1)).collect(),
            Model::Linear => vec![1.0; n],
            Model::TimeDecay { half_life_days } => {
                // Relative to the latest, so a very old path cannot round to 0.
                let latest = ages[n - 1];
                ages.iter().map(|a| (-(a - latest) / half_life_days).exp2()).collect()
            }
            Model::Position([first, middle, last]) => match n {
                1 => vec![1.0],
                2 if first + last > 0.0 => vec![first, last],
                2 => vec![1.0; 2],
                _ => {
                    let each = middle / (n - 2) as f64;
                    let mut w = vec![each; n];
                    (w[0], w[n - 1]) = (first, last);
                    w
                }
            },
        };
        let total: f64 = w.iter().sum();
        w.iter_mut().for_each(|x| *x /= total);
        w
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn close(a: f64, b: f64) {
        assert!((a - b).abs() < 1e-4, "{a} is not {b}");
    }

    #[test]
    fn recent_people_do_not_count_as_failures() {
        // 10 people watched for all 4 days: 5 convert on day 1. 10 more
        // joined yesterday and have not converted yet.
        let mut c = Curve::new(4);
        (0..5).for_each(|_| c.add(Some(3600.0), 0.0));
        (0..5).for_each(|_| c.add(None, 4.0 * 86_400.0));
        (0..10).for_each(|_| c.add(None, 3600.0));
        let p = c.points();
        close(p[0].share, 0.25);
        assert_eq!((p[0].at_risk, p[1].at_risk), (20, 5));
        close(p[3].share, 0.25);

        // A textbook example: times 1, 2+, 3, 4+ (+ = still waiting).
        let mut c = Curve::new(5);
        let day = |d: f64| d * 86_400.0 + 1.0;
        c.add(Some(day(1.0)), 0.0);
        c.add(None, day(2.0));
        c.add(Some(day(3.0)), 0.0);
        c.add(None, day(4.0));
        let p = c.points();
        close(p[1].share, 0.25);
        close(p[3].share, 1.0 - 0.75 * 0.5);
        assert!(p.iter().all(|x| x.low <= x.share + 1e-9 && x.share <= x.high + 1e-9));
    }

    #[test]
    fn percentiles_match_postgres() {
        let v = [1.0, 2.0, 3.0, 10.0];
        close(percentile(&v, 0.5), 2.5);
        close(percentile(&v, 0.75), 4.75);
        close(percentile(&v, 0.9), 7.9);
        close(percentile(&[7.0], 0.9), 7.0);
    }

    #[test]
    fn lift_matches_a_known_example() {
        // 120 of 1000 against 100 of 1000: z = 1.4296, p = 0.1528.
        let l = lift((120, 1000), (100, 1000)).unwrap();
        close(l.rate_difference, 0.02);
        close(l.p_value, 0.15283);
        close(l.relative.unwrap(), 0.2);
        assert_eq!(l.verdict, "no_difference_shown");
        assert_eq!(lift((200, 1000), (100, 1000)).unwrap().verdict, "higher");
        assert_eq!(lift((100, 1000), (200, 1000)).unwrap().verdict, "lower");
        assert_eq!(lift((5, 10), (0, 10)).unwrap().verdict, "too_few_people");
        assert!(lift((0, 0), (1, 2)).is_none());
        close(lift((0, 500), (0, 500)).unwrap().p_value, 1.0);
        close(two_sided(1.959964), 0.05);
    }

    #[test]
    fn credit_always_adds_up() {
        let ages = [20.0, 10.0, 3.0, 0.0];
        let w = |m: Model| m.shares(&ages);
        assert_eq!(w(Model::First), [1.0, 0.0, 0.0, 0.0]);
        assert_eq!(w(Model::Last), [0.0, 0.0, 0.0, 1.0]);
        assert_eq!(w(Model::Linear), [0.25; 4]);
        let p = w(Model::Position([0.4, 0.2, 0.4]));
        close(p[0], 0.4);
        close(p[1], 0.1);
        let d = Model::TimeDecay { half_life_days: 10.0 }.shares(&[10.0, 0.0]);
        close(d[0], 1.0 / 3.0);
        for m in [
            Model::First,
            Model::Linear,
            Model::TimeDecay { half_life_days: 0.01 },
            Model::Position([0.0, 1.0, 0.0]),
            Model::Position([0.4, 0.2, 0.4]),
        ] {
            for n in 1..5 {
                let ages: Vec<f64> = (0..n).rev().map(|i| 300.0 + i as f64 * 9.0).collect();
                close(m.shares(&ages).iter().sum(), 1.0);
            }
        }
    }
}
