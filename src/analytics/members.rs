//! Who is in a cohort, when their clock started, when they converted, and how
//! they are grouped. Cohorts, conversion speed, journey comparison and
//! retention all start from here, so any of them can be cut by any dimension.

use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use futures::TryStreamExt;
use serde_json::{Map, Value};
use sqlx::Row;

use super::{push_conversions, Goal, Query, Report, VISIT};
use crate::{Error, Result};

const MAX_DIMENSIONS: usize = 3;

/// What a cohort can be grouped and filtered by.
#[derive(Debug, Clone, PartialEq)]
pub enum Dimension {
    /// How they first came: the first event that named a source or campaign.
    Source,
    Medium,
    Campaign,
    /// Journeys entered between the start and the conversion. Someone in two
    /// journeys is in both groups.
    Journey,
    Version,
    /// When their clock started (UTC).
    Period(&'static str),
    Audience(String),
    /// From the profile stored here, so only without PyCustomerHub.
    Profile(Vec<String>),
    /// A field of the event that started their clock.
    Property(Vec<String>),
}

impl Dimension {
    pub fn parse(s: &str) -> Result<Self> {
        let (kind, rest) = s.split_once(':').unwrap_or((s, ""));
        let path = || rest.split('>').map(|p| p.trim().to_string()).collect::<Vec<_>>();
        Ok(match (kind, rest.is_empty()) {
            ("source", true) => Self::Source,
            ("medium", true) => Self::Medium,
            ("campaign", true) => Self::Campaign,
            ("journey", true) => Self::Journey,
            ("version", true) => Self::Version,
            ("day", true) => Self::Period("YYYY-MM-DD"),
            ("week", true) => Self::Period("IYYY-\"W\"IW"),
            ("month", true) => Self::Period("YYYY-MM"),
            ("audience", false) => Self::Audience(rest.into()),
            ("profile", false) => Self::Profile(path()),
            ("property", false) => Self::Property(path()),
            _ => {
                return Err(Error::Invalid(format!(
                    "unknown dimension '{s}': use source, medium, campaign, journey, version, day, week, month, \
                     audience:<id>, profile:<field>><field> or property:<field>"
                )))
            }
        })
    }

    fn push(&self, q: &mut Query<'_>, tenant: uuid::Uuid) {
        match self {
            Self::Source => q.push("COALESCE(ft.source, 'unknown')"),
            Self::Medium => q.push("COALESCE(ft.medium, 'unknown')"),
            Self::Campaign => q.push("COALESCE(ft.campaign_id, 'none')"),
            Self::Journey => q.push("COALESCE((SELECT name FROM journeys WHERE id=j.journey_id), 'none')"),
            Self::Version => q.push("COALESCE(j.journey_version::text, 'none')"),
            Self::Period(format) => q.push("to_char(m.at AT TIME ZONE 'UTC', ").push_bind(*format).push(")"),
            Self::Audience(id) => q
                .push("CASE WHEN EXISTS (SELECT 1 FROM audience_members a WHERE a.tenant_id=")
                .push_bind(tenant)
                .push(" AND a.customer_id=m.person AND a.is_member AND a.audience_id=")
                .push_bind(id.clone())
                .push(") THEN 'in' ELSE 'out' END"),
            Self::Profile(path) => q
                .push("COALESCE((SELECT left(c.profile #>> ")
                .push_bind(path.clone())
                .push(", 200) FROM customers c WHERE c.tenant_id=")
                .push_bind(tenant)
                .push(" AND c.customer_id=m.person), 'unknown')"),
            Self::Property(path) => q
                .push("COALESCE(left(m.properties #>> ")
                .push_bind(path.clone())
                .push(", 200), 'unknown')"),
        };
    }
}

pub fn dimensions(by: Option<&str>) -> Result<Vec<(String, Dimension)>> {
    let names = by
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let out: Vec<_> = names
        .map(|s| Ok((s.to_string(), Dimension::parse(s)?)))
        .collect::<Result<_>>()?;
    if out.len() > MAX_DIMENSIONS {
        return Err(Error::Invalid(format!("group by at most {MAX_DIMENSIONS} dimensions")));
    }
    Ok(out)
}

fn filters(raw: Option<&str>) -> Result<Vec<(Dimension, String)>> {
    let Some(raw) = raw.filter(|s| !s.trim().is_empty()) else {
        return Ok(vec![]);
    };
    let bad = || Error::Invalid("'where' must be a JSON object, such as {\"source\": \"google\"}".into());
    let given: Map<String, Value> = serde_json::from_str(raw).map_err(|_| bad())?;
    given
        .into_iter()
        .map(|(k, v)| {
            let v = match v {
                Value::String(s) => s,
                Value::Number(n) => n.to_string(),
                Value::Bool(b) => b.to_string(),
                _ => return Err(bad()),
            };
            Ok((Dimension::parse(&k)?, v))
        })
        .collect()
}

/// When a person's clock starts.
#[derive(Debug, Clone, PartialEq)]
pub enum Start {
    /// The first event that named a source or campaign.
    FirstTouch,
    /// The first event of this type, such as a registration.
    Event(String),
    JourneyEntry,
    /// The first time they opened, clicked or answered a message.
    FirstInteraction,
    /// The last time they did so before converting. Someone whose first
    /// conversion came before any of it is left out.
    LastInteraction,
}

const INTERACTION: &str =
    "origin='pyoutreach' AND event_name IN ('message.opened','message.clicked','message.replied')";

impl Start {
    pub fn parse(s: &str) -> Result<Self> {
        Ok(match s {
            "first_touch" => Self::FirstTouch,
            "journey_entry" => Self::JourneyEntry,
            "first_interaction" => Self::FirstInteraction,
            "last_interaction" => Self::LastInteraction,
            _ => match s.strip_prefix("event:").map(str::trim) {
                Some(e) if !e.is_empty() => Self::Event(e.into()),
                _ => {
                    return Err(Error::Invalid(format!(
                        "unknown start '{s}': use first_touch, event:<type>, journey_entry, first_interaction or last_interaction"
                    )))
                }
            },
        })
    }

    fn push(&self, q: &mut Query<'_>) {
        match self {
            Self::FirstTouch => q.push(VISIT),
            Self::Event(name) => q.push("event_name=").push_bind(name.clone()),
            Self::JourneyEntry => q.push("origin='pyoutreach' AND event_name='journey.entered'"),
            Self::FirstInteraction | Self::LastInteraction => q.push(INTERACTION),
        };
    }

    /// The starting event itself belongs to a journey.
    fn in_journey(&self) -> bool {
        !matches!(self, Self::FirstTouch | Self::Event(_))
    }
}

pub struct Member {
    pub at: DateTime<Utc>,
    pub person: String,
    /// The first conversion within the window.
    pub converted_at: Option<DateTime<Utc>>,
    pub conversions: i64,
    pub revenue: super::Money,
    pub group: Vec<String>,
}

/// What `members` should put together.
pub struct Wanted<'b> {
    pub start: &'b Start,
    pub goal: Option<&'b Goal>,
    pub window_days: i64,
    pub by: &'b [(String, Dimension)],
}

impl Report<'_> {
    /// Calls `each` for everyone whose clock started in the period, without
    /// holding them all in memory.
    pub async fn members(&mut self, w: Wanted<'_>, mut each: impl FnMut(Member)) -> Result<()> {
        let filters = filters(self.p.filter.as_deref())?;
        let all: Vec<&Dimension> = w.by.iter().map(|b| &b.1).chain(filters.iter().map(|f| &f.0)).collect();
        let journeys = self.journey_ids()?;
        let per_version = all.contains(&&Dimension::Version) || self.p.version.is_some();
        let per_journey = per_version || all.contains(&&Dimension::Journey) || !journeys.is_empty();
        let touch = [Dimension::Source, Dimension::Medium, Dimension::Campaign];
        let needs_touch = all.iter().any(|d| touch.contains(d));

        let mut q = Query::new("WITH ");
        match w.goal {
            Some(g) => push_conversions(&mut q, self.tenant, g),
            None => {
                q.push("conv AS (SELECT ''::text uid, ''::text person, now() AS at, 0::float8 revenue, '' currency WHERE false)");
            }
        }

        // One row per person, or per person and journey when that is the cut.
        let key = match (w.start.in_journey() && per_journey, per_version) {
            (false, _) => "s.person",
            (true, false) => "s.person, s.journey_id",
            (true, true) => "s.person, s.journey_id, s.journey_version",
        };
        let last = *w.start == Start::LastInteraction;
        q.push(format!(
            ", starts AS MATERIALIZED (SELECT DISTINCT ON ({key}) s.person, s.occurred_at AS at, s.journey_id, s.journey_version, s.properties FROM analytics s"
        ));
        if last {
            q.push(" LEFT JOIN (SELECT person, min(at) AS at FROM conv GROUP BY person) fc ON fc.person=s.person");
        }
        q.push(" WHERE s.tenant_id=").push_bind(self.tenant).push(" AND ");
        w.start.push(&mut q);
        if last {
            q.push(" AND (fc.at IS NULL OR s.occurred_at <= fc.at)");
        }
        if w.start.in_journey() {
            if !journeys.is_empty() {
                q.push(" AND s.journey_id = ANY(").push_bind(journeys.clone()).push(")");
            }
            if let Some(v) = self.p.version {
                q.push(" AND s.journey_version=").push_bind(v);
            }
        }
        q.push(format!(
            " ORDER BY {key}, s.occurred_at {0}, s.event_id {0})",
            if last { "DESC" } else { "ASC" }
        ));
        q.push(", m AS MATERIALIZED (SELECT row_number() OVER () AS id, * FROM starts WHERE at >= ")
            .push_bind(self.from);
        q.push(" AND at < ").push_bind(self.to).push(")");
        // Joined once and then summed, so this stays a hash join.
        q.push(
            ", hits AS MATERIALIZED (SELECT m.id, c.at, c.revenue, c.currency FROM m JOIN conv c ON c.person=m.person
                AND c.at >= m.at AND c.at < m.at + make_interval(days => ",
        )
        .push_bind(w.window_days as i32)
        .push("))");
        q.push(", hit AS (SELECT id, min(at) AS at, count(*) AS n FROM hits GROUP BY id)
                , money AS (SELECT id, jsonb_object_agg(currency, total) AS revenue FROM
                    (SELECT id, currency, sum(revenue) AS total FROM hits WHERE revenue IS NOT NULL GROUP BY id, currency) x GROUP BY id)");
        if needs_touch {
            q.push(format!(
                ", ft AS (SELECT DISTINCT ON (person) person, source, medium, campaign_id FROM analytics WHERE {VISIT} AND tenant_id="
            ));
            q.push_bind(self.tenant)
                .push(" AND person IN (SELECT person FROM m) ORDER BY person, occurred_at, event_id)");
        }
        let entered_later = per_journey && !w.start.in_journey();
        if entered_later {
            q.push(format!(
                ", j AS (SELECT DISTINCT m.id, a.journey_id, {} AS journey_version FROM m LEFT JOIN hit USING (id)
                    JOIN analytics a ON a.person=m.person AND a.origin='pyoutreach' AND a.event_name='journey.entered'
                     AND a.occurred_at >= m.at AND a.occurred_at <= COALESCE(hit.at, m.at + make_interval(days => ",
                if per_version { "a.journey_version" } else { "NULL::int" }
            ));
            q.push_bind(w.window_days as i32)
                .push(")) AND a.tenant_id=")
                .push_bind(self.tenant)
                .push(")");
        }
        q.push(" SELECT m.at, m.person, hit.at AS converted_at, COALESCE(hit.n, 0) AS n, money.revenue, ARRAY[");
        for (i, (_, d)) in w.by.iter().enumerate() {
            q.push(if i > 0 { ", " } else { "" });
            d.push(&mut q, self.tenant);
        }
        q.push("]::text[] AS grp FROM m LEFT JOIN hit USING (id) LEFT JOIN money USING (id)");
        if needs_touch {
            q.push(" LEFT JOIN ft ON ft.person=m.person");
        }
        if entered_later {
            q.push(" LEFT JOIN j ON j.id=m.id");
        } else if per_journey {
            q.push(" CROSS JOIN LATERAL (SELECT m.journey_id, m.journey_version) j");
        }
        q.push(" WHERE true");
        if entered_later {
            if !journeys.is_empty() {
                q.push(" AND j.journey_id = ANY(").push_bind(journeys).push(")");
            }
            if let Some(v) = self.p.version {
                q.push(" AND j.journey_version=").push_bind(v);
            }
        }
        for (d, v) in &filters {
            q.push(" AND ");
            d.push(&mut q, self.tenant);
            q.push(" = ").push_bind(v.clone());
        }

        let mut rows = q.build().fetch(&mut *self.tx);
        while let Some(r) = rows.try_next().await? {
            let revenue: Option<Value> = r.try_get("revenue")?;
            each(Member {
                at: r.try_get("at")?,
                person: r.try_get("person")?,
                converted_at: r.try_get("converted_at")?,
                conversions: r.try_get("n")?,
                revenue: revenue.and_then(|v| serde_json::from_value(v).ok()).unwrap_or_default(),
                group: r.try_get("grp")?,
            });
        }
        Ok(())
    }
}

/// `{"source": "google", "journey": "Welcome"}`
pub fn label(by: &[(String, Dimension)], group: &[String]) -> BTreeMap<String, String> {
    by.iter().map(|b| b.0.clone()).zip(group.iter().cloned()).collect()
}
