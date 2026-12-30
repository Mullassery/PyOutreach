//! Errors, logs and traces for an observability tool, in OpenTelemetry's own
//! format (OTLP over HTTP). Off unless `OTEL_EXPORTER_OTLP_ENDPOINT` is set;
//! logs on stderr stay as they are. See docs/OBSERVABILITY.md.
//!
//! The same file is in PyOutreach, PyCustomerHub and Squid-CRM, as each is
//! its own product and none imports another's code. Keep the copies alike.
//!
//! Addresses, message text and keys must not leave with a log line. Spans
//! carry only what is set here, and every log text goes through [`scrub`].

use std::fmt;
use std::time::{Duration, SystemTime};

use anyhow::Context as _;
use axum::extract::{MatchedPath, Request};
use axum::http::HeaderMap;
use axum::middleware::Next;
use axum::response::Response;
use opentelemetry::logs::{AnyValue, LogRecord, Logger, LoggerProvider, Severity};
use opentelemetry::propagation::TextMapPropagator;
use opentelemetry::trace::TracerProvider;
use opentelemetry_http::{Bytes, HeaderExtractor, HeaderInjector, HttpClient, HttpError};
use opentelemetry_otlp::{LogExporter, SpanExporter, WithHttpConfig};
use opentelemetry_sdk::logs::{SdkLogger, SdkLoggerProvider};
use opentelemetry_sdk::propagation::TraceContextPropagator;
use opentelemetry_sdk::trace::SdkTracerProvider;
use opentelemetry_sdk::Resource;
use tracing::field::{Field, Visit};
use tracing::{Event, Instrument, Level, Span, Subscriber};
use tracing_opentelemetry::OpenTelemetrySpanExt;
use tracing_subscriber::filter::{filter_fn, EnvFilter, FilterExt};
use tracing_subscriber::layer::{Context, SubscriberExt};
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::Layer;

/// Spans made here have this target, and only those are sent. Libraries put
/// whole addresses with their query into theirs.
const SPANS: &str = "telemetry";
/// How long stopping waits for what has not been sent yet.
const LAST_WORDS: Duration = Duration::from_secs(5);

fn var(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.trim().is_empty())
}

/// What is running, to be stopped before the program ends.
#[derive(Default)]
pub struct Telemetry {
    traces: Option<SdkTracerProvider>,
    logs: Option<SdkLoggerProvider>,
}

/// Starts logging to stderr, and sending if an address is set. `usual` is what
/// stderr shows without `RUST_LOG`. Call it inside the Tokio runtime, once.
pub fn start(service: &'static str, version: &'static str, usual: &str) -> anyhow::Result<Telemetry> {
    let levels = |usual: &str| EnvFilter::try_from_default_env().unwrap_or_else(|_| usual.into());
    let ours = |target: &str| target == SPANS;
    let screen = tracing_subscriber::fmt::layer()
        .with_writer(std::io::stderr)
        .with_filter(levels(usual).and(filter_fn(move |m| !ours(m.target()))));

    let telemetry = providers(service, version)?;
    let traces = telemetry.traces.as_ref().map(|p| {
        tracing_opentelemetry::layer()
            .with_tracer(p.tracer(service))
            .with_filter(filter_fn(move |m| m.is_span() && ours(m.target())))
    });
    let logs = telemetry.logs.as_ref().map(|p| {
        // What the sending itself has to say must not be sent.
        let own = |t: &str| {
            ["opentelemetry", "hyper", "reqwest", "h2", "rustls"]
                .iter()
                .any(|p| t.starts_with(p))
        };
        Logs(p.logger(service)).with_filter(levels("info").and(filter_fn(move |m| m.is_event() && !own(m.target()))))
    });
    tracing_subscriber::registry()
        .with(screen)
        .with(traces)
        .with(logs)
        .init();
    if telemetry.logs.is_some() {
        let before = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |p| {
            // Without the message: it can hold any value.
            let at = p
                .location()
                .map(|l| format!("{}:{}", l.file(), l.line()))
                .unwrap_or_default();
            tracing::error!(at, "a task panicked");
            before(p);
        }));
    }
    Ok(telemetry)
}

fn providers(service: &'static str, version: &'static str) -> anyhow::Result<Telemetry> {
    let all = var("OTEL_EXPORTER_OTLP_ENDPOINT").is_some();
    let wanted = |signal: &str| {
        (all || var(&format!("OTEL_EXPORTER_OTLP_{signal}_ENDPOINT")).is_some())
            && var(&format!("OTEL_{signal}_EXPORTER")).as_deref() != Some("none")
    };
    if var("OTEL_SDK_DISABLED").is_some_and(|v| v.eq_ignore_ascii_case("true")) {
        return Ok(Telemetry::default());
    }
    let mut resource = Resource::builder().with_attribute(opentelemetry::KeyValue::new("service.version", version));
    let named = var("OTEL_RESOURCE_ATTRIBUTES").is_some_and(|a| a.contains("service.name="));
    if var("OTEL_SERVICE_NAME").is_none() && !named {
        resource = resource.with_service_name(service);
    }
    let resource = resource.build();
    let mut on = Telemetry::default();
    if wanted("TRACES") {
        let exporter = SpanExporter::builder()
            .with_http()
            .with_http_client(Http::new()?)
            .build()
            .context("OTEL_EXPORTER_OTLP_* is not valid for traces; only http/protobuf is spoken")?;
        on.traces = Some(
            SdkTracerProvider::builder()
                .with_batch_exporter(exporter)
                .with_resource(resource.clone())
                .build(),
        );
    }
    if wanted("LOGS") {
        let exporter = LogExporter::builder()
            .with_http()
            .with_http_client(Http::new()?)
            .build()
            .context("OTEL_EXPORTER_OTLP_* is not valid for logs; only http/protobuf is spoken")?;
        on.logs = Some(
            SdkLoggerProvider::builder()
                .with_batch_exporter(exporter)
                .with_resource(resource)
                .build(),
        );
    }
    Ok(on)
}

impl Telemetry {
    /// Sends what is left. Never holds the program up for long.
    pub async fn stop(self) {
        // Their stopping blocks, and the sending needs the runtime.
        let done = tokio::task::spawn_blocking(move || {
            if let Some(p) = self.traces {
                p.shutdown_with_timeout(LAST_WORDS).ok();
            }
            if let Some(p) = self.logs {
                p.shutdown_with_timeout(LAST_WORDS).ok();
            }
        });
        tokio::time::timeout(LAST_WORDS * 2, done).await.ok();
    }
}

/// The exporters work on threads of their own, and the client needs Tokio.
#[derive(Debug)]
struct Http {
    client: reqwest::Client,
    runtime: tokio::runtime::Handle,
}

impl Http {
    fn new() -> anyhow::Result<Http> {
        Ok(Http {
            client: reqwest::Client::builder()
                .timeout(Duration::from_secs(10))
                .redirect(reqwest::redirect::Policy::none())
                .build()?,
            runtime: tokio::runtime::Handle::current(),
        })
    }
}

#[async_trait::async_trait]
impl HttpClient for Http {
    async fn send_bytes(&self, request: axum::http::Request<Bytes>) -> Result<Response<Bytes>, HttpError> {
        let request = reqwest::Request::try_from(request)?;
        let client = self.client.clone();
        self.runtime
            .spawn(async move {
                let r = client.execute(request).await?;
                let mut answer = Response::new(Bytes::new());
                *answer.status_mut() = r.status();
                *answer.headers_mut() = r.headers().clone();
                *answer.body_mut() = r.bytes().await?;
                Ok::<_, HttpError>(answer)
            })
            .await?
    }
}

/// Sends log lines, with texts scrubbed.
struct Logs(SdkLogger);

impl<S: Subscriber> Layer<S> for Logs {
    fn on_event(&self, event: &Event<'_>, _: Context<'_, S>) {
        struct Fields<'a, R>(&'a mut R);
        impl<R: LogRecord> Fields<'_, R> {
            fn text(&mut self, field: &Field, value: &str) {
                match field.name() {
                    "message" => self.0.set_body(AnyValue::from(scrub(value))),
                    // The name observability tools look for.
                    "error" => self.0.add_attribute("exception.message", scrub(value)),
                    name => self.0.add_attribute(name, scrub(value)),
                }
            }
        }
        impl<R: LogRecord> Visit for Fields<'_, R> {
            fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
                self.text(field, &format!("{value:?}"));
            }
            fn record_str(&mut self, field: &Field, value: &str) {
                self.text(field, value);
            }
            fn record_i64(&mut self, field: &Field, value: i64) {
                self.0.add_attribute(field.name(), value);
            }
            fn record_u64(&mut self, field: &Field, value: u64) {
                self.0.add_attribute(field.name(), value as i64);
            }
            fn record_f64(&mut self, field: &Field, value: f64) {
                self.0.add_attribute(field.name(), value);
            }
            fn record_bool(&mut self, field: &Field, value: bool) {
                self.0.add_attribute(field.name(), value);
            }
        }
        let meta = event.metadata();
        let mut record = self.0.create_log_record();
        record.set_timestamp(SystemTime::now());
        record.set_target(meta.target());
        record.set_severity_text(meta.level().as_str());
        record.set_severity_number(match *meta.level() {
            Level::ERROR => Severity::Error,
            Level::WARN => Severity::Warn,
            Level::INFO => Severity::Info,
            Level::DEBUG => Severity::Debug,
            Level::TRACE => Severity::Trace,
        });
        event.record(&mut Fields(&mut record));
        self.0.emit(record);
    }
}

/// Takes out of a text what could name a person or open a door: email
/// addresses, telephone numbers, long keys, and what follows the `?` in a
/// link. Ids in the form of a UUID stay, to find things by.
pub fn scrub(text: &str) -> String {
    let inside = |c: char| c.is_alphanumeric() || "@.+-_:/?&=%#~*!$".contains(c);
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(c) = rest.chars().next() {
        let end = rest.find(|c| !inside(c)).unwrap_or(rest.len());
        if end == 0 {
            out.push(c);
            rest = &rest[c.len_utf8()..];
            continue;
        }
        word(&rest[..end], &mut out);
        rest = &rest[end..];
    }
    // A number written in groups: "+49 170 123 45 67".
    let mut from = 0;
    while let Some(at) = out[from..].find('+').map(|i| i + from) {
        let group = |c: char| c.is_ascii_digit() || " -.()/".contains(c);
        let len = out[at + 1..].find(|c| !group(c)).unwrap_or(out.len() - at - 1);
        let digits = out[at + 1..at + 1 + len].chars().filter(char::is_ascii_digit).count();
        if digits >= 7 {
            let last = out[..at + 1 + len].rfind(|c: char| c.is_ascii_digit()).unwrap_or(at);
            out.replace_range(at..=last, "[number]");
        }
        from = at + 1;
    }
    out
}

fn word(word: &str, out: &mut String) {
    if let Some(scheme) = word.find("://") {
        let end = word.find(['?', '#']).unwrap_or(word.len());
        // What stands before an @ in the host is a name and a password.
        let host = scheme + 3;
        let start = word[host..end].find('/').map_or(end, |i| host + i);
        let host = word[host..start].rfind('@').map_or(host, |i| host + i + 1);
        out.push_str(&word[..scheme + 3]);
        for (i, part) in word[host..end].split('/').enumerate() {
            if i > 0 {
                out.push('/');
                plain(part, out);
            } else {
                out.push_str(part);
            }
        }
        if end < word.len() {
            out.push_str("?...");
        }
        return;
    }
    for part in word.split_inclusive(['=', ':', '/', '&', '?']) {
        let cut = part.trim_end_matches(['=', ':', '/', '&', '?']);
        plain(cut, out);
        out.push_str(&part[cut.len()..]);
    }
}

fn plain(word: &str, out: &mut String) {
    let uuid = word.len() == 36 && word.bytes().filter(|b| *b == b'-').count() == 4;
    let digits = word.bytes().filter(u8::is_ascii_digit).count();
    let core = word.trim_matches(|c: char| !c.is_alphanumeric());
    let hidden = if uuid {
        None
    } else if word.find('@').is_some_and(|i| i > 0 && i + 1 < word.len()) {
        Some("[email]")
    } else if core.len() >= 7 && core.bytes().all(|b| b.is_ascii_digit()) {
        Some("[number]")
    } else if core.len() >= 20 && digits >= 3 && !core.contains('.') || core.len() >= 40 && digits >= 3 {
        Some("[secret]")
    } else {
        None
    };
    match hidden {
        Some(h) => {
            out.push_str(h);
            // The full stop after it.
            out.push_str(&word[word.trim_end_matches(|c: char| !c.is_alphanumeric()).len()..]);
        }
        None => out.push_str(word),
    }
}

/// Middleware: one span for each request, which carries on the caller's trace.
/// Named after the route, never the path, as that can hold a customer's id.
pub async fn requests(request: Request, next: Next) -> Response {
    let route = request
        .extensions()
        .get::<MatchedPath>()
        .map(|p| p.as_str().to_string());
    let quiet = |r: &str| r.contains("health") || r.contains("ready") || r.ends_with("/metrics");
    if route.as_deref().is_some_and(quiet) {
        return next.run(request).await;
    }
    let (method, route) = (request.method().to_string(), route.unwrap_or_else(|| "(none)".into()));
    let span = tracing::info_span!(
        target: SPANS,
        "request",
        otel.name = format!("{method} {route}"),
        otel.kind = "server",
        otel.status_code = tracing::field::Empty,
        http.request.method = method,
        http.route = route,
        http.response.status_code = tracing::field::Empty,
    );
    let caller = TraceContextPropagator::new().extract(&HeaderExtractor(request.headers()));
    span.set_parent(caller).ok();
    let response = next.run(request).instrument(span.clone()).await;
    span.record("http.response.status_code", response.status().as_u16() as i64);
    if response.status().is_server_error() {
        span.record("otel.status_code", "ERROR");
    }
    response
}

/// A span for a piece of work that no request asked for. `what` is a fixed
/// text, `id` the row it is about.
pub fn work(what: &'static str, id: impl fmt::Display) -> Span {
    tracing::info_span!(target: SPANS, "work", otel.name = what, otel.kind = "internal", id = %id)
}

/// Goes with every call to a sister product, so that both sides are one trace.
/// Empty when nothing is sent.
pub fn headers() -> HeaderMap {
    let mut headers = HeaderMap::new();
    TraceContextPropagator::new().inject_context(&Span::current().context(), &mut HeaderInjector(&mut headers));
    headers.remove("tracestate");
    headers
}

#[cfg(test)]
mod tests {
    use super::scrub;

    #[test]
    fn a_log_text_names_nobody_and_opens_nothing() {
        for (before, after) in [
            ("no answer from ann@example.com, again", "no answer from [email], again"),
            ("to 491701234567: refused", "to [number]: refused"),
            ("to +491701234567.", "to [number]."),
            ("call +49 (170) 123-45 67 now", "call [number] now"),
            ("phone=491701234567", "phone=[number]"),
            (
                "error sending request for url (https://g.example/v23.0/1055501234567/messages?access_token=EAAG1)",
                "error sending request for url (https://g.example/v23.0/[number]/messages?...)",
            ),
            (
                "postgres://me:secret@db.example:5432/x is away",
                "postgres://db.example:5432/x is away",
            ),
            ("Bearer EAAtest0test0test0test012", "Bearer [secret]"),
            ("eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.abc", "[secret]"),
        ] {
            assert_eq!(scrub(before), after);
        }
        for same in [
            "journey 6f1c2a44-91c1-4d0e-8f6e-0d1f0b1a2c3d stopped at 2026-12-30T01:34:26Z",
            "HTTP status client error (404 Not Found) for url (http://127.0.0.1:8080/profiles/lookup)",
            "a journey_executions row, code 131026, src/channels/conversations.rs:707",
            "Größe: 12 €, ok",
        ] {
            assert_eq!(scrub(same), same);
        }
    }
}
