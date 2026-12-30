//! The studio's HTTP API. See docs/API.md, "Email Studio".

use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Path, Query, State};
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use axum::{Json, Router};
use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde_json::{json, Value};
use uuid::Uuid;

use super::compile::{compile, translatable};
use super::design::{schema, Design};
use super::render::{extras, Place};
use super::{check, markup, Change, Filter, NewEmail, Studio, STARTERS};
use crate::api::App;
use crate::auth::{Caller, Role};
use crate::esp;
use crate::outbox::Message;
use crate::templates::{Choice, Data, Template};
use crate::{audit, Error};

type Reply<T = Value> = Result<Json<T>, Error>;

pub fn routes() -> Router<App> {
    Router::new()
        .route("/v1/studio/schema", get(blocks))
        .route("/v1/studio/fields", get(fields))
        .route("/v1/studio/render", post(render_design))
        .route("/v1/studio/convert", post(convert))
        .route("/v1/studio/emails", get(list).post(create))
        .route("/v1/studio/emails/:key", get(one).put(save))
        .route("/v1/studio/emails/:key/versions", get(versions))
        .route("/v1/studio/emails/:key/translation", get(translation))
        .route("/v1/studio/emails/:key/:action", post(act))
        .route("/v1/studio/brands", get(brands))
        .route("/v1/studio/brands/:key", put(save_brand).delete(remove_brand))
        .route("/v1/studio/components", get(components))
        .route("/v1/studio/components/:key", get(component).put(save_component))
        .route("/v1/studio/components/:key/versions", get(component_versions))
        .route("/v1/studio/components/:key/usage", get(usage))
        .route("/v1/studio/components/:key/roll-out", post(roll_out))
        .route(
            "/v1/studio/assets",
            get(assets)
                .post(upload)
                .layer(DefaultBodyLimit::max(super::MAX_ASSET + 1024)),
        )
        .route("/v1/studio/assets/:id", axum::routing::delete(remove_asset))
        .route(
            "/v1/products",
            get(products)
                .put(save_products)
                .layer(DefaultBodyLimit::max(16 * 1024 * 1024)),
        )
        .route("/v1/products/:id", axum::routing::delete(remove_product))
}

/// Anyone can fetch an image: mail apps load them.
pub fn public() -> Router<App> {
    Router::new()
        .route("/v1/media/:id/:name", get(media))
        .route("/studio", get(|| page("index.html".into())))
        .route("/studio/:file", get(|Path(f): Path<String>| page(f)))
}

const UI: [(&str, &str, &str); 8] = [
    (
        "index.html",
        "text/html; charset=utf-8",
        include_str!("../../studio/index.html"),
    ),
    (
        "app.js",
        "text/javascript; charset=utf-8",
        include_str!("../../studio/app.js"),
    ),
    (
        "journeys.js",
        "text/javascript; charset=utf-8",
        include_str!("../../studio/journeys.js"),
    ),
    (
        "reports.js",
        "text/javascript; charset=utf-8",
        include_str!("../../studio/reports.js"),
    ),
    (
        "inbox.js",
        "text/javascript; charset=utf-8",
        include_str!("../../studio/inbox.js"),
    ),
    (
        "whatsapp.js",
        "text/javascript; charset=utf-8",
        include_str!("../../studio/whatsapp.js"),
    ),
    (
        "connect.js",
        "text/javascript; charset=utf-8",
        include_str!("../../studio/connect.js"),
    ),
    (
        "app.css",
        "text/css; charset=utf-8",
        include_str!("../../studio/app.css"),
    ),
];

async fn page(file: String) -> Response {
    let Some((_, kind, body)) = UI.iter().find(|u| u.0 == file) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    // Previews are shown in a sandboxed frame without scripts.
    let csp =
        "default-src 'self'; img-src * data: blob:; style-src 'self' 'unsafe-inline'; frame-src 'self' blob: data:; \
               connect-src 'self'; object-src 'none'; base-uri 'none'; frame-ancestors 'none'";
    (
        [
            (header::CONTENT_TYPE, *kind),
            (header::CONTENT_SECURITY_POLICY, csp),
            (header::X_FRAME_OPTIONS, "DENY"),
        ],
        *body,
    )
        .into_response()
}

fn studio<'a>(app: &'a App, c: &'a Caller, now: DateTime<Utc>) -> Studio<'a> {
    Studio {
        pool: &app.pool,
        // A sandbox shares the studio with live, and only publishes into its own templates.
        tenant: c.home_tenant(),
        actor: &c.name,
        now,
        approver: c.role == Role::Admin,
    }
}

async fn blocks() -> Reply {
    let mut s = schema();
    s["starters"] = serde_json::from_str(STARTERS).expect("starters are valid JSON");
    s["compiler"] = json!(super::compile::VERSION);
    s["brand"] = json!(super::compile::Brand::default());
    Ok(Json(s))
}

async fn fields(State(app): State<App>, c: Caller) -> Reply {
    Ok(Json(super::fields(&app.pool, c.home_tenant()).await?))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Show {
    design: Value,
    #[serde(default)]
    variant: Option<String>,
    #[serde(default)]
    language: Option<String>,
    /// Marked for the visual editor, with personalisation as written.
    #[serde(default)]
    canvas: bool,
}

fn one_of(d: &Design, variant: Option<&str>, language: Option<&str>) -> Result<Design, Error> {
    let v = d.variant(variant.unwrap_or("A")).ok_or(Error::NotFound("variant"))?;
    Ok(match language.filter(|l| !l.is_empty()) {
        Some(l) => v.translated(l),
        None => v,
    })
}

/// The editor's view: HTML, plain text and what is wrong, without saving.
async fn render_design(State(app): State<App>, c: Caller, Json(b): Json<Show>) -> Reply {
    let d = Design::parse(b.design).map_err(Error::Invalid)?;
    let s = studio(&app, &c, Utc::now());
    let one = one_of(&d, b.variant.as_deref(), b.language.as_deref())?;
    let (lib, _) = s.library(&one).await?;
    let email = compile(&one, &lib, false).map_err(Error::Invalid)?;
    let sender = esp::get(&app.pool, s.tenant).await?.is_some();
    let findings = check::check(&one, &email, &lib.brand, sender);
    let shown = if b.canvas {
        compile(&one, &lib, true).map_err(Error::Invalid)?.html
    } else {
        email.html.clone()
    };
    Ok(Json(
        json!({"html": shown, "text": email.text, "subject": email.subject, "preheader": email.preheader,
        "from": email.from, "bytes": email.html.len(), "findings": findings, "design": d}),
    ))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Convert {
    design: Value,
    /// Read this into the design. Without it, the design is written out.
    #[serde(default)]
    markup: Option<String>,
}
async fn convert(Json(b): Json<Convert>) -> Reply {
    let d = Design::parse(b.design).map_err(Error::Invalid)?;
    Ok(Json(match b.markup {
        Some(m) => {
            json!({"design": Design::parse(markup::read(&m, &d).map_err(Error::Invalid)?).map_err(Error::Invalid)?})
        }
        None => json!({"markup": markup::write(&d)}),
    }))
}

async fn list(State(app): State<App>, c: Caller, Query(f): Query<Filter>) -> Reply<Vec<super::Email>> {
    Ok(Json(studio(&app, &c, Utc::now()).emails(&f).await?))
}
async fn create(State(app): State<App>, c: Caller, Json(b): Json<NewEmail>) -> Result<Response, Error> {
    let e = studio(&app, &c, Utc::now()).create(&b).await?;
    Ok((StatusCode::CREATED, Json(e)).into_response())
}
async fn one(State(app): State<App>, c: Caller, Path(key): Path<String>) -> Reply<super::Email> {
    Ok(Json(studio(&app, &c, Utc::now()).email(&key).await?))
}
async fn save(
    State(app): State<App>,
    c: Caller,
    Path(key): Path<String>,
    Json(b): Json<Change>,
) -> Reply<super::Email> {
    Ok(Json(studio(&app, &c, Utc::now()).save(&key, &b).await?))
}
async fn versions(State(app): State<App>, c: Caller, Path(key): Path<String>) -> Reply<Vec<Template>> {
    Ok(Json(studio(&app, &c, Utc::now()).versions(&key).await?))
}
/// What a translator fills in, with what is done already.
async fn translation(State(app): State<App>, c: Caller, Path(key): Path<String>) -> Reply {
    let e = studio(&app, &c, Utc::now()).email(&key).await?;
    Ok(Json(
        json!({"language": e.design.language, "texts": translatable(&e.design), "translations": e.design.translations}),
    ))
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields, default)]
struct Act {
    note: Option<String>,
    version: Option<i32>,
    variant: Option<String>,
    language: Option<String>,
    /// Whose data to show: theirs, and their latest event of this type.
    customer_id: Option<String>,
    event_type: Option<String>,
    profile: Option<Value>,
    event: Option<Value>,
    vars: Option<Value>,
    /// For a test: at most five addresses.
    to: Vec<String>,
}

async fn act(
    State(app): State<App>,
    c: Caller,
    Path((key, action)): Path<(String, String)>,
    body: Option<Json<Act>>,
) -> Reply {
    let b = body.map(|b| b.0).unwrap_or_default();
    let s = studio(&app, &c, Utc::now());
    let show = |e: super::Email| Ok(Json(json!(e)));
    match action.as_str() {
        "submit" => show(s.submit(&key).await?),
        "approve" => show(s.approve(&key, b.note.as_deref()).await?),
        "reject" => show(s.reject(&key, b.note.as_deref().unwrap_or_default()).await?),
        "archive" => show(s.archive(&key, true).await?),
        "unarchive" => show(s.archive(&key, false).await?),
        "restore" => show(
            s.restore(
                &key,
                b.version.ok_or_else(|| Error::Invalid("say which version".into()))?,
            )
            .await?,
        ),
        "keep-variant" => show(s.keep_variant(&key, b.variant.as_deref().unwrap_or_default()).await?),
        "publish" => Ok(Json(json!(s.publish(&key, c.tenant_id).await?))),
        "check" => {
            let e = s.email(&key).await?;
            let (_, findings, _) = match s.build(&e.design).await {
                Ok(built) => built,
                Err(Error::Issues(i)) => return Ok(Json(json!({"publishable": false, "errors": i}))),
                Err(e) => return Err(e),
            };
            Ok(Json(json!({"publishable": true, "warnings": findings})))
        }
        "check-links" => {
            let e = s.email(&key).await?;
            let (lib, _) = s.library(&e.design).await?;
            let html = compile(&e.design, &lib, false).map_err(Error::Invalid)?.html;
            Ok(Json(json!({"findings": check::reachable(&html).await})))
        }
        "preview" => Ok(Json(json!(preview(&app, &c, &s, &key, &b).await?.0))),
        "test" => test(&app, &c, &s, &key, &b).await,
        _ => Err(Error::NotFound("action")),
    }
}

/// The email as one person would get it, filled in with real or sample data.
async fn preview(
    app: &App,
    c: &Caller,
    s: &Studio<'_>,
    key: &str,
    b: &Act,
) -> Result<(Value, crate::templates::Rendered), Error> {
    let design = match b.version {
        Some(v) => {
            let t = crate::templates::get(&app.pool, c.tenant_id, key, Some(v)).await?;
            let studio = t
                .studio
                .ok_or_else(|| Error::Conflict("that version was not made in the studio".into()))?;
            serde_json::from_value(studio.design).map_err(|e| Error::Invalid(e.to_string()))?
        }
        None => s.email(key).await?.design,
    };
    let one = one_of(&design, b.variant.as_deref(), b.language.as_deref())?;
    let (lib, _) = s.library(&one).await?;
    let compiled = compile(&one, &lib, false).map_err(Error::Invalid)?;
    let sample = &design.sample;
    let (customer, mut profile, mut event) = (
        b.customer_id.clone().unwrap_or_else(|| "preview".into()),
        b.profile.clone().unwrap_or_else(|| sample["profile"].clone()),
        b.event.clone().unwrap_or_else(|| sample["event"].clone()),
    );
    if let Some(id) = &b.customer_id {
        profile = app
            .profiles
            .profile(c.tenant_id, id)
            .await
            .map_err(|e| Error::Conflict(format!("{e:#}")))?;
        if profile.is_null() {
            return Err(Error::NotFound("customer"));
        }
        let latest: Option<Value> = sqlx::query_scalar(
            "SELECT data FROM event_inbox WHERE tenant_id=$1 AND customer_id=$2 AND ($3::text IS NULL OR event_type=$3)
             ORDER BY occurred_at DESC LIMIT 1",
        )
        .bind(c.tenant_id)
        .bind(id)
        .bind(&b.event_type)
        .fetch_optional(&app.pool)
        .await?;
        if b.event.is_none() {
            event = latest.unwrap_or(Value::Null);
        }
    }
    let vars = b.vars.clone().unwrap_or_else(|| sample["vars"].clone());
    let choice = Choice {
        variant: b.variant.clone().unwrap_or("A".into()),
        weight: 1,
        language: one.language.clone(),
        content: compiled,
    };
    let template = Template {
        key: key.into(),
        version: 0,
        content: crate::templates::NewTemplate {
            channel: crate::graph::Channel::Email,
            subject: None,
            body: choice.content.html.clone(),
            text: None,
            link: None,
        },
        created_by: String::new(),
        created_at: Utc::now(),
        studio: None,
        whatsapp: None,
    };
    let place = Place {
        execution: None,
        step: None,
    };
    let mut more = extras(
        &app.pool,
        c.tenant_id,
        &template,
        Some(&choice),
        &customer,
        &profile,
        &event,
        place,
    )
    .await?;
    more["journey"] = json!({"name": "Journey name", "step": "step", "version": 1});
    more["campaign"] = json!({"name": "Journey name"});
    let data = Data {
        customer_id: &customer,
        profile: &profile,
        event: &event,
        vars: &vars,
        more: &more,
    };
    let r = choice
        .content
        .render(&data)
        .map_err(|e| Error::Invalid(format!("for this person: {e}")))?;
    let r = crate::tracking::fill_links(&r, Some("#unsubscribe"), Some("#preferences")).map_err(Error::Invalid)?;
    Ok((
        json!({"subject": r.subject, "html": r.body, "text": r.text, "from": r.from, "preheader": choice.content.preheader,
        "variant": choice.variant, "language": one.language}),
        r,
    ))
}

/// Straight to the given addresses, which must be allowed in the settings.
async fn test(app: &App, c: &Caller, s: &Studio<'_>, key: &str, b: &Act) -> Reply {
    if c.sandbox.is_some() {
        return Err(Error::Conflict("a sandbox never sends email".into()));
    }
    let allowed = crate::quality::settings(&app.pool, s.tenant).await?.test_recipients;
    if b.to.is_empty() || b.to.len() > 5 {
        return Err(Error::Invalid("send a test to 1 to 5 addresses in 'to'".into()));
    }
    for to in &b.to {
        let address: lettre::Address = to
            .trim()
            .parse()
            .map_err(|_| Error::Invalid(format!("'{to}' is not an address")))?;
        let domain = format!("@{}", address.domain().to_ascii_lowercase());
        let fits = allowed
            .iter()
            .any(|a| a.eq_ignore_ascii_case(to.trim()) || a.eq_ignore_ascii_case(&domain));
        if !fits {
            return Err(Error::Conflict(format!(
                "{to} is not in the test recipients of the settings"
            )));
        }
    }
    let provider = esp::get(&app.pool, s.tenant)
        .await?
        .ok_or(Error::NotFound("email provider"))?;
    let (_, mut content) = preview(app, c, s, key, b).await?;
    content.subject = content.subject.map(|t| format!("[Test] {t}"));
    let mut sent = vec![];
    for to in &b.to {
        // The address goes where the provider's settings look for it.
        let profile = provider
            .config
            .address_path
            .iter()
            .rev()
            .fold(json!(to.trim()), |v, k| json!({k: v}));
        let m = Message::test(s.tenant, profile, content.clone());
        app.email
            .send(&provider.config, &m, None)
            .await
            .map_err(|e| Error::Conflict(e.to_string()))?;
        sent.push(to.trim().to_string());
    }
    let mut tx = app.pool.begin().await?;
    audit(
        &mut tx,
        s.now,
        s.tenant,
        s.actor,
        "email.test",
        key,
        json!({"to": sent, "variant": b.variant, "language": b.language}),
    )
    .await?;
    tx.commit().await?;
    Ok(Json(json!({"sent": sent})))
}

async fn brands(State(app): State<App>, c: Caller) -> Reply<Vec<super::SavedBrand>> {
    Ok(Json(studio(&app, &c, Utc::now()).brands().await?))
}
async fn save_brand(
    State(app): State<App>,
    c: Caller,
    Path(key): Path<String>,
    Json(b): Json<super::compile::Brand>,
) -> Reply<super::SavedBrand> {
    Ok(Json(studio(&app, &c, Utc::now()).save_brand(&key, &b).await?))
}
async fn remove_brand(State(app): State<App>, c: Caller, Path(key): Path<String>) -> Result<StatusCode, Error> {
    studio(&app, &c, Utc::now()).remove_brand(&key).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
struct Version {
    version: Option<i32>,
}
async fn components(State(app): State<App>, c: Caller) -> Reply<Vec<super::SavedComponent>> {
    Ok(Json(studio(&app, &c, Utc::now()).components().await?))
}
async fn component(
    State(app): State<App>,
    c: Caller,
    Path(key): Path<String>,
    Query(v): Query<Version>,
) -> Reply<super::SavedComponent> {
    Ok(Json(studio(&app, &c, Utc::now()).component(&key, v.version).await?))
}
async fn component_versions(
    State(app): State<App>,
    c: Caller,
    Path(key): Path<String>,
) -> Reply<Vec<super::SavedComponent>> {
    Ok(Json(studio(&app, &c, Utc::now()).component_versions(&key).await?))
}
async fn save_component(
    State(app): State<App>,
    c: Caller,
    Path(key): Path<String>,
    Json(b): Json<super::compile::Component>,
) -> Reply<super::SavedComponent> {
    Ok(Json(studio(&app, &c, Utc::now()).save_component(&key, b).await?))
}
async fn usage(State(app): State<App>, c: Caller, Path(key): Path<String>) -> Reply {
    Ok(Json(studio(&app, &c, Utc::now()).usage(&key).await?))
}
async fn roll_out(State(app): State<App>, c: Caller, Path(key): Path<String>) -> Reply<super::RollOut> {
    Ok(Json(studio(&app, &c, Utc::now()).roll_out(&key).await?))
}

async fn assets(State(app): State<App>, c: Caller) -> Reply {
    let list = studio(&app, &c, Utc::now()).assets().await?;
    let base = app.tracking.as_ref().map(|t| t.base().to_string());
    let shown: Vec<Value> = list
        .into_iter()
        .map(|a| {
            let url = base.as_ref().map(|b| format!("{b}/v1/media/{}/{}", a.id, a.name));
            let mut v = json!(a);
            v["url"] = json!(url);
            v
        })
        .collect();
    Ok(Json(json!(shown)))
}
#[derive(Deserialize)]
struct Upload {
    name: Option<String>,
}
async fn upload(State(app): State<App>, c: Caller, Query(q): Query<Upload>, body: Bytes) -> Result<Response, Error> {
    let base = app.tracking.as_ref().map(|t| t.base().to_string()).ok_or_else(|| {
        Error::Conflict("images need an address mail apps can reach: set PYOUTREACH_PUBLIC_URL".into())
    })?;
    let a = studio(&app, &c, Utc::now())
        .upload(q.name.as_deref().unwrap_or("image"), &body)
        .await?;
    let mut v = json!(a);
    v["url"] = json!(format!("{base}/v1/media/{}/{}", a.id, a.name));
    Ok((StatusCode::CREATED, Json(v)).into_response())
}
#[derive(Deserialize)]
struct Force {
    #[serde(default)]
    force: bool,
}
async fn remove_asset(
    State(app): State<App>,
    c: Caller,
    Path(id): Path<Uuid>,
    Query(f): Query<Force>,
) -> Result<StatusCode, Error> {
    studio(&app, &c, Utc::now()).remove_asset(id, f.force).await?;
    Ok(StatusCode::NO_CONTENT)
}
async fn media(State(app): State<App>, Path((id, _)): Path<(Uuid, String)>) -> Result<Response, Error> {
    let (kind, bytes) = super::asset_bytes(&app.pool, id).await?;
    let headers = [
        (header::CONTENT_TYPE, kind),
        (header::CACHE_CONTROL, "public, max-age=31536000, immutable".into()),
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff".into()),
    ];
    Ok((headers, bytes).into_response())
}

// ---- Products ----

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Product {
    id: String,
    title: String,
    url: Option<String>,
    image: Option<String>,
    price: Option<f64>,
    was: Option<f64>,
    currency: Option<String>,
    #[serde(default)]
    categories: Vec<String>,
    #[serde(default)]
    rank: f64,
    #[serde(default = "yes")]
    available: bool,
}
fn yes() -> bool {
    true
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Products {
    products: Vec<Product>,
}

async fn save_products(State(app): State<App>, c: Caller, Json(b): Json<Products>) -> Reply {
    if b.products.len() > 5000 {
        return Err(Error::Invalid("send at most 5000 products at a time".into()));
    }
    let web = |u: &Option<String>| {
        u.as_deref()
            .is_none_or(|u| u.starts_with("https://") || u.starts_with("http://"))
    };
    for p in &b.products {
        if p.id.is_empty()
            || p.id.len() > 200
            || p.title.trim().is_empty()
            || !web(&p.url)
            || !web(&p.image)
            || !p.rank.is_finite()
        {
            return Err(Error::Invalid(format!(
                "product '{}' needs an id, a title, and web addresses for url and image",
                p.id
            )));
        }
    }
    let now = Utc::now();
    let mut tx = app.pool.begin().await?;
    for p in &b.products {
        sqlx::query(
            "INSERT INTO products VALUES ($1,$2,$3,$4,$5,$6,$7,upper($8),$9,$10,$11,$12) ON CONFLICT (tenant_id, id) DO UPDATE SET
                title=$3, url=$4, image=$5, price=$6, was=$7, currency=upper($8), categories=$9, rank=$10, available=$11, updated_at=$12",
        )
        .bind(c.tenant_id)
        .bind(&p.id)
        .bind(p.title.trim())
        .bind(&p.url)
        .bind(&p.image)
        .bind(p.price)
        .bind(p.was)
        .bind(&p.currency)
        .bind(&p.categories)
        .bind(p.rank)
        .bind(p.available)
        .bind(now)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(Json(json!({"saved": b.products.len()})))
}

#[derive(Deserialize)]
struct ProductQuery {
    category: Option<String>,
    search: Option<String>,
    limit: Option<i64>,
}
async fn products(State(app): State<App>, c: Caller, Query(q): Query<ProductQuery>) -> Reply {
    let rows: Vec<Value> = sqlx::query_scalar(
        "SELECT jsonb_strip_nulls(jsonb_build_object('id', id, 'title', title, 'url', url, 'image', image, 'price', price, 'was', was,
            'currency', currency, 'categories', categories, 'rank', rank, 'available', available, 'updated_at', updated_at))
         FROM products WHERE tenant_id=$1 AND ($2::text IS NULL OR $2 = ANY(categories))
           AND ($3::text IS NULL OR strpos(lower(title), lower($3)) > 0) ORDER BY rank DESC, id LIMIT $4",
    )
    .bind(c.tenant_id)
    .bind(&q.category)
    .bind(&q.search)
    .bind(q.limit.unwrap_or(100).clamp(1, 1000))
    .fetch_all(&app.pool)
    .await?;
    Ok(Json(json!(rows)))
}
async fn remove_product(State(app): State<App>, c: Caller, Path(id): Path<String>) -> Result<StatusCode, Error> {
    let n = sqlx::query("DELETE FROM products WHERE tenant_id=$1 AND id=$2")
        .bind(c.tenant_id)
        .bind(&id)
        .execute(&app.pool)
        .await?
        .rows_affected();
    if n == 0 {
        return Err(Error::NotFound("product"));
    }
    Ok(StatusCode::NO_CONTENT)
}
