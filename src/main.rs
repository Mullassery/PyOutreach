use std::env;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use pyoutreach::api::{router, App};
use pyoutreach::auth::Keys;
use pyoutreach::channels::meta::MetaCloudProvider;
use pyoutreach::channels::{Provider, WhatsApp};
use pyoutreach::clock::Clock;
use pyoutreach::customers::Standalone;
use pyoutreach::esp::Email;
use pyoutreach::hub::{Hub, WebhookSender};
use pyoutreach::intake::Intake;
use pyoutreach::outbox::{ConsentSource, Outbox};
use pyoutreach::push::{new_vapid_keys, Apns, Fcm, Push, Senders, WebPush, WEB_PUSH_HOSTS};
use pyoutreach::quality;
use pyoutreach::runner::{ProfileSource, Runner, Scope};
use pyoutreach::squid::Workspaces;
use pyoutreach::tracking::Tracking;
use sqlx::postgres::PgPoolOptions;
use sqlx::PgPool;
use tokio::sync::watch;

const HELP: &str = "PyOutreach: customer journey orchestration on Postgres

Usage: pyoutreach <command>

  serve     Run the API and the workers in one process
  api       Run only the API
  worker    Run only the workers (start as many as you need)
  migrate   Create or update the database tables, then stop
  vapid-keys  Print a new key pair for web push

Settings (environment variables):
  DATABASE_URL                     Postgres connection (required)
  PYOUTREACH_API_KEYS              JSON: {\"<key>\": {\"name\", \"tenant_id\", \"role\"}} (required by the API)
                                   role: admin, ingest, read_only, designer, inbox, helpdesk or ai_agent; or instead
                                   permissions: engagement.read, .execute, .admin
  PYOUTREACH_BIND                  Address to listen on (default 127.0.0.1:8088)
  PYOUTREACH_HUB_URL               PyCustomerHub address, for profiles and consent. Without it,
                                   PyOutreach keeps its own
  PYOUTREACH_HUB_API_KEY           API key for PyCustomerHub
  PYOUTREACH_HUB_WEBHOOK_SECRET    Secret that signs PyCustomerHub's webhook
  PYOUTREACH_SQUID_CRM_WORKSPACES  JSON: {\"<workspace id>\": {\"tenant_id\", \"secrets\": []}}, to receive
                                   Squid-CRM's webhooks directly. Not with PYOUTREACH_HUB_URL
  PYOUTREACH_CONSENT_SECRET        Secret that signs PyConsent's events
  PYOUTREACH_DSR_SECRET            Secret that signs PyDSR's tasks
  PYOUTREACH_PYTAGSHIELD_SALT      PyTagShield's pseudonymize_salt, so that erasing someone also finds
                                   the visits it sent under their scrambled id
  PYOUTREACH_DELIVERY_URL          Where messages without their own provider are posted
  PYOUTREACH_DELIVERY_TOKEN        Bearer token for that address
  PYOUTREACH_DELIVERY_DEDUPLICATES Set to 1 if it honours Idempotency-Key
  PYOUTREACH_SECRET_<NAME>         Keys that an email provider's or WhatsApp's settings, or a webhook step,
                                   can refer to
  PYOUTREACH_TENANT_SECRETS        JSON: {\"<tenant id>\": [\"<NAME>\"]}, which tenant may use each of those.
                                   Required when there are any
  PYOUTREACH_CLIENT_SECRET         Turns on push; at least 32 random characters
  PYOUTREACH_PUBLIC_URL            Address customers can reach this server at, for one-click unsubscribe
                                   and, if an email provider asks for it, counting clicks and opens
  PYOUTREACH_VAPID_PRIVATE_KEY     Web push key, from 'pyoutreach vapid-keys'
  PYOUTREACH_VAPID_SUBJECT         Your contact, mailto:... or https://...
  PYOUTREACH_FCM_KEY_FILE          Firebase service account file, for Android
  PYOUTREACH_APNS_KEY_FILE         Apple .p8 key file, for iOS, with:
  PYOUTREACH_APNS_KEY_ID, PYOUTREACH_APNS_TEAM_ID, PYOUTREACH_APNS_TOPIC (bundle id)
  PYOUTREACH_APNS_SANDBOX          Set to 1 for development builds
  PYOUTREACH_APNS_URL              Another address to use instead of Apple's, for tests
  PYOUTREACH_META_APP_ID           With _APP_SECRET, _CONFIG_ID and _VERIFY_TOKEN: your Meta app, so that
                                   businesses can connect their number on a page
  PYOUTREACH_VAULT_KEY             Encrypts the tokens of numbers connected that way (32 characters or more)
  PYOUTREACH_PRIVATE_AGENTS        Set to 1 to let registered agents and lookups be on your own network, or without https
  PYOUTREACH_MONTHLY_LIMITS        What a tenant may use in a month, as JSON (see docs/CONNECT.md)
  PYOUTREACH_META_API_VERSION      Version of Meta's API for WhatsApp (default v25.0)
  PYOUTREACH_META_URL              Another address to use instead of Meta's, for tests
  PYOUTREACH_METRICS_TOKEN         Turns on /metrics for Prometheus, which must send it as a bearer token
  PYOUTREACH_POLL_MS               Worker poll interval (default 500)
  OTEL_EXPORTER_OTLP_ENDPOINT      Sends errors, logs and traces there (OTLP, see docs/OBSERVABILITY.md)
  RUST_LOG                         Log level (default info)";

fn var(name: &str) -> Option<String> {
    env::var(name).ok().filter(|v| !v.trim().is_empty())
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let command = env::args().nth(1).unwrap_or_default();
    let (api, worker) = match command.as_str() {
        "serve" => (true, true),
        "api" => (true, false),
        "worker" => (false, true),
        "migrate" => (false, false),
        "vapid-keys" => {
            let (private, public) = new_vapid_keys();
            println!("PYOUTREACH_VAPID_PRIVATE_KEY={private}\n# public key, for reference: {public}");
            return Ok(());
        }
        "--version" | "-V" => {
            println!("pyoutreach {}", env!("CARGO_PKG_VERSION"));
            return Ok(());
        }
        "" | "--help" | "-h" | "help" => {
            println!("{HELP}");
            return Ok(());
        }
        other => anyhow::bail!("unknown command '{other}'\n\n{HELP}"),
    };
    let telemetry = pyoutreach::telemetry::start("pyoutreach", env!("CARGO_PKG_VERSION"), "info")?;
    let ended = run(api, worker).await;
    if let Err(e) = &ended {
        tracing::error!(error = format!("{e:#}"), "stopped by an error");
    }
    telemetry.stop().await;
    ended
}

async fn run(api: bool, worker: bool) -> anyhow::Result<()> {
    // Check settings before touching the database.
    let database = var("DATABASE_URL").context("set DATABASE_URL")?;
    let keys = if api {
        let raw = var("PYOUTREACH_API_KEYS").context("set PYOUTREACH_API_KEYS")?;
        Some(Keys::parse(&raw).context("PYOUTREACH_API_KEYS is not valid")?)
    } else {
        None
    };
    if api || worker {
        for name in pyoutreach::secrets::check().map_err(anyhow::Error::msg)? {
            tracing::warn!("PYOUTREACH_SECRET_{name} is not assigned to any tenant in PYOUTREACH_TENANT_SECRETS");
        }
    }
    pyoutreach::connect::usage::check().map_err(anyhow::Error::msg)?;
    let connect = pyoutreach::connect::Connect::from_env();
    let connects = pyoutreach::channels::signup::Platform::read().map_err(anyhow::Error::msg)?;
    if api && connects.is_some() {
        var("PYOUTREACH_PUBLIC_URL").context("connecting WhatsApp numbers on a page needs PYOUTREACH_PUBLIC_URL")?;
    }
    let hub_url = var("PYOUTREACH_HUB_URL");
    // The older name, from before Squid-CRM's rename, still works.
    let squid_var = ["PYOUTREACH_SQUID_CRM_WORKSPACES", "PYOUTREACH_SQUID_WORKSPACES"]
        .into_iter()
        .find_map(|name| var(name).map(|raw| (name, raw)));
    let squid = match squid_var {
        // Not the parser's own message: it can quote the secrets.
        Some((name, raw)) => Workspaces::parse(&raw).map_err(|e| match e.downcast::<serde_json::Error>() {
            Ok(j) => anyhow::anyhow!("{name} is not valid (line {}, column {})", j.line(), j.column()),
            Err(e) => e.context(format!("{name} is not valid")),
        })?,
        None => Workspaces::default(),
    };
    if hub_url.is_some() && !squid.is_empty() {
        anyhow::bail!("set PYOUTREACH_HUB_URL or PYOUTREACH_SQUID_CRM_WORKSPACES, not both: with PyCustomerHub, connect Squid-CRM to it instead");
    }
    let client_secret = var("PYOUTREACH_CLIENT_SECRET");
    if client_secret.as_ref().is_some_and(|s| s.len() < 32) {
        anyhow::bail!("PYOUTREACH_CLIENT_SECRET must be at least 32 characters");
    }
    let tracking = var("PYOUTREACH_PUBLIC_URL")
        .map(|url| Tracking::new(&url, client_secret.as_deref().unwrap_or_default()))
        .transpose()
        .context("PYOUTREACH_PUBLIC_URL is not usable")?;
    let web_push = match var("PYOUTREACH_VAPID_PRIVATE_KEY") {
        Some(key) => {
            let subject = var("PYOUTREACH_VAPID_SUBJECT").context("set PYOUTREACH_VAPID_SUBJECT")?;
            Some(WebPush::new(&key, subject)?)
        }
        None => None,
    };
    let vapid_public_key = web_push.as_ref().map(WebPush::public_key);
    let pool = PgPoolOptions::new()
        .max_connections(20)
        .connect(&database)
        .await
        .context("could not connect to DATABASE_URL")?;
    pyoutreach::MIGRATIONS.run(&pool).await?;
    if !api && !worker {
        println!("database is up to date");
        return Ok(());
    }

    let clock = Clock::default();
    let mut meta =
        MetaCloudProvider::with_version(var("PYOUTREACH_META_API_VERSION")).context("PYOUTREACH_META_API_VERSION")?;
    meta.api_base = var("PYOUTREACH_META_URL").map(|u| u.trim_end_matches('/').to_string());
    let meta: Arc<dyn Provider> = Arc::new(meta);
    let hub = hub_url
        .as_ref()
        .map(|url| Arc::new(Hub::new(url, var("PYOUTREACH_HUB_API_KEY").unwrap_or_default())));
    let (stop, stopped) = watch::channel(false);
    let mut tasks = vec![];
    if worker {
        let poll = Duration::from_millis(var("PYOUTREACH_POLL_MS").map_or(Ok(500), |v| v.parse())?);
        let (profiles, consent): (Arc<dyn ProfileSource>, Arc<dyn ConsentSource>) = match &hub {
            Some(hub) => (hub.clone(), hub.clone()),
            None => {
                tracing::info!(
                    "PYOUTREACH_HUB_URL is not set: using the customer profiles and permissions stored here"
                );
                let own = Arc::new(Standalone(pool.clone()));
                (own.clone(), own)
            }
        };
        let runner = Runner {
            pool: pool.clone(),
            clock: clock.clone(),
            profiles: profiles.clone(),
            scope: Scope::Live,
        };
        tasks.push(tokio::spawn(poll_loop(
            pool.clone(),
            "journeys",
            50,
            poll,
            stopped.clone(),
            move |n| {
                let r = runner.clone();
                async move { r.run_due(n).await }
            },
        )));
        let whatsapp = WhatsApp {
            intake: Intake {
                pool: pool.clone(),
                clock: clock.clone(),
                tag_salt: var("PYOUTREACH_PYTAGSHIELD_SALT"),
            },
            provider: meta.clone(),
            hub: hub.clone(),
            assistant_url: None,
            connect: connect.clone(),
        };
        let delivery = var("PYOUTREACH_DELIVERY_URL").map(|url| {
            let dedup = var("PYOUTREACH_DELIVERY_DEDUPLICATES").as_deref() == Some("1");
            WebhookSender::new(url, var("PYOUTREACH_DELIVERY_TOKEN"), dedup)
        });
        let outbox = Outbox {
            pool: pool.clone(),
            clock: clock.clone(),
            profiles,
            consent,
            sender: Arc::new(Senders {
                pool: pool.clone(),
                push: push_platforms(&pool, client_secret.clone(), web_push)?,
                email: Email::default(),
                whatsapp: whatsapp.clone(),
                delivery,
                tracking: tracking.clone(),
            }),
            scope: Scope::Live,
        };
        tasks.push(tokio::spawn(poll_loop(
            pool.clone(),
            "messages",
            20,
            poll,
            stopped.clone(),
            move |n| {
                let o = outbox.clone();
                async move { o.deliver_due(n).await }
            },
        )));
        let wa = whatsapp.clone();
        tasks.push(tokio::spawn(poll_loop(
            pool.clone(),
            "whatsapp-reports",
            50,
            poll,
            stopped.clone(),
            move |n| {
                let wa = wa.clone();
                async move { wa.process_due(n).await }
            },
        )));
        let wa = whatsapp.clone();
        tasks.push(tokio::spawn(poll_loop(
            pool.clone(),
            "replies",
            20,
            poll,
            stopped.clone(),
            move |n| {
                let wa = wa.clone();
                async move { wa.send_due(n).await }
            },
        )));
        let wa = whatsapp.clone();
        tasks.push(tokio::spawn(poll_loop(
            pool.clone(),
            "automatic-answers",
            10,
            poll,
            stopped.clone(),
            move |n| {
                let wa = wa.clone();
                async move { wa.answer_due(n).await }
            },
        )));
        let wa = whatsapp.clone();
        tasks.push(tokio::spawn(poll_loop(
            pool.clone(),
            "agent-questions",
            20,
            poll,
            stopped.clone(),
            move |n| {
                let wa = wa.clone();
                async move { wa.ask_agents(n).await }
            },
        )));
        let wa = whatsapp.clone();
        tasks.push(tokio::spawn(poll_loop(
            pool.clone(),
            "whatsapp-files",
            10,
            Duration::from_secs(5),
            stopped.clone(),
            move |n| {
                let wa = wa.clone();
                async move { wa.keep_files(n).await }
            },
        )));
        tasks.push(tokio::spawn(poll_loop(
            pool.clone(),
            "whatsapp-upkeep",
            i64::MAX,
            Duration::from_secs(30),
            stopped.clone(),
            move |_| {
                let wa = whatsapp.clone();
                async move { wa.upkeep().await }
            },
        )));
        let db = pool.clone();
        let hourly = Duration::from_secs(3600);
        tasks.push(tokio::spawn(poll_loop(
            pool.clone(),
            "cleanup",
            i64::MAX,
            hourly,
            stopped.clone(),
            move |_| {
                let db = db.clone();
                async move { Ok(quality::purge(&db, chrono::Utc::now()).await? as usize) }
            },
        )));
        let db = pool.clone();
        tasks.push(tokio::spawn(poll_loop(
            pool.clone(),
            "archive",
            i64::MAX,
            hourly,
            stopped.clone(),
            move |_| {
                let db = db.clone();
                async move { Ok(pyoutreach::archive::sweep_all(&db, chrono::Utc::now(), 50).await? as usize) }
            },
        )));
    }
    if let Some(keys) = keys {
        let app_pool = pool.clone();
        let app = App {
            pool,
            keys,
            hub_secret: var("PYOUTREACH_HUB_WEBHOOK_SECRET"),
            consent_secret: var("PYOUTREACH_CONSENT_SECRET"),
            dsr_secret: var("PYOUTREACH_DSR_SECRET"),
            tag_salt: var("PYOUTREACH_PYTAGSHIELD_SALT"),
            client_secret,
            push_hosts: WEB_PUSH_HOSTS.iter().map(|h| h.to_string()).collect(),
            vapid_public_key,
            standalone: hub.is_none(),
            hub: hub.clone(),
            squid: Arc::new(squid),
            tracking,
            profiles: match &hub {
                Some(hub) => hub.clone(),
                None => Arc::new(Standalone(app_pool.clone())),
            },
            email: Email::default(),
            whatsapp: meta,
            assistant_url: None,
            metrics_token: var("PYOUTREACH_METRICS_TOKEN"),
            live: Default::default(),
            connect,
        };
        let live = app.live.clone();
        let bind = var("PYOUTREACH_BIND").unwrap_or_else(|| "127.0.0.1:8088".into());
        let listener = tokio::net::TcpListener::bind(&bind)
            .await
            .with_context(|| format!("could not listen on {bind}"))?;
        tracing::info!("listening on http://{}", listener.local_addr()?);
        axum::serve(listener, router(app))
            .with_graceful_shutdown(async move {
                shutdown().await;
                live.close();
            })
            .await?;
    } else {
        shutdown().await;
    }
    tracing::info!("stopping after current work");
    stop.send(true).ok();
    for t in tasks {
        t.await?;
    }
    Ok(())
}

fn push_platforms(pool: &PgPool, secret: Option<String>, web: Option<WebPush>) -> anyhow::Result<Option<Push>> {
    let read = |name: &str| -> anyhow::Result<Option<String>> {
        var(name)
            .map(|path| std::fs::read_to_string(&path).with_context(|| format!("could not read {name} at {path}")))
            .transpose()
    };
    let need = |name: &str| var(name).with_context(|| format!("set {name}"));
    let fcm = read("PYOUTREACH_FCM_KEY_FILE")?
        .map(|f| Fcm::new(&f, None))
        .transpose()?;
    let apns = match read("PYOUTREACH_APNS_KEY_FILE")? {
        None => None,
        Some(key) => {
            let sandbox = var("PYOUTREACH_APNS_SANDBOX").as_deref() == Some("1");
            let apple = if sandbox {
                "https://api.sandbox.push.apple.com"
            } else {
                "https://api.push.apple.com"
            };
            let base = var("PYOUTREACH_APNS_URL").unwrap_or_else(|| apple.into());
            let topic = need("PYOUTREACH_APNS_TOPIC")?;
            let (key_id, team_id) = (need("PYOUTREACH_APNS_KEY_ID")?, need("PYOUTREACH_APNS_TEAM_ID")?);
            Some(Apns::new(&key, key_id, team_id, topic, base)?)
        }
    };
    if web.is_none() && fcm.is_none() && apns.is_none() {
        return Ok(None);
    }
    let mut push = Push::new(
        pool.clone(),
        secret.context("set PYOUTREACH_CLIENT_SECRET to use push")?,
    );
    (push.web, push.fcm, push.apns) = (web, fcm, apns);
    Ok(Some(push))
}

/// How often each kind of work notes that it is alive.
const HEARTBEAT: Duration = Duration::from_secs(15);

async fn poll_loop<F, Fut>(
    pool: PgPool,
    what: &str,
    batch: i64,
    poll: Duration,
    mut stopped: watch::Receiver<bool>,
    work: F,
) where
    F: Fn(i64) -> Fut,
    Fut: Future<Output = pyoutreach::Result<usize>>,
{
    let mut beaten: Option<std::time::Instant> = None;
    while !*stopped.borrow() {
        let done = work(batch).await;
        if done.is_err() || beaten.is_none_or(|t| t.elapsed() >= HEARTBEAT) {
            let error = done.as_ref().err().map(|e| e.to_string());
            match pyoutreach::metrics::beat(&pool, what, error.as_deref(), chrono::Utc::now()).await {
                Ok(()) => beaten = error.is_none().then(std::time::Instant::now),
                Err(e) => tracing::warn!(error = %e, "could not note that the {what} worker is alive"),
            }
        }
        let busy = match done {
            Ok(n) => n as i64 == batch,
            Err(e) => {
                tracing::error!(error = %e, "{what} worker error");
                false
            }
        };
        if !busy {
            tokio::select! {
                _ = tokio::time::sleep(poll) => {}
                _ = stopped.changed() => {}
            }
        }
    }
}

async fn shutdown() {
    let interrupt = async {
        tokio::signal::ctrl_c().await.ok();
    };
    #[cfg(unix)]
    {
        let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("SIGTERM handler can be installed");
        tokio::select! { _ = interrupt => {}, _ = term.recv() => {} }
    }
    #[cfg(not(unix))]
    interrupt.await;
}
