//! Connecting a number on a page, without copying ids and tokens. The operator
//! has one Meta app for all tenants; an administrator makes a link, and
//! whoever owns the number opens it, signs in at Meta and chooses the number.
//! This is the one case in which a token is kept in the database, encrypted
//! (see `vault`).

use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use uuid::Uuid;

use super::accounts::{self, Account, Config, Place, Save};
use super::Provider;
use crate::{audit, vault, Error, Result};

/// The operator's Meta app.
#[derive(Clone)]
pub struct Platform {
    pub app_id: String,
    pub app_secret: String,
    /// Of the login for business, made in Meta's app dashboard.
    pub config_id: String,
    pub verify_token: String,
}

impl Platform {
    /// `None`: not set up. An error: only half of it.
    pub fn read() -> Result<Option<Platform>, String> {
        let names = ["APP_ID", "APP_SECRET", "CONFIG_ID", "VERIFY_TOKEN"].map(|n| format!("PYOUTREACH_META_{n}"));
        let found = names
            .each_ref()
            .map(|n| std::env::var(n).ok().filter(|v| !v.is_empty()));
        if found.iter().all(Option::is_none) {
            return Ok(None);
        }
        if let Some(i) = found.iter().position(Option::is_none) {
            return Err(format!("set {} too", names[i]));
        }
        let [app_id, app_secret, config_id, verify_token] = found.map(Option::unwrap_or_default);
        if ![&app_id, &config_id]
            .iter()
            .all(|v| v.chars().all(|c| c.is_ascii_digit()))
        {
            return Err("PYOUTREACH_META_APP_ID and PYOUTREACH_META_CONFIG_ID are numbers".into());
        }
        vault::check()?;
        Ok(Some(Platform {
            app_id,
            app_secret,
            config_id,
            verify_token,
        }))
    }

    pub fn need() -> Result<Platform> {
        Platform::read().map_err(Error::Conflict)?.ok_or_else(|| {
            Error::Conflict(
                "connecting on a page is not set up on this server: it needs PYOUTREACH_META_APP_ID and the settings next to it".into(),
            )
        })
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NewLink {
    /// One more number, instead of the main one.
    #[serde(default)]
    pub another: bool,
    /// The number stays in the WhatsApp Business app on a phone as well.
    #[serde(default)]
    pub phone_app: bool,
    #[serde(default = "day")]
    pub hours: i64,
    /// The rest of the settings, such as `country_code`.
    #[serde(default)]
    pub settings: Config,
}
fn day() -> i64 {
    24
}

#[derive(Debug, Serialize)]
pub struct Link {
    pub url: String,
    pub expires_at: DateTime<Utc>,
}

#[derive(sqlx::FromRow)]
struct Open {
    tenant_id: Uuid,
    another: bool,
    phone_app: bool,
    #[sqlx(json)]
    settings: Config,
    created_by: String,
}

fn hash(token: &str) -> Vec<u8> {
    Sha256::digest(token).to_vec()
}

/// A link that works once. Making another one ends those made before.
pub async fn link(
    pool: &PgPool,
    base: &str,
    tenant: Uuid,
    n: &NewLink,
    actor: &str,
    now: DateTime<Utc>,
) -> Result<Link> {
    Platform::need()?;
    if !(1..=168).contains(&n.hours) {
        return Err(Error::Invalid("the link lasts 1 to 168 hours".into()));
    }
    let named = &n.settings;
    if named.token_env.is_some() || named.app_secret_env.is_some() || named.verify_token_env.is_some() {
        return Err(Error::Invalid(
            "the link brings its own token: leave out token_env, app_secret_env and verify_token_env".into(),
        ));
    }
    n.settings.check(tenant).map_err(Error::Invalid)?;
    let (token, expires) = (vault::random(), now + Duration::hours(n.hours));
    let mut tx = pool.begin().await?;
    sqlx::query("DELETE FROM signup_links WHERE tenant_id=$1 OR expires_at < $2")
        .bind(tenant)
        .bind(now)
        .execute(&mut *tx)
        .await?;
    sqlx::query("INSERT INTO signup_links VALUES ($1,$2,$3,$4,$5,$6,$7)")
        .bind(hash(&token))
        .bind(tenant)
        .bind(n.another)
        .bind(n.phone_app)
        .bind(json!(n.settings))
        .bind(actor)
        .bind(expires)
        .execute(&mut *tx)
        .await?;
    let detail = json!({"another": n.another, "phone_app": n.phone_app, "expires_at": expires});
    audit(&mut tx, now, tenant, actor, "whatsapp.signup_link", "whatsapp", detail).await?;
    tx.commit().await?;
    Ok(Link {
        url: format!("{base}/v1/connect/whatsapp/{token}"),
        expires_at: expires,
    })
}

async fn find(db: &mut sqlx::PgConnection, token: &str, now: DateTime<Utc>) -> Result<Open> {
    // Locked, so that only one of two answers can use it.
    sqlx::query_as(
        "SELECT tenant_id, another, phone_app, settings, created_by FROM signup_links WHERE token_hash=$1 AND expires_at > $2 FOR UPDATE",
    )
    .bind(hash(token))
    .bind(now)
    .fetch_optional(db)
    .await?
    .ok_or(Error::NotFound("link: it was used, has expired, or was replaced by a newer one"))
}

/// The page, and the nonce that lets only its own scripts run.
pub async fn page(pool: &PgPool, version: &str, token: &str, now: DateTime<Utc>) -> Result<(String, String)> {
    let platform = Platform::need()?;
    let mut tx = pool.begin().await?;
    let open = find(&mut tx, token, now).await?;
    let nonce = vault::random();
    let settings = json!({"app_id": platform.app_id, "config_id": platform.config_id, "version": version, "phone_app": open.phone_app});
    let html = include_str!("connect.html")
        .replace("NONCE", &nonce)
        .replace("SETTINGS", &settings.to_string().replace('<', "\\u003c"));
    Ok((html, nonce))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Chosen {
    pub code: String,
    pub waba_id: String,
    pub phone_number_id: Option<String>,
}

fn purpose(tenant: Uuid, number: &str) -> String {
    format!("whatsapp {tenant} {number}")
}

/// The token of a number that was connected on a page.
pub(crate) fn token(account: &Account, sealed: &str) -> Result<String, String> {
    vault::open(&purpose(account.tenant_id, &account.phone_number_id), sealed)
}

/// What the page sends once Meta is done. Nothing it says is believed: the
/// token must open the business account, and the number must be in it.
pub async fn finish(
    pool: &PgPool,
    provider: &dyn Provider,
    base: &str,
    link: &str,
    c: &Chosen,
    now: DateTime<Utc>,
) -> Result<Value> {
    let platform = Platform::need()?;
    let mut tx = pool.begin().await?;
    let open = find(&mut tx, link, now).await?;
    let digits = |s: &str| !s.is_empty() && s.len() <= 32 && s.chars().all(|c| c.is_ascii_digit());
    if !digits(&c.waba_id) || c.phone_number_id.as_deref().is_some_and(|n| !digits(n)) || c.code.len() > 4096 {
        return Err(Error::Invalid("Meta's answer is not complete: try again".into()));
    }
    let failed = |what: &str, f: super::Failure| Error::Conflict(format!("{what}: {f}"));
    let token = provider
        .trade(&platform, &c.code)
        .await
        .map_err(|f| failed("Meta did not confirm the sign-in", f))?;
    let tenant = open.tenant_id;
    let seal = |number: &str| vault::seal(&purpose(tenant, number), &token).map_err(Error::Conflict);
    let account = |number: &str| -> Result<Account> {
        Ok(Account::new(
            tenant,
            number,
            &c.waba_id,
            open.settings.clone(),
            Some(seal(number)?),
        ))
    };
    // Any number does here: only the token and the business account count.
    let there = provider
        .numbers(&account(c.phone_number_id.as_deref().unwrap_or("0"))?)
        .await
        .map_err(|f| failed("Meta does not show the business account's numbers", f))?;
    let number = match (&c.phone_number_id, there.as_slice()) {
        (Some(n), all) if all.contains(n) => n.clone(),
        (None, [only]) => only.clone(),
        (None, [_, _, ..]) => {
            return Err(Error::Conflict(
                "Meta did not say which of the numbers was chosen: try again and choose one".into(),
            ))
        }
        _ => return Err(Error::Conflict("this number is not in the business account".into())),
    };
    let taken: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM whatsapp_accounts WHERE phone_number_id=$1 AND tenant_id<>$2)",
    )
    .bind(&number)
    .bind(tenant)
    .fetch_one(&mut *tx)
    .await?;
    if taken {
        return Err(Error::Conflict(
            "this phone number is already set up for another tenant".into(),
        ));
    }
    // A number in the phone app is registered already.
    let pin = (!open.phone_app).then(vault::pin);
    let callback = format!("{base}/v1/webhooks/whatsapp/{tenant}");
    let new = account(&number)?;
    provider
        .join(&new, &callback, &platform.verify_token, pin.as_deref())
        .await
        .map_err(|f| failed("Meta did not connect the number", f))?;
    let save = Save {
        phone_number_id: number.clone(),
        waba_id: c.waba_id.clone(),
        config: open.settings,
        sealed: new.token_sealed,
    };
    let first = accounts::get(pool, tenant).await?.is_none();
    let place = if open.another && !first {
        Place::Another
    } else {
        Place::Main
    };
    let actor = format!("{} (by link)", open.created_by);
    accounts::save(pool, tenant, &save, place, &actor, now).await?;
    sqlx::query("DELETE FROM signup_links WHERE token_hash=$1")
        .bind(hash(link))
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    let saved = accounts::check(pool, provider, tenant, Some(&number), now).await?;
    Ok(json!({"phone": saved.display_phone, "status": saved.status, "pin": pin}))
}
