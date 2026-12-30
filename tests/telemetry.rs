//! What leaves for an observability tool, seen by a stand-in for one.
//! One test, as a program has one subscriber.

use std::sync::{Arc, Mutex};

use axum::body::Bytes;
use axum::extract::OriginalUri;
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{get, post};
use axum::{middleware, Router};
use opentelemetry_proto::tonic::collector::logs::v1::ExportLogsServiceRequest;
use opentelemetry_proto::tonic::collector::trace::v1::ExportTraceServiceRequest;
use prost::Message as _;
use pyoutreach::telemetry;
use tracing::Instrument as _;

type Seen = Arc<Mutex<Vec<(String, HeaderMap, Bytes)>>>;

async fn serve(app: Router) -> String {
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let at = format!("http://{}", l.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    at
}

#[tokio::test(flavor = "multi_thread")]
async fn errors_logs_and_traces_are_sent_without_anybody_in_them() {
    let seen = Seen::default();
    let keep = seen.clone();
    let collector = serve(Router::new().fallback(
        move |OriginalUri(uri): OriginalUri, headers: HeaderMap, body: Bytes| async move {
            keep.lock().unwrap().push((uri.path().to_string(), headers, body));
        },
    ))
    .await;
    std::env::remove_var("RUST_LOG");
    std::env::set_var("OTEL_EXPORTER_OTLP_ENDPOINT", &collector);
    std::env::set_var("OTEL_EXPORTER_OTLP_HEADERS", "dd-api-key=k1");
    let running = telemetry::start("pyoutreach", "9.9", "off").unwrap();

    // A sister product, which must see the same trace.
    let app = Router::new()
        .route(
            "/v1/customers/:id",
            get(|| async {
                tracing::error!(
                    error = "ann@example.com said no",
                    customer_no = 7,
                    "could not write to +491701234567"
                );
                tracing::debug!("not at this level");
                let sent = telemetry::headers()["traceparent"].to_str().unwrap().to_string();
                (StatusCode::BAD_GATEWAY, sent)
            }),
        )
        .route("/healthz", get(|| async { "ok" }))
        .route("/v1/none", post(|| async {}))
        .layer(middleware::from_fn(telemetry::requests));
    let app = serve(app).await;
    let http = reqwest::Client::new();
    let trace = "0af7651916cd43dd8448eb211c80319c";
    let passed_on = http
        .get(format!("{app}/v1/customers/ann-the-first?key=hidden"))
        .header("traceparent", format!("00-{trace}-b7ad6b7169203331-01"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    http.get(format!("{app}/healthz")).send().await.unwrap();
    async { tracing::warn!("a slow one") }
        .instrument(telemetry::work("send a message", "m-1"))
        .await;
    tokio::spawn(async { panic!("the text of ann's message") })
        .await
        .unwrap_err();
    running.stop().await;

    let seen = seen.lock().unwrap();
    assert!(seen.iter().all(|(_, h, _)| h["dd-api-key"] == "k1"));
    let bodies = |path: &'static str| seen.iter().filter(move |s| s.0 == path).map(|s| s.2.clone());
    let spans: Vec<_> = bodies("/v1/traces")
        .flat_map(|b| ExportTraceServiceRequest::decode(b).unwrap().resource_spans)
        .inspect(|r| assert!(format!("{:?}", r.resource).contains("pyoutreach")))
        .flat_map(|r| r.scope_spans)
        .flat_map(|s| s.spans)
        .collect();
    let names: Vec<_> = spans.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(names, ["GET /v1/customers/:id", "send a message"]);
    assert_eq!(hex::encode(&spans[0].trace_id), trace);
    assert_eq!(hex::encode(&spans[0].parent_span_id), "b7ad6b7169203331");
    assert_eq!(spans[0].status.as_ref().unwrap().code, 2);
    assert_eq!(passed_on, format!("00-{trace}-{}-01", hex::encode(&spans[0].span_id)));

    let logs: Vec<_> = bodies("/v1/logs")
        .flat_map(|b| ExportLogsServiceRequest::decode(b).unwrap().resource_logs)
        .flat_map(|r| r.scope_logs)
        .flat_map(|s| s.log_records)
        .collect();
    let texts: Vec<_> = logs.iter().map(|l| format!("{:?}", l.body)).collect();
    assert_eq!(logs.len(), 3, "{texts:?}");
    assert!(texts[0].contains("could not write to [number]"), "{texts:?}");
    assert_eq!(
        (logs[0].severity_text.as_str(), hex::encode(&logs[0].trace_id)),
        ("ERROR", trace.into())
    );
    assert_eq!(logs[0].span_id, spans[0].span_id);
    assert_eq!(logs[1].trace_id, spans[1].trace_id);
    assert!(texts[2].contains("a task panicked"));
    let all = format!("{spans:?}{logs:?}");
    assert!(all.contains("[email] said no") && all.contains("customer_no"));
    for private in ["ann", "4917", "hidden", "healthz"] {
        assert!(!all.replace("channels", "").contains(private), "{private} left: {all}");
    }
}
