//! Meta's WhatsApp Cloud API.
//! <https://developers.facebook.com/docs/whatsapp/cloud-api>
//!
//! Tested against a stand-in that answers as Meta documents, not yet against
//! Meta itself.

use async_trait::async_trait;
use axum::http::HeaderMap;
use chrono::Duration;
use hmac::{Hmac, Mac};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use super::accounts::Account;
use super::signup::Platform;
use super::wa_templates::MetaTemplate;
use super::{
    Accepted, Card, Contact, Failure, Filled, Header, Import, Item, Media, MediaKind, Outgoing, Param, Parcel,
    Provider, Standing, Top,
};
use crate::outbox::SendError;

const API: &str = "https://graph.facebook.com";
pub const VERSION: &str = "v25.0";
/// Where Meta serves files from. The token goes nowhere else.
const FILE_HOSTS: [&str; 4] = ["facebook.com", "fbsbx.com", "fbcdn.net", "whatsapp.net"];

/// What can be changed about the business.
pub const PROFILE: [&str; 6] = ["about", "address", "description", "email", "websites", "vertical"];

#[derive(Clone)]
pub struct MetaCloudProvider {
    http: reqwest::Client,
    version: String,
    /// Tests point this at a local address.
    pub api_base: Option<String>,
}

impl Default for MetaCloudProvider {
    fn default() -> Self {
        MetaCloudProvider {
            http: reqwest::Client::builder()
                .timeout(std::time::Duration::from_secs(20))
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .expect("fixed client configuration is valid"),
            version: VERSION.into(),
            api_base: None,
        }
    }
}

impl MetaCloudProvider {
    pub fn with_version(version: Option<String>) -> anyhow::Result<Self> {
        let mut p = Self::default();
        if let Some(v) = version {
            let fine = v
                .strip_prefix('v')
                .and_then(|n| n.split_once('.'))
                .is_some_and(|(a, b)| {
                    [a, b]
                        .iter()
                        .all(|n| !n.is_empty() && n.chars().all(|c| c.is_ascii_digit()))
                });
            anyhow::ensure!(fine, "the version must look like {VERSION}");
            p.version = v;
        }
        Ok(p)
    }

    fn url(&self, path: &str) -> String {
        format!("{}/{}/{path}", self.api_base.as_deref().unwrap_or(API), self.version)
    }

    /// Sends a request and reads the answer, whichever it is.
    async fn call(&self, account: &Account, r: reqwest::RequestBuilder) -> Result<Value, Failure> {
        // The operator can put a missing token right, so nothing is lost.
        let token = account.token().map_err(|e| Failure {
            issue: true,
            hold: Some(Duration::minutes(1)),
            ..SendError::NotAccepted(e).into()
        })?;
        let answer = r.bearer_auth(&token).send().await.map_err(unanswered)?;
        let status = answer.status().as_u16();
        let body = answer.bytes().await.map_err(unanswered)?;
        let body: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
        if (200..300).contains(&status) {
            return Ok(body);
        }
        Err(classify(status, &body, &token))
    }
}

fn unanswered(e: reqwest::Error) -> Failure {
    // Without the address, which may hold ids.
    let connect = e.is_connect();
    let text = e.without_url().to_string();
    match connect {
        true => SendError::NotAccepted(text).into(),
        false => SendError::NoAnswer(text).into(),
    }
}

/// Meta's error, without the token it sometimes repeats.
fn wording(error: &Value, token: &str) -> String {
    let text = error["error_data"]["details"]
        .as_str()
        .or_else(|| error["message"].as_str())
        .or_else(|| error["title"].as_str())
        .unwrap_or("no reason given");
    let text = if token.is_empty() {
        text.to_string()
    } else {
        text.replace(token, "[token]")
    };
    let mut out: String = text.chars().take(300).collect();
    if let Some(code) = error["code"].as_i64() {
        out = format!("{out} (Meta error {code})");
    }
    out
}

/// What to do about an error. Codes from
/// <https://developers.facebook.com/docs/whatsapp/cloud-api/support/error-codes>
pub fn classify(status: u16, body: &Value, token: &str) -> Failure {
    let error = &body["error"];
    let text = wording(error, token);
    let Some(code) = error["code"].as_i64() else {
        return match status {
            401 | 403 | 429 | 503 => SendError::NotAccepted(format!("HTTP {status}")).into(),
            500.. => SendError::NoAnswer(format!("HTTP {status}")).into(),
            _ => SendError::Rejected(format!("HTTP {status}")).into(),
        };
    };
    let gone = code == 33 || (code == 100 && error["error_subcode"] == 33);
    let (retry, hold, issue) = match code {
        // The token, its permissions, the account or its payment.
        0 | 3 | 10 | 190 | 200..=299 | 368 | 131005 | 131031 | 131037 | 131042 | 131045 | 133010 | 134011 => {
            (true, 300, true)
        }
        _ if gone => (true, 300, true),
        // Too fast, or too much for now.
        4 | 80007 | 130429 | 131048 | 131057 | 133004 => (true, 60, false),
        131064 => (true, 600, true),
        1 | 2 | 131000 | 131016 | 131056 => (true, 0, false),
        _ => (false, 0, false),
    };
    Failure {
        kind: match retry {
            true => SendError::NotAccepted(text),
            false => SendError::Rejected(text),
        },
        code: Some(code),
        hold: (hold > 0).then(|| Duration::seconds(hold)),
        issue,
        stopped: code == 131050,
    }
}

/// A failure Meta reported later, in a webhook.
pub fn reported(error: &Value) -> Failure {
    classify(400, &json!({"error": error}), "")
}

fn payload(p: &Parcel) -> Value {
    let mut m = json!({"messaging_product": "whatsapp", "recipient_type": "individual",
        "biz_opaque_callback_data": p.reference});
    let Contact { phone, user_id } = p.to;
    match (phone, user_id) {
        (Some(phone), _) => m["to"] = json!(phone),
        (None, user) => m["recipient"] = json!(user),
    }
    let reaction = matches!(p.content, Outgoing::Reaction { .. });
    if let Some(about) = p.about.filter(|_| !reaction) {
        m["context"] = json!({"message_id": about});
    }
    let around = |v: &mut Value, h: &Option<Top>, f: &Option<String>| {
        if let Some(h) = h {
            v["header"] = top(h);
        }
        if let Some(f) = f {
            v["footer"] = json!({"text": f});
        }
    };
    let (kind, content) = match p.content {
        Outgoing::Text { body } => ("text", json!({"body": body, "preview_url": true})),
        Outgoing::Template { filled } => ("template", template(filled)),
        Outgoing::Media {
            media,
            media_id,
            link,
            caption,
            filename,
        } => {
            let mut v = match media_id {
                Some(id) => json!({"id": id}),
                None => json!({"link": link}),
            };
            // Meta refuses these where they have no place.
            if let Some(c) = caption
                .as_ref()
                .filter(|_| !matches!(media, MediaKind::Audio | MediaKind::Sticker))
            {
                v["caption"] = json!(c);
            }
            if let Some(f) = filename.as_ref().filter(|_| *media == MediaKind::Document) {
                v["filename"] = json!(f);
            }
            (media.as_str(), v)
        }
        Outgoing::Buttons {
            body,
            buttons,
            header: h,
            footer: f,
        } => {
            let buttons: Vec<Value> = buttons
                .iter()
                .map(|b| json!({"type": "reply", "reply": {"id": b.id, "title": b.title}}))
                .collect();
            let mut v = json!({"type": "button", "body": {"text": body}, "action": {"buttons": buttons}});
            around(&mut v, h, f);
            ("interactive", v)
        }
        Outgoing::List {
            body,
            button,
            rows,
            header: h,
            footer: f,
        } => {
            let mut v = json!({"type": "list", "body": {"text": body},
                "action": {"button": button, "sections": [{"rows": rows}]}});
            around(&mut v, h, f);
            ("interactive", v)
        }
        Outgoing::Link {
            body,
            button,
            url,
            header: h,
            footer: f,
        } => {
            let mut v = json!({"type": "cta_url", "body": {"text": body},
                "action": {"name": "cta_url", "parameters": {"display_text": button, "url": url}}});
            around(&mut v, h, f);
            ("interactive", v)
        }
        Outgoing::AskLocation { body } => (
            "interactive",
            json!({"type": "location_request_message", "body": {"text": body}, "action": {"name": "send_location"}}),
        ),
        Outgoing::Location {
            latitude,
            longitude,
            name,
            address,
        } => {
            let mut v = json!({"latitude": latitude, "longitude": longitude});
            for (k, given) in [("name", name), ("address", address)] {
                if let Some(given) = given {
                    v[k] = json!(given);
                }
            }
            ("location", v)
        }
        Outgoing::Contacts { contacts } => ("contacts", contacts.iter().map(card).collect()),
        Outgoing::Reaction { emoji, .. } => ("reaction", json!({"message_id": p.about, "emoji": emoji})),
    };
    m["type"] = json!(kind);
    m[kind] = content;
    m
}

fn top(h: &Top) -> Value {
    match (&h.text, h.media) {
        (Some(t), _) => json!({"type": "text", "text": t}),
        (None, Some(kind)) => {
            let kind = kind.as_str();
            let file = match &h.media_id {
                Some(id) => json!({"id": id}),
                None => json!({"link": h.link}),
            };
            json!({"type": kind, kind: file})
        }
        (None, None) => Value::Null,
    }
}

fn card(c: &Card) -> Value {
    // Meta wants a first or last name besides the whole.
    let first = c.name.split_whitespace().next().unwrap_or(&c.name);
    let mut v = json!({"name": {"formatted_name": c.name, "first_name": first}});
    if let Some(p) = &c.phone {
        let digits: String = p.chars().filter(char::is_ascii_digit).collect();
        v["phones"] = json!([{"phone": p, "type": "WORK", "wa_id": digits}]);
    }
    if let Some(e) = &c.email {
        v["emails"] = json!([{"email": e, "type": "WORK"}]);
    }
    if let Some(o) = &c.company {
        v["org"] = json!({"company": o});
    }
    v
}

fn template(t: &Filled) -> Value {
    let text = |p: &Param| match &p.name {
        Some(n) => json!({"type": "text", "parameter_name": n, "text": p.text}),
        None => json!({"type": "text", "text": p.text}),
    };
    let mut parts = vec![];
    match &t.header {
        Some(Header::Text(p)) => parts.push(json!({"type": "header", "parameters": [text(p)]})),
        Some(Header::Media { kind, link }) => {
            let kind = kind.as_str();
            parts.push(json!({"type": "header", "parameters": [{"type": kind, kind: {"link": link}}]}));
        }
        None => {}
    }
    if !t.body.is_empty() {
        parts.push(json!({"type": "body", "parameters": t.body.iter().map(text).collect::<Vec<_>>()}));
    }
    for b in &t.buttons {
        let value = match b.kind.as_str() {
            "copy_code" => json!({"type": "coupon_code", "coupon_code": b.value}),
            _ => json!({"type": "text", "text": b.value}),
        };
        parts.push(json!({"type": "button", "sub_type": b.kind, "index": b.index.to_string(), "parameters": [value]}));
    }
    json!({"name": t.name, "language": {"code": t.language}, "components": parts})
}

/// Meta's words for how many people may be written to first in a day.
pub fn daily_limit(v: &Value) -> Option<i32> {
    if let Some(n) = v.as_i64() {
        return i32::try_from(n).ok().filter(|n| *n > 0);
    }
    let tier = v.as_str()?.strip_prefix("TIER_")?;
    match tier.strip_suffix('K') {
        Some(k) => k.parse::<i32>().ok()?.checked_mul(1000),
        None => tier.parse().ok(),
    }
}

fn may_fetch(url: &reqwest::Url) -> bool {
    url.scheme() == "https"
        && url
            .host_str()
            .is_some_and(|h| FILE_HOSTS.iter().any(|f| h == *f || h.ends_with(&format!(".{f}"))))
}

#[async_trait]
impl Provider for MetaCloudProvider {
    async fn send(&self, account: &Account, p: Parcel<'_>) -> Result<Accepted, Failure> {
        let url = self.url(&format!("{}/messages", account.phone_number_id));
        let answer = self.call(account, self.http.post(url).json(&payload(&p))).await?;
        match answer["messages"][0]["id"].as_str() {
            Some(id) => Ok(Accepted {
                provider_id: id.into(),
                phone: answer["contacts"][0]["wa_id"].as_str().map(String::from),
            }),
            // It said yes without saying to what.
            None => Err(SendError::NoAnswer("Meta's answer has no message id".into()).into()),
        }
    }

    async fn mark_read(&self, account: &Account, provider_id: &str) -> Result<(), Failure> {
        let url = self.url(&format!("{}/messages", account.phone_number_id));
        let body = json!({"messaging_product": "whatsapp", "status": "read", "message_id": provider_id});
        self.call(account, self.http.post(url).json(&body)).await.map(|_| ())
    }

    async fn upload(&self, account: &Account, media: Media, filename: &str) -> Result<String, Failure> {
        // Both go into headers of the form, so nothing may end one early.
        let safe = |s: &str| -> String { s.chars().filter(|c| !c.is_control() && *c != '"').take(200).collect() };
        let boundary = format!("po-{}", Uuid::new_v4().simple());
        let mut form = vec![];
        for (name, value) in [
            ("messaging_product", "whatsapp".to_string()),
            ("type", safe(&media.mime)),
        ] {
            form.extend(
                format!("--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n").bytes(),
            );
        }
        let (file, mime) = (safe(filename), safe(&media.mime));
        form.extend(
            format!("--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"{file}\"\r\nContent-Type: {mime}\r\n\r\n")
                .bytes(),
        );
        form.extend_from_slice(&media.bytes);
        form.extend(format!("\r\n--{boundary}--\r\n").bytes());
        let request = self
            .http
            .post(self.url(&format!("{}/media", account.phone_number_id)))
            .timeout(std::time::Duration::from_secs(120))
            .header("content-type", format!("multipart/form-data; boundary={boundary}"))
            .body(form);
        let answer = self.call(account, request).await?;
        answer["id"]
            .as_str()
            .map(String::from)
            .ok_or_else(|| SendError::Rejected("Meta's answer has no media id".into()).into())
    }

    async fn download(&self, account: &Account, media_id: &str) -> Result<Media, Failure> {
        let rejected = |e: &str| Failure::from(SendError::Rejected(e.into()));
        if media_id.is_empty() || !media_id.chars().all(|c| c.is_ascii_alphanumeric() || "_-".contains(c)) {
            return Err(rejected("the media id is not valid"));
        }
        let about = self.call(account, self.http.get(self.url(media_id))).await?;
        let url = about["url"].as_str().and_then(|u| reqwest::Url::parse(u).ok());
        let url = url.ok_or_else(|| rejected("Meta's answer has no address for the file"))?;
        // A test's own server stands in for Meta's.
        let local = self.api_base.as_deref().is_some_and(|b| url.as_str().starts_with(b));
        if !local && !may_fetch(&url) {
            return Err(rejected("the file is not at one of Meta's addresses"));
        }
        let token = account.token().map_err(|e| rejected(&e))?;
        let mut answer = self
            .http
            .get(url)
            .bearer_auth(&token)
            .send()
            .await
            .map_err(unanswered)?;
        if !answer.status().is_success() {
            return Err(rejected("Meta no longer has this file"));
        }
        let limit = MediaKind::Document.max_bytes();
        let mut bytes = vec![];
        while let Some(part) = answer.chunk().await.map_err(unanswered)? {
            bytes.extend_from_slice(&part);
            if bytes.len() > limit {
                return Err(rejected("the file is too large"));
            }
        }
        Ok(Media {
            bytes: bytes.into(),
            mime: about["mime_type"].as_str().unwrap_or("application/octet-stream").into(),
        })
    }

    async fn templates(&self, account: &Account) -> Result<Vec<MetaTemplate>, Failure> {
        let fields = "id,name,status,category,language,components,parameter_format,quality_score";
        let (mut out, mut after) = (vec![], None::<String>);
        // Meta allows a few thousand at most; this only stops a loop.
        for _ in 0..200 {
            let mut query = vec![("limit", "100".to_string()), ("fields", fields.into())];
            query.extend(after.take().map(|a| ("after", a)));
            let url = self.url(&format!("{}/message_templates", account.waba_id));
            let page = self.call(account, self.http.get(url).query(&query)).await?;
            let Some(data) = page["data"].as_array() else {
                return Err(SendError::NoAnswer("Meta's list of templates is not readable".into()).into());
            };
            out.extend(data.iter().filter_map(MetaTemplate::read));
            // The cursor, not the ready-made address, which holds the token.
            match (
                page["paging"]["next"].is_string(),
                page["paging"]["cursors"]["after"].as_str(),
            ) {
                (true, Some(a)) => after = Some(a.into()),
                _ => return Ok(out),
            }
        }
        Ok(out)
    }

    async fn save_template(&self, account: &Account, id: Option<&str>, template: &Value) -> Result<Value, Failure> {
        let url = match id {
            Some(id) => self.url(id),
            None => self.url(&format!("{}/message_templates", account.waba_id)),
        };
        self.call(account, self.http.post(url).json(template)).await
    }

    async fn delete_template(&self, account: &Account, name: &str, id: Option<&str>) -> Result<(), Failure> {
        let mut query = vec![("name", name)];
        query.extend(id.map(|id| ("hsm_id", id)));
        let url = self.url(&format!("{}/message_templates", account.waba_id));
        self.call(account, self.http.delete(url).query(&query))
            .await
            .map(|_| ())
    }

    async fn sample(&self, account: &Account, media: Media, filename: &str) -> Result<String, Failure> {
        let rejected = |e: &str| Failure::from(SendError::Rejected(e.into()));
        let app = account
            .app_id()
            .ok_or_else(|| rejected("sample files need the app's id: set app_id in the WhatsApp settings"))?;
        let about = [
            ("file_name", filename.to_string()),
            ("file_length", media.bytes.len().to_string()),
            ("file_type", media.mime.clone()),
        ];
        let begun = self
            .call(
                account,
                self.http.post(self.url(&format!("{app}/uploads"))).query(&about),
            )
            .await?;
        let session = begun["id"]
            .as_str()
            .filter(|s| s.starts_with("upload:") && !s.contains(['/', '\\']) && !s.contains(".."))
            .ok_or_else(|| rejected("Meta did not begin the upload"))?;
        let sent = self
            .http
            .post(self.url(session))
            .timeout(std::time::Duration::from_secs(120))
            .header("file_offset", "0")
            .body(media.bytes);
        let done = self.call(account, sent).await?;
        done["h"]
            .as_str()
            .map(String::from)
            .ok_or_else(|| rejected("Meta's answer does not name the file"))
    }

    async fn profile(&self, account: &Account) -> Result<Value, Failure> {
        let url = self.url(&format!("{}/whatsapp_business_profile", account.phone_number_id));
        let fields = [("fields", format!("{},profile_picture_url", PROFILE.join(",")))];
        let answer = self.call(account, self.http.get(url).query(&fields)).await?;
        let mut out = Map::new();
        for k in PROFILE.iter().chain(&["profile_picture_url"]) {
            let v = &answer["data"][0][*k];
            if !v.is_null() {
                out.insert(k.to_string(), v.clone());
            }
        }
        Ok(Value::Object(out))
    }

    async fn set_profile(&self, account: &Account, profile: &Value) -> Result<(), Failure> {
        let url = self.url(&format!("{}/whatsapp_business_profile", account.phone_number_id));
        let mut body = profile.clone();
        body["messaging_product"] = json!("whatsapp");
        self.call(account, self.http.post(url).json(&body)).await.map(|_| ())
    }

    fn version(&self) -> String {
        self.version.clone()
    }

    async fn trade(&self, app: &Platform, code: &str) -> Result<String, Failure> {
        let form = [
            ("client_id", app.app_id.as_str()),
            ("client_secret", app.app_secret.as_str()),
            ("code", code),
        ];
        // In the body, where no log of addresses has it.
        let r = self.http.post(self.url("oauth/access_token")).form(&form);
        let answer = r.send().await.map_err(unanswered)?;
        let status = answer.status().as_u16();
        let body: Value = serde_json::from_slice(&answer.bytes().await.map_err(unanswered)?).unwrap_or(Value::Null);
        match body["access_token"].as_str() {
            Some(t) if (200..300).contains(&status) => Ok(t.into()),
            _ if (200..300).contains(&status) => Err(SendError::Rejected("Meta gave no token".into()).into()),
            _ => Err(classify(status, &body, &app.app_secret)),
        }
    }

    async fn numbers(&self, account: &Account) -> Result<Vec<String>, Failure> {
        let url = self.url(&format!("{}/phone_numbers", account.waba_id));
        let r = self.http.get(url).query(&[("fields", "id"), ("limit", "100")]);
        let v = self.call(account, r).await?;
        let all = v["data"].as_array().cloned().unwrap_or_default();
        Ok(all.iter().filter_map(|n| n["id"].as_str().map(String::from)).collect())
    }

    async fn join(&self, account: &Account, callback: &str, verify: &str, pin: Option<&str>) -> Result<(), Failure> {
        let url = self.url(&format!("{}/subscribed_apps", account.waba_id));
        let body = json!({"override_callback_uri": callback, "verify_token": verify});
        self.call(account, self.http.post(url).json(&body)).await?;
        if let Some(pin) = pin {
            let url = self.url(&format!("{}/register", account.phone_number_id));
            let body = json!({"messaging_product": "whatsapp", "pin": pin});
            self.call(account, self.http.post(url).json(&body)).await?;
        }
        Ok(())
    }

    async fn leave(&self, account: &Account, number: bool, reports: bool) -> Result<(), Failure> {
        if number {
            let url = self.url(&format!("{}/deregister", account.phone_number_id));
            self.call(account, self.http.post(url)).await?;
        }
        if !reports {
            return Ok(());
        }
        let url = self.url(&format!("{}/subscribed_apps", account.waba_id));
        self.call(account, self.http.delete(url)).await.map(|_| ())
    }

    async fn check(&self, account: &Account) -> Result<Standing, Failure> {
        let fields = "display_phone_number,verified_name,quality_rating,whatsapp_business_manager_messaging_limit";
        let r = self
            .http
            .get(self.url(&account.phone_number_id))
            .query(&[("fields", fields)]);
        let v = self.call(account, r).await?;
        let text = |k: &str| v[k].as_str().map(String::from);
        Ok(Standing {
            display_phone: text("display_phone_number"),
            verified_name: text("verified_name"),
            quality: text("quality_rating"),
            daily_limit: daily_limit(&v["whatsapp_business_manager_messaging_limit"]),
        })
    }

    fn genuine(&self, account: &Account, headers: &HeaderMap, body: &[u8]) -> Result<bool, String> {
        let secret = account.app_secret()?;
        let given = headers
            .get("x-hub-signature-256")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("sha256="))
            .and_then(|v| hex::decode(v).ok());
        let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).expect("HMAC accepts any key length");
        mac.update(body);
        Ok(given.is_some_and(|g| mac.verify_slice(&g).is_ok()))
    }

    async fn import(&self, account: &Account, what: Import) -> Result<(), Failure> {
        let kind = match what {
            Import::Contacts => "smb_app_state_sync",
            Import::Messages => "history",
        };
        let url = self.url(&format!("{}/smb_app_data", account.phone_number_id));
        let body = json!({"messaging_product": "whatsapp", "sync_type": kind});
        self.call(account, self.http.post(url).json(&body)).await.map(|_| ())
    }

    fn read(&self, accounts: &[Account], body: &[u8]) -> Result<Vec<Item>, String> {
        let v: Value = serde_json::from_slice(body).map_err(|_| "the body is not JSON")?;
        if v["object"] != "whatsapp_business_account" {
            return Err("this is not a WhatsApp webhook".into());
        }
        let list = |v: &Value| v.as_array().cloned().unwrap_or_default();
        let mut out = vec![];
        for entry in list(&v["entry"]) {
            // One app may serve several businesses; only this tenant's count.
            if !accounts.iter().any(|a| entry["id"] == a.waba_id.as_str()) {
                continue;
            }
            for change in list(&entry["changes"]) {
                let value = &change["value"];
                let field = change["field"].as_str().unwrap_or_default();
                if ["messages", "smb_message_echoes", "history", "smb_app_state_sync"].contains(&field) {
                    let number = accounts
                        .iter()
                        .find(|a| value["metadata"]["phone_number_id"] == a.phone_number_id.as_str());
                    let Some(number) = number else { continue };
                    let mut found = match field {
                        "messages" => messages(value),
                        "smb_message_echoes" => echoes(value),
                        "history" => history(value),
                        _ => vec![app_contacts(value)],
                    };
                    for i in &mut found {
                        i.payload["number"] = json!(number.phone_number_id);
                    }
                    out.extend(found);
                    continue;
                }
                let kind = match field {
                    "message_template_status_update"
                    | "message_template_quality_update"
                    | "template_category_update" => "template",
                    "user_preferences" => "preference",
                    "phone_number_quality_update" | "account_update" | "business_capability_update" => "account",
                    _ => continue,
                };
                let digest = Sha256::digest(format!("{field}:{}:{value}", entry["time"]));
                out.push(Item {
                    kind,
                    key: format!("{field}:{}", hex::encode(&digest[..16])),
                    payload: json!({"field": field, "value": value}),
                });
            }
        }
        Ok(out)
    }
}

fn digest_of(v: &Value) -> String {
    hex::encode(&Sha256::digest(v.to_string())[..16])
}

/// What the business wrote in the phone app.
fn echoes(value: &Value) -> Vec<Item> {
    let all = value["message_echoes"].as_array().into_iter().flatten();
    all.filter_map(|m| {
        Some(Item {
            kind: "echo",
            key: format!("message:{}", m["id"].as_str()?),
            payload: json!({"message": m}),
        })
    })
    .collect()
}

/// Earlier conversations, one item for each part of one.
fn history(value: &Value) -> Vec<Item> {
    let mut out = vec![];
    for part in value["history"].as_array().into_iter().flatten() {
        for t in part["threads"].as_array().into_iter().flatten() {
            out.push(Item {
                kind: "history",
                key: format!("history:{}", digest_of(t)),
                payload: json!({"thread": t}),
            });
        }
    }
    out
}

fn app_contacts(value: &Value) -> Item {
    let all = &value["state_sync"];
    Item {
        kind: "contacts",
        key: format!("contacts:{}", digest_of(all)),
        payload: json!({"contacts": all}),
    }
}

fn messages(value: &Value) -> Vec<Item> {
    let contacts = value["contacts"].as_array().cloned().unwrap_or_default();
    let mut out = vec![];
    for m in value["messages"].as_array().into_iter().flatten() {
        let Some(id) = m["id"].as_str() else { continue };
        let same = |a: &Value, b: &Value| a.is_string() && a == b;
        let contact = contacts
            .iter()
            .find(|c| same(&c["wa_id"], &m["from"]) || same(&c["user_id"], &m["from_user_id"]))
            .cloned()
            .unwrap_or(Value::Null);
        out.push(Item {
            kind: "message",
            key: format!("message:{id}"),
            payload: json!({"message": m, "contact": contact}),
        });
    }
    for s in value["statuses"].as_array().into_iter().flatten() {
        let (Some(id), Some(status)) = (s["id"].as_str(), s["status"].as_str()) else {
            continue;
        };
        let mut kept = Map::new();
        // Not what it cost, nor to whom: the message says that already.
        for k in [
            "id",
            "status",
            "timestamp",
            "recipient_id",
            "recipient_user_id",
            "errors",
            "biz_opaque_callback_data",
        ] {
            if !s[k].is_null() {
                kept.insert(k.into(), s[k].clone());
            }
        }
        out.push(Item {
            kind: "status",
            key: format!("status:{id}:{status}"),
            payload: Value::Object(kept),
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn errors_are_told_apart() {
        let c = |code: i64| classify(400, &json!({"error": {"code": code, "message": "m"}}), "tok");
        for (code, retried, held, issue) in [
            (190, true, true, true),
            (131042, true, true, true),
            (130429, true, true, false),
            (131056, true, false, false),
            (131000, true, false, false),
            (131047, false, false, false),
            (131026, false, false, false),
            (132001, false, false, false),
        ] {
            let f = c(code);
            assert_eq!(matches!(f.kind, SendError::NotAccepted(_)), retried, "{code}");
            assert_eq!((f.hold.is_some(), f.issue), (held, issue), "{code}");
        }
        assert!(c(131050).stopped);
        assert!(matches!(classify(500, &Value::Null, "").kind, SendError::NoAnswer(_)));
        assert!(matches!(
            classify(429, &Value::Null, "").kind,
            SendError::NotAccepted(_)
        ));
    }

    #[test]
    fn the_token_is_never_repeated() {
        let body = json!({"error": {"code": 190, "message": "Malformed access token EAAsecret123"}});
        let f = classify(401, &body, "EAAsecret123");
        assert!(!f.to_string().contains("EAAsecret123"), "{f}");
    }

    #[test]
    fn limits_and_addresses() {
        assert_eq!(daily_limit(&json!("TIER_250")), Some(250));
        assert_eq!(daily_limit(&json!("TIER_10K")), Some(10_000));
        assert_eq!(daily_limit(&json!("TIER_UNLIMITED")), None);
        assert_eq!(daily_limit(&json!(-1)), None);
        for (url, fine) in [
            ("https://lookaside.fbsbx.com/x", true),
            ("https://evilfbsbx.com/x", false),
            ("http://lookaside.fbsbx.com/x", false),
            ("https://fbsbx.com.evil.example/x", false),
        ] {
            assert_eq!(may_fetch(&reqwest::Url::parse(url).unwrap()), fine, "{url}");
        }
        assert!(MetaCloudProvider::with_version(Some("v26.0".into())).is_ok());
        assert!(MetaCloudProvider::with_version(Some("v26.0/../x".into())).is_err());
    }
}
