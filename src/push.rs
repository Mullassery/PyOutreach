//! Push notifications to web, Android and iOS.
//!
//! The SDKs register a device with a short-lived token that the customer's
//! own backend requests, so no API key is ever inside an app. A push goes to
//! every active device the customer has, straight to the platform's service
//! (Web Push, FCM, APNs), and each device's answer is recorded. "Accepted"
//! means the platform took it; only the SDK's receipt shows it was displayed.

use std::time::Duration as StdDuration;

use aes_gcm::aead::{Aead, KeyInit};
use aes_gcm::{Aes128Gcm, Nonce};
use anyhow::{anyhow, bail, Context as _};
use async_trait::async_trait;
use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
use base64::Engine;
use chrono::{DateTime, Duration, Utc};
use futures::future::join_all;
use hkdf::Hkdf;
use hmac::{Hmac, Mac};
use p256::ecdsa::signature::Signer;
use p256::ecdsa::{Signature, SigningKey};
use p256::elliptic_curve::sec1::ToEncodedPoint;
use p256::pkcs8::DecodePrivateKey;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use tokio::sync::Mutex;
use uuid::Uuid;

use crate::esp::{self, Email};
use crate::intake::{lock_known, Event, Intake};
use crate::outbox::{ChannelSender, Message, SendError, MAX_UNANSWERED};
use crate::{Error, Result};

const CLIENT_TOKEN_SECONDS: i64 = 3600;
/// The longest Google keeps a push for a phone that is off.
const LONGEST_KEPT_SECONDS: i64 = 28 * 86_400;

/// A phone that is off gets the push while the message is not too old.
fn time_to_live(m: &Message) -> i64 {
    (m.expires_at - Utc::now())
        .num_seconds()
        .clamp(3600, LONGEST_KEPT_SECONDS)
}

// ---- Tokens for the SDKs ----

#[derive(Debug, Serialize, Deserialize)]
pub struct ClientToken {
    #[serde(rename = "t")]
    pub tenant: Uuid,
    #[serde(rename = "c")]
    pub customer: String,
    #[serde(rename = "x")]
    expires: i64,
}

fn mac(secret: &str, purpose: &str, text: &str) -> Hmac<Sha256> {
    let mut m = <Hmac<Sha256> as Mac>::new_from_slice(secret.as_bytes()).expect("HMAC accepts any key length");
    m.update(format!("{purpose}:{text}").as_bytes());
    m
}

pub(crate) fn seal(secret: &str, purpose: &str, text: &str) -> String {
    format!(
        "{text}.{}",
        B64.encode(mac(secret, purpose, text).finalize().into_bytes())
    )
}

pub(crate) fn open<'a>(secret: &str, purpose: &str, token: &'a str) -> Option<&'a str> {
    let (text, sum) = token.rsplit_once('.')?;
    mac(secret, purpose, text).verify_slice(&B64.decode(sum).ok()?).ok()?;
    Some(text)
}

/// For the customer's backend to hand to its own signed-in user.
pub fn client_token(secret: &str, tenant: Uuid, customer: &str) -> (String, DateTime<Utc>) {
    let expires = Utc::now() + Duration::seconds(CLIENT_TOKEN_SECONDS);
    let claims = ClientToken {
        tenant,
        customer: customer.into(),
        expires: expires.timestamp(),
    };
    (seal(secret, "client", &B64.encode(json!(claims).to_string())), expires)
}

pub fn read_client_token(secret: &str, token: &str) -> Option<ClientToken> {
    let claims: ClientToken = serde_json::from_slice(&B64.decode(open(secret, "client", token)?).ok()?).ok()?;
    (claims.expires > Utc::now().timestamp()).then_some(claims)
}

// ---- Devices ----

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, sqlx::Type)]
#[serde(rename_all = "snake_case")]
#[sqlx(type_name = "text", rename_all = "snake_case")]
pub enum Platform {
    Web,
    Android,
    Ios,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WebKeys {
    pub p256dh: String,
    pub auth: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Registration {
    pub platform: Platform,
    /// FCM token, APNs token in hex, or the web push endpoint.
    pub token: String,
    pub keys: Option<WebKeys>,
}

#[derive(Debug, Serialize, sqlx::FromRow)]
pub struct Device {
    pub id: Uuid,
    pub platform: Platform,
    pub created_at: DateTime<Utc>,
    pub last_seen_at: DateTime<Utc>,
    pub disabled_at: Option<DateTime<Utc>>,
}
const DEVICE_COLS: &str = "id, platform, created_at, last_seen_at, disabled_at";

/// Registering a token again moves it to whoever is signed in now, so a
/// shared phone stops receiving the previous person's notifications.
pub async fn register(pool: &PgPool, hosts: &[String], who: &ClientToken, r: &Registration) -> Result<Device> {
    let bad = |m: &str| Err(Error::Invalid(m.into()));
    if r.token.is_empty() || r.token.len() > 4096 {
        return bad("the device token must be 1 to 4096 characters");
    }
    match (r.platform, &r.keys) {
        (Platform::Web, None) => return bad("a web subscription needs its keys"),
        (Platform::Web, Some(k)) => {
            // The server will POST to this address, so it must be a real push service.
            if !allowed_endpoint(&r.token, hosts) {
                return bad("the subscription endpoint is not a known browser push service");
            }
            if decode_keys(k).is_err() {
                return bad("the subscription keys are not valid");
            }
        }
        (Platform::Ios, _) if !r.token.bytes().all(|b| b.is_ascii_hexdigit()) => {
            return bad("an APNs token must be hexadecimal")
        }
        _ => {}
    }
    let (mut tx, customer) = lock_known(pool, who.tenant, &who.customer).await?;
    let d = sqlx::query_as(&format!(
        "INSERT INTO devices (id, tenant_id, customer_id, platform, token, keys, created_at, last_seen_at)
         VALUES ($1,$2,$3,$4,$5,$6,$7,$7) ON CONFLICT (tenant_id, platform, token)
         DO UPDATE SET customer_id=$3, keys=$6, last_seen_at=$7, disabled_at=NULL RETURNING {DEVICE_COLS}"
    ))
    .bind(Uuid::new_v4())
    .bind(who.tenant)
    .bind(customer)
    .bind(r.platform)
    .bind(&r.token)
    .bind(r.keys.as_ref().map(|k| json!(k)))
    .bind(Utc::now())
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(d)
}

/// On sign-out.
pub async fn unregister(pool: &PgPool, who: &ClientToken, platform: Platform, token: &str) -> Result<()> {
    sqlx::query(
        "UPDATE devices SET disabled_at=now() WHERE tenant_id=$1 AND platform=$2 AND token=$3 AND disabled_at IS NULL",
    )
    .bind(who.tenant)
    .bind(platform)
    .bind(token)
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn devices(pool: &PgPool, tenant: Uuid, customer: &str) -> Result<Vec<Device>> {
    Ok(sqlx::query_as(&format!(
        "SELECT {DEVICE_COLS} FROM devices WHERE tenant_id=$1 AND customer_id=$2 ORDER BY created_at"
    ))
    .bind(tenant)
    .bind(customer)
    .fetch_all(pool)
    .await?)
}

#[derive(Debug, Serialize, sqlx::FromRow)]
pub struct Delivery {
    pub message_id: Uuid,
    pub device_id: Uuid,
    pub platform: Platform,
    pub status: String,
    pub detail: Option<String>,
    pub updated_at: DateTime<Utc>,
    /// Reported by the SDK on the device.
    pub displayed_at: Option<DateTime<Utc>>,
    pub clicked_at: Option<DateTime<Utc>>,
}

pub async fn deliveries(pool: &PgPool, execution: Uuid) -> Result<Vec<Delivery>> {
    Ok(sqlx::query_as(
        "SELECT p.message_id, p.device_id, d.platform, p.status, p.detail, p.updated_at, p.displayed_at, p.clicked_at
         FROM push_deliveries p JOIN outbox_messages m ON m.id=p.message_id JOIN devices d ON d.id=p.device_id
         WHERE m.execution_id=$1 ORDER BY m.step_no, d.created_at",
    )
    .bind(execution)
    .fetch_all(pool)
    .await?)
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Receipt {
    /// Arrived inside the push, so only the device that got it can report it.
    pub receipt: String,
    pub kind: ReceiptKind,
}
#[derive(Debug, Clone, Copy, PartialEq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReceiptKind {
    Displayed,
    Clicked,
}

/// Records it and raises `push.displayed` or `push.clicked`, which a journey
/// can wait for like any other event.
pub async fn receipt(intake: &Intake, secret: &str, r: &Receipt) -> Result<()> {
    let not_ours = || Error::Invalid("the receipt is not valid".into());
    let ids = open(secret, "receipt", &r.receipt).ok_or_else(not_ours)?;
    let (message, device) = ids.split_once('/').ok_or_else(not_ours)?;
    let (message, device) = (
        Uuid::parse_str(message).map_err(|_| not_ours())?,
        Uuid::parse_str(device).map_err(|_| not_ours())?,
    );
    let (kind, column) = match r.kind {
        ReceiptKind::Displayed => ("push.displayed", "displayed_at"),
        ReceiptKind::Clicked => ("push.clicked", "clicked_at"),
    };
    let now = intake.clock.now();
    // The receipt can overtake our own note that the platform accepted it.
    let found: Option<(Uuid, String, String, Uuid)> = sqlx::query_as(&format!(
        "WITH m AS (SELECT o.*, e.journey_id FROM outbox_messages o JOIN executions e ON e.id=o.execution_id
                    JOIN devices d ON d.id=$2 AND d.tenant_id=o.tenant_id WHERE o.id=$1),
         w AS (INSERT INTO push_deliveries (message_id, device_id, status, updated_at, {column}) SELECT id, $2, 'accepted', $3, $3 FROM m
               ON CONFLICT (message_id, device_id) DO UPDATE SET {column}=COALESCE(push_deliveries.{column}, $3), status='accepted')
         SELECT tenant_id, customer_id, node_id, journey_id FROM m"
    ))
    .bind(message)
    .bind(device)
    .bind(now)
    .fetch_optional(&intake.pool)
    .await?;
    // Erased since: nothing to record, and nothing the device can do about it.
    let Some((tenant, customer_id, node, journey)) = found else {
        return Ok(());
    };
    // The same receipt always makes the same event id, so repeats are ignored.
    let digest = Sha256::digest(format!("{kind}:{ids}"));
    let event = Event {
        event_id: uuid::Builder::from_custom_bytes(digest[..16].try_into().expect("16 bytes")).into_uuid(),
        event_type: kind.into(),
        customer_id,
        occurred_at: now,
        data: json!({"message_id": message, "journey_id": journey, "node_id": node}),
        batch_id: None,
    };
    intake.event(tenant, event).await?;
    Ok(())
}

// ---- Platforms ----

fn http() -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(StdDuration::from_secs(15))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .expect("fixed client configuration is valid")
}

fn es256(key: &SigningKey, header: Value, claims: Value) -> String {
    let body = format!("{}.{}", B64.encode(header.to_string()), B64.encode(claims.to_string()));
    let signature: Signature = key.sign(body.as_bytes());
    format!("{body}.{}", B64.encode(signature.to_bytes()))
}

pub const WEB_PUSH_HOSTS: [&str; 4] = [
    "fcm.googleapis.com",
    ".push.services.mozilla.com",
    ".notify.windows.com",
    ".push.apple.com",
];

/// A leading dot allows any subdomain.
fn allowed_endpoint(endpoint: &str, hosts: &[String]) -> bool {
    reqwest::Url::parse(endpoint).is_ok_and(|u| {
        let host = u.host_str().unwrap_or_default();
        u.scheme() == "https"
            && u.port().is_none()
            && u.username().is_empty()
            && hosts.iter().any(|h| {
                if h.starts_with('.') {
                    host.ends_with(h)
                } else {
                    host == h
                }
            })
    })
}

pub struct WebPush {
    key: SigningKey,
    /// `mailto:` or `https:` contact, which the browser vendors require.
    subject: String,
}

impl WebPush {
    pub fn new(private_key: &str, subject: String) -> anyhow::Result<Self> {
        anyhow::ensure!(
            subject.starts_with("mailto:") || subject.starts_with("https://"),
            "the VAPID subject must start with mailto: or https://"
        );
        let key =
            SigningKey::from_slice(&B64.decode(private_key.trim())?).context("the VAPID private key is not valid")?;
        Ok(Self { key, subject })
    }

    /// `applicationServerKey` for the browser.
    pub fn public_key(&self) -> String {
        B64.encode(self.key.verifying_key().to_encoded_point(false).as_bytes())
    }
}

/// `(private, public)`.
pub fn new_vapid_keys() -> (String, String) {
    let key = SigningKey::random(&mut p256::elliptic_curve::rand_core::OsRng);
    let public = key.verifying_key().to_encoded_point(false);
    (B64.encode(key.to_bytes()), B64.encode(public.as_bytes()))
}

fn decode_keys(k: &WebKeys) -> anyhow::Result<(p256::PublicKey, Vec<u8>)> {
    let key = p256::PublicKey::from_sec1_bytes(&B64.decode(k.p256dh.trim_end_matches('='))?)?;
    let auth = B64.decode(k.auth.trim_end_matches('='))?;
    anyhow::ensure!(auth.len() == 16, "the auth secret must be 16 bytes");
    Ok((key, auth))
}

/// RFC 8291: only the subscribed browser can read the result.
fn encrypt(keys: &WebKeys, server: &p256::SecretKey, salt: [u8; 16], plain: &[u8]) -> anyhow::Result<Vec<u8>> {
    let (browser, auth) = decode_keys(keys)?;
    let shared = p256::ecdh::diffie_hellman(server.to_nonzero_scalar(), browser.as_affine());
    let server_public = server.public_key().to_encoded_point(false);
    let expand = |h: &Hkdf<Sha256>, info: &[u8], n: usize| {
        let mut out = vec![0; n];
        h.expand(info, &mut out)
            .map(|_| out)
            .map_err(|_| anyhow!("key derivation failed"))
    };
    let info = [
        b"WebPush: info\0",
        browser.to_encoded_point(false).as_bytes(),
        server_public.as_bytes(),
    ]
    .concat();
    let secret = expand(&Hkdf::new(Some(&auth), shared.raw_secret_bytes()), &info, 32)?;
    let derive = Hkdf::new(Some(&salt), &secret);
    let key = expand(&derive, b"Content-Encoding: aes128gcm\0", 16)?;
    let nonce = expand(&derive, b"Content-Encoding: nonce\0", 12)?;
    let sealed = Aes128Gcm::new_from_slice(&key)?
        .encrypt(Nonce::from_slice(&nonce), [plain, &[2]].concat().as_slice())
        .map_err(|_| anyhow!("encryption failed"))?;
    Ok([
        &salt[..],
        &4096u32.to_be_bytes(),
        &[65],
        server_public.as_bytes(),
        &sealed,
    ]
    .concat())
}

#[derive(Deserialize)]
struct ServiceAccount {
    project_id: String,
    client_email: String,
    private_key: String,
    token_uri: String,
}

pub struct Fcm {
    account: ServiceAccount,
    key: jsonwebtoken::EncodingKey,
    base: String,
    access: Mutex<Option<(String, DateTime<Utc>)>>,
}

impl Fcm {
    /// `account` is the JSON key file from the Firebase console.
    pub fn new(account: &str, base: Option<String>) -> anyhow::Result<Self> {
        let account: ServiceAccount = serde_json::from_str(account).context("not a Firebase service account file")?;
        Ok(Self {
            key: jsonwebtoken::EncodingKey::from_rsa_pem(account.private_key.as_bytes())?,
            account,
            base: base.unwrap_or_else(|| "https://fcm.googleapis.com".into()),
            access: Mutex::new(None),
        })
    }

    async fn access_token(&self, http: &reqwest::Client) -> anyhow::Result<String> {
        // Held across the request, so parallel sends share one refresh.
        let mut cached = self.access.lock().await;
        let now = Utc::now();
        if let Some((token, until)) = &*cached {
            if *until > now {
                return Ok(token.clone());
            }
        }
        let claims = json!({"iss": self.account.client_email, "aud": self.account.token_uri, "iat": now.timestamp(),
            "exp": now.timestamp() + 3600, "scope": "https://www.googleapis.com/auth/firebase.messaging"});
        let assertion = jsonwebtoken::encode(
            &jsonwebtoken::Header::new(jsonwebtoken::Algorithm::RS256),
            &claims,
            &self.key,
        )?;
        #[derive(Deserialize)]
        struct Grant {
            access_token: String,
            expires_in: i64,
        }
        let grant: Grant = http
            .post(&self.account.token_uri)
            .form(&[
                ("grant_type", "urn:ietf:params:oauth:grant-type:jwt-bearer"),
                ("assertion", &assertion),
            ])
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        *cached = Some((
            grant.access_token.clone(),
            now + Duration::seconds(grant.expires_in - 120),
        ));
        Ok(grant.access_token)
    }
}

pub struct Apns {
    key: SigningKey,
    key_id: String,
    team_id: String,
    /// The app's bundle id.
    topic: String,
    base: String,
    /// Apple rejects tokens renewed more often than every 20 minutes.
    token: Mutex<Option<(String, DateTime<Utc>)>>,
}

impl Apns {
    pub fn new(p8: &str, key_id: String, team_id: String, topic: String, base: String) -> anyhow::Result<Self> {
        Ok(Self {
            key: SigningKey::from_pkcs8_pem(p8).map_err(|e| anyhow!("the APNs .p8 key is not valid: {e}"))?,
            key_id,
            team_id,
            topic,
            base,
            token: Mutex::new(None),
        })
    }

    async fn provider_token(&self) -> String {
        let mut cached = self.token.lock().await;
        let now = Utc::now();
        if let Some((t, until)) = &*cached {
            if *until > now {
                return t.clone();
            }
        }
        let token = es256(
            &self.key,
            json!({"alg": "ES256", "kid": self.key_id}),
            json!({"iss": self.team_id, "iat": now.timestamp()}),
        );
        *cached = Some((token.clone(), now + Duration::minutes(40)));
        token
    }
}

// ---- Sending ----

pub struct Push {
    pub pool: PgPool,
    pub http: reqwest::Client,
    /// Signs receipts and SDK tokens.
    pub secret: String,
    pub web: Option<WebPush>,
    pub fcm: Option<Fcm>,
    pub apns: Option<Apns>,
}

enum Answer {
    Accepted(Option<String>),
    /// The app was removed or the browser unsubscribed.
    Gone(String),
    Rejected(String),
    Retry(String),
    Unknown(String),
}

#[derive(sqlx::FromRow)]
struct Target {
    id: Uuid,
    platform: Platform,
    token: String,
    keys: Option<Value>,
}

impl Push {
    pub fn new(pool: PgPool, secret: String) -> Self {
        Push {
            pool,
            http: http(),
            secret,
            web: None,
            fcm: None,
            apns: None,
        }
    }

    async fn to_device(&self, m: &Message, d: &Target) -> Answer {
        let receipt = seal(&self.secret, "receipt", &format!("{}/{}", m.id, d.id));
        let content = m.content.as_ref();
        let (title, body, link) = (
            content.and_then(|c| c.subject.as_deref()).unwrap_or_default(),
            content.map(|c| c.body.as_str()).unwrap_or_default(),
            content.and_then(|c| c.link.as_deref()).unwrap_or_default(),
        );
        // FCM data values must all be strings, so every platform gets that.
        let data = json!({"title": title, "body": body, "link": link, "message_id": m.id, "receipt": receipt});
        let request = match d.platform {
            Platform::Web => self.web_request(m, d, &data),
            Platform::Android => self.fcm_request(m, d, &data).await,
            Platform::Ios => self.apns_request(m, d, title, body, &data).await,
        };
        let request = match request {
            Ok(Some(r)) => r,
            Ok(None) => return Answer::Rejected("this platform is not configured".into()),
            Err(e) => return Answer::Retry(format!("{e:#}")),
        };
        let response = match request.send().await {
            Ok(r) => r,
            Err(e) if e.is_connect() || e.is_builder() => return Answer::Retry(e.without_url().to_string()),
            Err(e) => return Answer::Unknown(e.without_url().to_string()),
        };
        let status = response.status().as_u16();
        let reference = ["apns-id", "location"]
            .iter()
            .find_map(|h| response.headers().get(*h)?.to_str().ok().map(String::from));
        let text: String = response.text().await.unwrap_or_default().chars().take(500).collect();
        if (200..300).contains(&status) {
            let name = serde_json::from_str::<Value>(&text)
                .ok()
                .and_then(|v| v["name"].as_str().map(String::from));
            return Answer::Accepted(name.or(reference));
        }
        let gone = match d.platform {
            Platform::Web => status == 404 || status == 410,
            Platform::Android => text.contains("UNREGISTERED"),
            Platform::Ios => {
                status == 410 || text.contains("BadDeviceToken") || text.contains("DeviceTokenNotForTopic")
            }
        };
        let why = format!("HTTP {status}: {text}");
        match status {
            _ if gone => Answer::Gone(why),
            // Bad credentials are ours to fix; the message itself is fine.
            401 | 403 | 429 | 503 => Answer::Retry(why),
            500..=599 => Answer::Unknown(why),
            _ => Answer::Rejected(why),
        }
    }

    fn web_request(&self, m: &Message, d: &Target, data: &Value) -> anyhow::Result<Option<reqwest::RequestBuilder>> {
        let Some(web) = &self.web else { return Ok(None) };
        let keys: WebKeys = serde_json::from_value(d.keys.clone().unwrap_or_default())?;
        let origin = reqwest::Url::parse(&d.token)?.origin().ascii_serialization();
        let claims = json!({"aud": origin, "exp": Utc::now().timestamp() + 12 * 3600, "sub": web.subject});
        let jwt = es256(&web.key, json!({"typ": "JWT", "alg": "ES256"}), claims);
        let server = p256::SecretKey::random(&mut p256::elliptic_curve::rand_core::OsRng);
        let body = encrypt(&keys, &server, *Uuid::new_v4().as_bytes(), data.to_string().as_bytes())?;
        if body.len() > 4096 {
            bail!("the push is too large: {} bytes, the limit is 4096", body.len());
        }
        Ok(Some(
            self.http
                .post(&d.token)
                .header("authorization", format!("vapid t={jwt}, k={}", web.public_key()))
                .header("content-encoding", "aes128gcm")
                .header("ttl", time_to_live(m))
                // A repeat replaces one that still waits.
                .header("topic", m.id.simple().to_string())
                .body(body),
        ))
    }

    async fn fcm_request(
        &self,
        m: &Message,
        d: &Target,
        data: &Value,
    ) -> anyhow::Result<Option<reqwest::RequestBuilder>> {
        let Some(fcm) = &self.fcm else { return Ok(None) };
        let access = fcm.access_token(&self.http).await.context("could not sign in to FCM")?;
        // Data only: the SDK shows it, so it can report that it was shown.
        let body = json!({"message": {"token": d.token, "data": data,
            "android": {"priority": "HIGH", "ttl": format!("{}s", time_to_live(m))}}});
        let url = format!("{}/v1/projects/{}/messages:send", fcm.base, fcm.account.project_id);
        Ok(Some(self.http.post(url).bearer_auth(access).json(&body)))
    }

    async fn apns_request(
        &self,
        m: &Message,
        d: &Target,
        title: &str,
        body: &str,
        data: &Value,
    ) -> anyhow::Result<Option<reqwest::RequestBuilder>> {
        let Some(apns) = &self.apns else { return Ok(None) };
        let payload = json!({
            "aps": {"alert": {"title": title, "body": body}, "sound": "default", "mutable-content": 1},
            "pyoutreach": data,
        });
        Ok(Some(
            self.http
                .post(format!("{}/3/device/{}", apns.base, d.token))
                .bearer_auth(apns.provider_token().await)
                .header("apns-topic", &apns.topic)
                .header("apns-push-type", "alert")
                .header("apns-priority", "10")
                // A repeat replaces the first instead of showing twice.
                .header("apns-collapse-id", m.id.to_string())
                .header("apns-expiration", Utc::now().timestamp() + time_to_live(m))
                .json(&payload),
        ))
    }

    async fn note(&self, m: &Message, d: &Target, answer: &Answer) -> Result<(), sqlx::Error> {
        let (status, detail) = match answer {
            Answer::Accepted(r) => ("accepted", r.clone()),
            Answer::Gone(e) | Answer::Rejected(e) => ("rejected", Some(e.clone())),
            Answer::Retry(e) => ("retry", Some(e.clone())),
            Answer::Unknown(e) => ("unknown", Some(e.clone())),
        };
        sqlx::query(
            "INSERT INTO push_deliveries (message_id, device_id, status, detail, updated_at) VALUES ($1,$2,$3,$4,now())
             ON CONFLICT (message_id, device_id) DO UPDATE SET detail=$4, updated_at=now(),
                status=CASE WHEN push_deliveries.displayed_at IS NULL THEN $3 ELSE push_deliveries.status END",
        )
        .bind(m.id)
        .bind(d.id)
        .bind(status)
        .bind(detail)
        .execute(&self.pool)
        .await?;
        if matches!(answer, Answer::Gone(_)) {
            sqlx::query("UPDATE devices SET disabled_at=now() WHERE id=$1")
                .bind(d.id)
                .execute(&self.pool)
                .await?;
        }
        Ok(())
    }
}

#[async_trait]
impl ChannelSender for Push {
    async fn send(&self, m: &Message) -> Result<Option<String>, SendError> {
        let db = |e: sqlx::Error| SendError::NotAccepted(e.to_string());
        // On a retry, devices that already answered are left alone.
        let targets: Vec<Target> = sqlx::query_as(
            "SELECT d.id, d.platform, d.token, d.keys FROM devices d LEFT JOIN push_deliveries p ON p.device_id=d.id AND p.message_id=$3
             WHERE d.tenant_id=$1 AND d.customer_id=$2 AND d.disabled_at IS NULL AND (p.status IS NULL OR p.status IN ('retry','unknown'))",
        )
        .bind(m.tenant_id)
        .bind(&m.customer_id)
        .bind(m.id)
        .fetch_all(&self.pool)
        .await
        .map_err(db)?;
        let mut accepted: i64 =
            sqlx::query_scalar("SELECT count(*) FROM push_deliveries WHERE message_id=$1 AND status='accepted'")
                .bind(m.id)
                .fetch_one(&self.pool)
                .await
                .map_err(db)?;
        if targets.is_empty() && accepted == 0 {
            return Err(SendError::Rejected("the customer has no reachable device".into()));
        }
        let answers = join_all(targets.iter().map(|d| async move {
            let answer = self.to_device(m, d).await;
            if let Err(e) = self.note(m, d, &answer).await {
                tracing::error!(message = %m.id, device = %d.id, error = %e, "could not record the platform's answer");
            }
            answer
        }))
        .await;
        let (mut retry, mut unknown, mut rejected) = (None, None, None);
        for a in answers {
            match a {
                Answer::Accepted(_) => accepted += 1,
                Answer::Retry(e) => retry = Some(e),
                Answer::Unknown(e) => unknown = Some(e),
                Answer::Gone(e) | Answer::Rejected(e) => rejected = Some(e),
            }
        }
        // One device is enough: the person has been reached. The others get a
        // few more tries.
        let again = m.attempts + 1 < MAX_UNANSWERED;
        match (accepted, retry, unknown, rejected) {
            (1.., Some(e), ..) | (1.., _, Some(e), _) if again => Err(SendError::NotAccepted(format!(
                "{accepted} device(s) reached, others not yet: {e}"
            ))),
            (1.., ..) => Ok(Some(format!("{accepted} device(s)"))),
            (_, _, Some(e), _) => Err(SendError::NoAnswer(e)),
            (_, Some(e), _, _) => Err(SendError::NotAccepted(e)),
            (_, _, _, e) => Err(SendError::Rejected(e.unwrap_or_default())),
        }
    }

    /// The SDKs show a repeat in place of the first.
    async fn deduplicates(&self, _: Uuid, _: &str) -> crate::Result<bool> {
        Ok(true)
    }
}

/// Push goes to the platforms directly, email to the tenant's own provider,
/// WhatsApp to Meta if the tenant has a number there,
/// and anything without one to the operator's delivery address.
pub struct Senders {
    pub pool: PgPool,
    pub push: Option<Push>,
    pub email: Email,
    pub whatsapp: crate::channels::WhatsApp,
    pub delivery: Option<crate::hub::WebhookSender>,
    pub tracking: Option<crate::tracking::Tracking>,
}

#[async_trait]
impl ChannelSender for Senders {
    async fn send(&self, m: &Message) -> Result<Option<String>, SendError> {
        if m.channel == "push" {
            if let Some(p) = &self.push {
                return p.send(m).await;
            }
        }
        if m.channel == "email" {
            let provider = esp::get(&self.pool, m.tenant_id)
                .await
                .map_err(|e| SendError::NotAccepted(e.to_string()))?;
            if let Some(p) = provider {
                return self.email.send(&p.config, m, self.tracking.as_ref()).await;
            }
        }
        if m.channel == "whatsapp" {
            if let Some(reference) = self.whatsapp.deliver(m).await? {
                return Ok(Some(reference));
            }
        }
        match &self.delivery {
            Some(d) if m.channel == "email" => {
                // The receiver gets the customer's own links, not stand-ins.
                let mut own = m.clone();
                if let Some(c) = &m.content {
                    let t = self.tracking.as_ref();
                    let filled = crate::tracking::fill_links(
                        c,
                        t.map(|t| t.unsubscribe(m.id)).as_deref(),
                        t.map(|t| t.preferences(m.id)).as_deref(),
                    );
                    own.content = Some(filled.map_err(SendError::Rejected)?);
                }
                d.send(&own).await
            }
            Some(d) => d.send(m).await,
            None => Err(SendError::NotAccepted(format!(
                "no provider is configured for {}",
                m.channel
            ))),
        }
    }

    /// A repeated push replaces the first on the device. Email providers and
    /// Meta do not promise it.
    async fn deduplicates(&self, tenant: Uuid, channel: &str) -> crate::Result<bool> {
        let own_route = match channel {
            "push" if self.push.is_some() => return Ok(true),
            "email" => esp::get(&self.pool, tenant).await?.is_some(),
            "whatsapp" => crate::channels::accounts::exists(&self.pool, tenant).await?,
            _ => false,
        };
        match &self.delivery {
            Some(d) if !own_route => d.deduplicates(tenant, channel).await,
            _ => Ok(false),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The worked example in RFC 8291, appendix A.
    #[test]
    fn web_push_encryption_matches_the_rfc() {
        let keys = WebKeys {
            p256dh: "BCVxsr7N_eNgVRqvHtD0zTZsEc6-VV-JvLexhqUzORcxaOzi6-AYWXvTBHm4bjyPjs7Vd8pZGH6SRpkNtoIAiw4".into(),
            auth: "BTBZMqHH6r4Tts7J_aSIgg".into(),
        };
        let server =
            p256::SecretKey::from_slice(&B64.decode("yfWPiYE-n46HLnH0KqZOF1fJJU3MYrct3AELtAQ-oRw").unwrap()).unwrap();
        let salt = B64.decode("DGv6ra1nlYgDCS1FRnbzlw").unwrap().try_into().unwrap();
        let sealed = encrypt(&keys, &server, salt, b"When I grow up, I want to be a watermelon").unwrap();
        assert_eq!(
            B64.encode(sealed),
            "DGv6ra1nlYgDCS1FRnbzlwAAEABBBP4z9KsN6nGRTbVYI_c7VJSPQTBtkgcy27mlmlMoZIIgDll6e3vCYLocInmYWAmS6TlzAC8wEqKK6PBru3jl7A_yl95bQpu6cVPTpK4Mqgkf1CXztLVBSt2Ks3oZwbuwXPXLWyouBWLVWGNWQexSgSxsj_Qulcy4a-fN"
        );
    }

    #[test]
    fn tokens_and_endpoints() {
        let tenant = Uuid::new_v4();
        let (token, _) = client_token("secret", tenant, "ann");
        assert_eq!(read_client_token("secret", &token).unwrap().customer, "ann");
        assert!(read_client_token("other", &token).is_none());
        assert!(read_client_token("secret", &seal("secret", "receipt", token.rsplit_once('.').unwrap().0)).is_none());

        let hosts: Vec<String> = WEB_PUSH_HOSTS.iter().map(|h| h.to_string()).collect();
        for (url, ok) in [
            ("https://fcm.googleapis.com/fcm/send/x", true),
            ("https://updates.push.services.mozilla.com/wpush/v2/x", true),
            ("http://fcm.googleapis.com/x", false),
            ("https://fcm.googleapis.com.evil.example/x", false),
            ("https://evilpush.apple.com.example/x", false),
            ("https://127.0.0.1/x", false),
            ("https://fcm.googleapis.com:8443/x", false),
            ("https://user@fcm.googleapis.com/x", false),
        ] {
            assert_eq!(allowed_endpoint(url, &hosts), ok, "{url}");
        }
    }
}
