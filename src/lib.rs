//! PyOutreach: customer journey orchestration.
//!
//! * `graph`, `condition`: what a journey is. Pure, no I/O.
//! * `journeys`: drafts and immutable published versions.
//! * `intake`: events and audience changes arriving; who enters; who wakes.
//! * `runner`: moves executions forward, one node per transaction.
//! * `timing`, `schedules`, `sendtime`: waits, scheduled entry, and each
//!   customer's best hour to be sent to.
//! * `quality`: checks on incoming data, quarantine, undoing a bad load.
//! * `audiences`: import, retirement and reuse of audiences.
//! * `archive`: moving finished journeys, their history and old audiences
//!   out of the working tables, by hand or by each tenant's policy.
//! * `sandbox`: rehearsing journeys and promoting them to live.
//! * `outbox`, `quiet`, `templates`, `push`: the only path by which a message leaves.
//! * `consent`, `canonical`: PyConsent's ledger and its shared rules.
//! * `privacy`: PyDSR requests, restrictions, and who was erased.
//! * `hub`: the PyCustomerHub client and its signed webhook contract.
//! * `customers`, `squid`: profiles and permissions without PyCustomerHub.
//! * `studio`: designing email, and turning designs into templates. The
//!   Studio's pages for journeys, reports and email are in `studio/`.
//! * `variants`: adaptive experiments, which shift people to the best variant.
//! * `analytics`, `tracking`: what happened, who converted, and why.
//! * `channels`: two-way messaging, now WhatsApp: conversations, provider
//!   reports, campaigns, and what AI agents may do.
//! * `api`, `auth`: HTTP.

pub mod analytics;
pub mod api;
pub mod archive;
pub mod audiences;
pub mod auth;
pub mod canonical;
pub mod channels;
pub mod clock;
pub mod condition;
pub mod connect;
pub mod consent;
pub mod customers;
pub mod engagement;
pub mod esp;
pub mod executions;
pub mod feedback;
pub mod graph;
pub mod hub;
pub mod intake;
pub mod journeys;
pub mod limits;
pub mod metrics;
pub mod outbox;
pub mod preferences;
pub mod privacy;
pub mod push;
pub mod quality;
pub mod quiet;
pub mod recovery;
pub mod runner;
pub mod sandbox;
pub mod schedules;
pub mod secrets;
pub mod sendtime;
pub mod squid;
pub mod studio;
pub mod telemetry;
pub mod templates;
pub mod timing;
pub mod tracking;
pub mod variants;
pub mod vault;
pub mod versioned;

pub static MIGRATIONS: sqlx::migrate::Migrator = sqlx::migrate!("./migrations");

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{0} not found")]
    NotFound(&'static str),
    #[error("{0}")]
    Conflict(String),
    #[error("{0}")]
    Invalid(String),
    #[error("there are problems that must be fixed before this can be published")]
    Issues(Vec<graph::Issue>),
    #[error("this customer's data was erased; lift the erasure first if they came back")]
    Erased,
    #[error("too many requests; try again in {0} seconds")]
    TooMany(i64),
    #[error(transparent)]
    Db(#[from] sqlx::Error),
}
pub type Result<T, E = Error> = std::result::Result<T, E>;

pub type Tx<'a> = sqlx::Transaction<'a, sqlx::Postgres>;

pub(crate) async fn audit(
    tx: &mut Tx<'_>,
    now: chrono::DateTime<chrono::Utc>,
    tenant: uuid::Uuid,
    actor: &str,
    action: &str,
    subject: &str,
    detail: serde_json::Value,
) -> Result<()> {
    sqlx::query(
        "INSERT INTO audit_log (tenant_id, actor, action, subject, detail, created_at) VALUES ($1,$2,$3,$4,$5,$6)",
    )
    .bind(tenant)
    .bind(actor)
    .bind(action)
    .bind(subject)
    .bind(detail)
    .bind(now)
    .execute(&mut **tx)
    .await?;
    Ok(())
}
