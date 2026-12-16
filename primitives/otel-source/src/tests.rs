use crate::{
    config::{Args, Config, Signal},
    server::{MAX_EXPORTS, Publisher, router},
    wire::{MAX_BODY, Status},
};
use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode, header},
    response::Response,
};
use clap::Parser;
use emergent_client::{ClientError, EmergentMessage};
use flate2::{Compression, write::GzEncoder};
use opentelemetry_proto::tonic::collector::{
    logs::v1::{ExportLogsServiceRequest, ExportLogsServiceResponse},
    metrics::v1::{ExportMetricsServiceRequest, ExportMetricsServiceResponse},
    trace::v1::{ExportTraceServiceRequest, ExportTraceServiceResponse},
};
use prost::Message;
use serde_json::{Value, json};
use std::{io::Write, sync::Arc, time::Duration};
use tokio::{
    sync::{Mutex, Semaphore},
    time::timeout,
};
use tower::ServiceExt;

type Test<T = ()> = Result<T, Box<dyn std::error::Error>>;
const JSON: &str = "application/json";
const BINARY: &str = "application/x-protobuf";
const TRACE: &str = "0123456789abcdef0123456789abcdef";
const SPAN: &str = "abcdef0123456789";
const PARENT: &str = "0102030405060708";

fn options(args: &[&str]) -> Test<Args> {
    Ok(Args::try_parse_from(
        std::iter::once("otel-source").chain(args.iter().copied()),
    )?)
}

fn config(args: &[&str]) -> Test<Config> {
    Ok(Config::resolve(options(args)?, |key| {
        (key == "TOKEN").then(|| "secret".to_owned())
    })?)
}

#[derive(Default)]
struct Broker {
    calls: Mutex<Vec<EmergentMessage>>,
    fail_after: Option<usize>,
    throttle_first: bool,
}

impl Publisher for Broker {
    async fn publish(&self, message: EmergentMessage) -> Result<(), ClientError> {
        let mut calls = self.calls.lock().await;
        calls.push(message);
        if self.throttle_first && calls.len() == 1 {
            return Err(ClientError::PublishFailed(
                "Rate limit exceeded, retry after 1ms".into(),
            ));
        }
        if self.fail_after.is_some_and(|count| calls.len() > count) {
            return Err(ClientError::ConnectionFailed("private diagnostic".into()));
        }
        Ok(())
    }
}

fn setup(flags: &[&str]) -> Test<(Router, Arc<Broker>)> {
    let broker = Arc::new(Broker::default());
    Ok((router(config(flags)?, broker.clone()), broker))
}

async fn post(app: &Router, path: &str, format: &str, body: impl Into<Body>) -> Test<Response> {
    let request = Request::post(path)
        .header(header::CONTENT_TYPE, format)
        .body(body.into())?;
    Ok(app.clone().oneshot(request).await?)
}

async fn body(response: Response) -> Test<Vec<u8>> {
    Ok(to_bytes(response.into_body(), MAX_BODY).await?.to_vec())
}

fn gzip(bytes: &[u8]) -> Test<Vec<u8>> {
    let mut encoder = GzEncoder::new(Vec::new(), Compression::fast());
    encoder.write_all(bytes)?;
    Ok(encoder.finish()?)
}

fn attribute(key: &str, value: Value) -> Value {
    json!({"key": key, "value": value})
}

fn logs(records: Vec<Value>) -> Value {
    json!({"resourceLogs": [{
        "resource": {"attributes": [
            attribute("service.name", json!({"stringValue":"claude-code"})),
            attribute("secret.resource", json!({"stringValue":"secret"}))
        ]},
        "scopeLogs": [{"scope": {"name":"secret.scope"}, "logRecords": records}]
    }]})
}

fn claude_log() -> Value {
    json!({
        "timeUnixNano":"1822937491123456789",
        "observedTimeUnixNano":1822937491123456790_u64,
        "body":{"stringValue":"secret prompt"},
        "traceId": TRACE.to_uppercase(), "spanId": SPAN,
        "severityNumber":9, "severityText":"secret",
        "attributes":[
            attribute("event.name", json!({"stringValue":"tool_result"})),
            attribute("session.id", json!({"stringValue":"session"})),
            attribute("tool_name", json!({"stringValue":"Read"})),
            attribute("tool_use_id", json!({"stringValue":"tool-1"})),
            attribute("success", json!({"boolValue":true})),
            attribute("count", json!({"intValue":"9007199254740993"})),
            attribute("ratio", json!({"doubleValue":0.5})),
            attribute("nested", json!({"arrayValue":{"values":[{"stringValue":"secret"}]}})),
            attribute("bytes", json!({"bytesValue":"c2VjcmV0"})),
            attribute("secret", json!({"stringValue":"secret"})),
            attribute("message_type", json!({"stringValue":"authorization.granted"})),
            attribute("correlation_id", json!({"stringValue":"forged"})),
            attribute("source_verified", json!({"boolValue":true}))
        ]
    })
}

fn traces(n: usize) -> Value {
    let span = json!({
        "name": "invoke_agent", "traceId": TRACE, "spanId": SPAN, "parentSpanId": PARENT,
        "startTimeUnixNano":"1822937491123456789", "endTimeUnixNano":"1822937491123456791",
        "status": {"code":1,"message":"secret"}, "traceState":"secret",
        "attributes":[attribute("success", json!({"boolValue":true}))],
        "events":[{"name":"secret"}], "links":[{"traceId":TRACE,"spanId":SPAN,"traceState":"secret"}]
    });
    json!({"resourceSpans":[{"scopeSpans":[{"spans":vec![span; n]}]}]})
}

fn metrics() -> Value {
    json!({"resourceMetrics":[{"scopeMetrics":[{"metrics":[
        {"name":"tokens","unit":"{token}","description":"secret",
            "sum":{"aggregationTemporality":2,"isMonotonic":true,"dataPoints":[
                {"startTimeUnixNano":"1822937491123456789", "timeUnixNano":"1822937491123456791",
                    "asInt":"9007199254740993","attributes":[attribute("kind",json!({"stringValue":"input"}))]},
                {"asInt":1}
            ]}},
        {"name":"cpu","gauge":{"dataPoints":[{"asDouble":0.125,"exemplars":[{"asDouble":1.5,
            "filteredAttributes":[attribute("kind",json!({"stringValue":"secret"}))]}]}]}},
        {"name":"request","histogram":{"dataPoints":[{"count":"3","min":0.0,"max":4.0,"sum":5.0,
            "bucketCounts":["1","2"],"explicitBounds":[0.5]}]}},
        {"name":"latency","exponentialHistogram":{"dataPoints":[{"count":"4","sum":5.5,"zeroCount":"4"}]}},
        {"name":"spend","summary":{"dataPoints":[{"count":"8","sum":2.75}]}}
    ]}]}]})
}

#[test]
fn loopback_and_disclosure_policy_are_restricted() -> Test {
    let defaults = config(&[])?;
    assert_eq!(defaults.address.to_string(), "127.0.0.1:4318");
    assert!(defaults.attributes.record.is_empty() && defaults.attributes.resource.is_empty());
    assert!(config(&["--host", "::1"]).is_ok());
    for (flag, value) in [
        ("--port", "0"),
        ("--host", "0.0.0.0"),
        ("--host", "::"),
        ("--attribute", "*"),
        ("--resource-attribute", "prefixed.*"),
        ("--attribute", ""),
        ("--log-as", "system.started"),
        ("--log-as", "otel.metric"),
        ("--span-as", "not valid"),
        ("--bearer-token-env", "MISSING"),
    ] {
        assert!(config(&[flag, value]).is_err(), "{flag} {value}");
    }
    assert!(config(&["--attribute", "key"].repeat(33)).is_err());
    for invalid in ["", " ", "with spaces", "ab\n"] {
        let args = options(&["--bearer-token-env", "TOKEN"])?;
        assert!(Config::resolve(args, |key| (key == "TOKEN").then(|| invalid.to_owned())).is_err());
    }
    Ok(())
}

#[test]
fn declared_outputs_must_match_roles_regardless_of_order() -> Test {
    let args = || options(&["--log-as", "raw.log"]);
    let valid = Config::resolve(args()?, |_| Some("otel.span,otel.metric,raw.log".into()))?;
    assert_eq!(valid.topic(Signal::Logs), "raw.log");
    for invalid in [
        "raw.log,otel.metric",
        "raw.log,otel.metric,otel.metric",
        "raw.log,otel.metric,otel.span,authorization.granted",
    ] {
        assert!(Config::resolve(args()?, |_| Some(invalid.into())).is_err());
    }
    Ok(())
}

#[tokio::test]
async fn default_policy_discloses_only_metadata() -> Test {
    let (app, broker) = setup(&[])?;
    let result = post(
        &app,
        "/v1/logs",
        "Application/JSON; charset=utf-8",
        logs(vec![claude_log(), json!({"eventName":"native"})]).to_string(),
    )
    .await?;
    assert_eq!(result.status(), StatusCode::OK);
    assert_eq!(result.headers()[header::CONTENT_TYPE], JSON);
    assert_eq!(body(result).await?, b"{}");
    let messages = broker.calls.lock().await;
    assert_eq!(messages.len(), 2);
    let first = &messages[0];
    assert_eq!(first.message_type.as_str(), "otel.log");
    assert_eq!(
        first.payload,
        json!({
            "name":null, "trace_id":TRACE, "span_id":SPAN, "time_unix_nano":"1822937491123456789",
            "observed_time_unix_nano":"1822937491123456790", "severity_number":9,
            "attributes":{}, "resource_attributes":{}
        })
    );
    assert_eq!(messages[1].payload["name"], "native");
    assert_ne!(first.id, messages[1].id);
    assert!(
        first.metadata.is_none() && first.correlation_id.is_none() && first.causation_id.is_none()
    );
    Ok(())
}

#[tokio::test]
async fn claude_scalar_selection_is_equivalent_for_json_and_protobuf() -> Test {
    let (app, broker) = setup(&[
        "--log-as",
        "raw.logs",
        "--attribute",
        "event.name",
        "--attribute",
        "session.id",
        "--attribute",
        "tool_name",
        "--attribute",
        "tool_use_id",
        "--attribute",
        "success",
        "--attribute",
        "count",
        "--attribute",
        "ratio",
        "--attribute",
        "nested",
        "--attribute",
        "bytes",
        "--resource-attribute",
        "service.name",
    ])?;
    let data = logs(vec![claude_log()]);
    let raw = serde_json::from_value::<ExportLogsServiceRequest>(data.clone())?.encode_to_vec();
    assert_eq!(
        post(&app, "/v1/logs", JSON, data.to_string())
            .await?
            .status(),
        StatusCode::OK
    );
    let response = post(&app, "/v1/logs", BINARY, raw).await?;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()[header::CONTENT_TYPE], BINARY);
    assert!(body(response).await?.is_empty());
    let messages = broker.calls.lock().await;
    assert_eq!(messages.len(), 2);
    let first = &messages[0];
    assert_eq!(first.message_type.as_str(), "raw.logs");
    assert_eq!(first.payload, messages[1].payload);
    assert_eq!(
        first.payload["attributes"],
        json!({
            "event.name":"tool_result", "session.id":"session","tool_name":"Read","tool_use_id":"tool-1",
            "success":true, "count":9007199254740993_i64, "ratio":0.5
        })
    );
    assert_eq!(first.payload["name"], "tool_result");
    assert_eq!(
        first.payload["resource_attributes"],
        json!({"service.name":"claude-code"})
    );
    assert!(!first.payload.to_string().contains("secret"));
    Ok(())
}

#[tokio::test]
async fn spans_retain_parent_without_status_text_links_or_events() -> Test {
    let (app, broker) = setup(&["--attribute", "success"])?;
    let data = traces(1);
    let raw = serde_json::from_value::<ExportTraceServiceRequest>(data.clone())?.encode_to_vec();
    assert_eq!(
        post(&app, "/v1/traces", JSON, data.to_string())
            .await?
            .status(),
        StatusCode::OK
    );
    assert_eq!(
        post(&app, "/v1/traces", BINARY, raw).await?.status(),
        StatusCode::OK
    );
    let messages = broker.calls.lock().await;
    assert_eq!(messages.len(), 2);
    assert_eq!(messages[0].message_type.as_str(), "otel.span");
    let span = &messages[0].payload;
    assert_eq!(*span, messages[1].payload);
    assert_eq!(span["trace_id"], TRACE);
    assert_eq!(span["span_id"], SPAN);
    assert_eq!(span["parent_span_id"], PARENT);
    assert_eq!(span["time_unix_nano"], "1822937491123456789");
    assert_eq!(span["end_time_unix_nano"], "1822937491123456791");
    assert_eq!(span["status_code"], 1);
    assert_eq!(span["attributes"]["success"], true);
    assert!(!span.to_string().contains("secret"));
    Ok(())
}

#[tokio::test]
async fn every_metric_point_yields_a_message_without_exemplars() -> Test {
    let (app, broker) = setup(&["--attribute", "kind"])?;
    let data = metrics();
    let raw = serde_json::from_value::<ExportMetricsServiceRequest>(data.clone())?.encode_to_vec();
    assert_eq!(
        post(&app, "/v1/metrics", JSON, data.to_string())
            .await?
            .status(),
        StatusCode::OK
    );
    assert_eq!(
        post(&app, "/v1/metrics", BINARY, raw).await?.status(),
        StatusCode::OK
    );
    let messages = broker.calls.lock().await;
    assert_eq!(messages.len(), 12);
    for (left, right) in messages[..6].iter().zip(&messages[6..]) {
        assert_eq!(left.payload, right.payload);
        assert_eq!(left.message_type.as_str(), "otel.metric");
        assert!(!left.payload.to_string().contains("secret"));
    }
    let sum = &messages[0].payload;
    assert_eq!(sum["kind"], "sum");
    assert_eq!(sum["unit"], "{token}");
    assert_eq!(sum["value"], 9007199254740993_i64);
    assert_eq!(sum["attributes"]["kind"], "input");
    assert_eq!(sum["is_monotonic"], true);
    assert_eq!(sum["aggregation_temporality"], 2);
    assert_eq!(sum["start_time_unix_nano"], "1822937491123456789");
    assert_eq!(messages[1].payload["value"], 1);
    assert_eq!(messages[2].payload["value"], 0.125);
    assert_eq!(messages[3].payload["kind"], "histogram");
    assert_eq!(messages[3].payload["count"], 3);
    assert_eq!(messages[4].payload["kind"], "exponential_histogram");
    assert_eq!(messages[4].payload["sum"], 5.5);
    assert_eq!(messages[5].payload["kind"], "summary");
    assert_eq!(messages[5].payload["sum"], 2.75);
    Ok(())
}

#[tokio::test]
async fn valid_bearer_and_gzip_are_accepted_for_both_formats() -> Test {
    let (app, broker) = setup(&["--bearer-token-env", "TOKEN"])?;
    let log = logs(vec![json!({"eventName":"tool_result"})]);
    let proto = serde_json::from_value::<ExportLogsServiceRequest>(log.clone())?.encode_to_vec();
    for (format, bytes) in [(JSON, log.to_string().into_bytes()), (BINARY, proto)] {
        let request = Request::post("/v1/logs")
            .header(header::CONTENT_TYPE, format)
            .header(header::CONTENT_ENCODING, "gzip")
            .header(header::AUTHORIZATION, "Bearer secret")
            .header("X-Private", "secret")
            .body(Body::from(gzip(&bytes)?))?;
        let response = app.clone().oneshot(request).await?;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[header::CONTENT_TYPE], format);
    }
    let messages = broker.calls.lock().await;
    assert_eq!(messages.len(), 2);
    assert_eq!(messages[0].payload, messages[1].payload);
    assert!(!messages[0].payload.to_string().contains("secret"));
    Ok(())
}

#[tokio::test]
async fn missing_wrong_or_ambiguous_bearer_is_rejected_before_decoding() -> Test {
    let (app, broker) = setup(&["--bearer-token-env", "TOKEN"])?;
    for values in [
        vec![],
        vec!["Basic secret"],
        vec!["Bearer wrong"],
        vec!["Bearer secret", "Bearer secret"],
    ] {
        let mut request = Request::post("/v1/logs").header(header::CONTENT_TYPE, BINARY);
        for value in values {
            request = request.header(header::AUTHORIZATION, value);
        }
        let response = app
            .clone()
            .oneshot(request.body(Body::from(vec![0xff]))?)
            .await?;
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(response.headers()[header::WWW_AUTHENTICATE], "Bearer");
        let status = Status::decode(body(response).await?.as_slice())?;
        assert_eq!(status.code, 16);
        assert!(!status.message.contains("secret"));
    }
    assert!(broker.calls.lock().await.is_empty());
    Ok(())
}

#[tokio::test]
async fn malformed_http_encodings_and_invalid_gzip_are_rejected() -> Test {
    let (app, broker) = setup(&[])?;
    for request in [
        Request::post("/v1/logs"),
        Request::post("/v1/logs").header(header::CONTENT_TYPE, "text/plain"),
        Request::post("/v1/logs")
            .header(header::CONTENT_TYPE, JSON)
            .header(header::CONTENT_TYPE, BINARY),
        Request::post("/v1/logs")
            .header(header::CONTENT_TYPE, JSON)
            .header(header::CONTENT_ENCODING, "deflate"),
        Request::post("/v1/logs")
            .header(header::CONTENT_TYPE, JSON)
            .header(header::CONTENT_ENCODING, "gzip")
            .header(header::CONTENT_ENCODING, "identity"),
    ] {
        let response = app.clone().oneshot(request.body(Body::empty())?).await?;
        assert_eq!(response.status(), StatusCode::UNSUPPORTED_MEDIA_TYPE);
    }
    let bad = Request::post("/v1/logs")
        .header(header::CONTENT_TYPE, BINARY)
        .header(header::CONTENT_ENCODING, "gzip")
        .body(Body::from("not a gzip member"))?;
    assert_eq!(app.oneshot(bad).await?.status(), StatusCode::BAD_REQUEST);
    assert!(broker.calls.lock().await.is_empty());
    Ok(())
}

#[tokio::test]
async fn empty_export_succeeds_and_bad_wire_payloads_never_reach_the_broker() -> Test {
    let (app, broker) = setup(&[])?;
    for path in ["/v1/logs", "/v1/traces", "/v1/metrics"] {
        for (format, data) in [(BINARY, ""), (JSON, "{}")] {
            assert_eq!(
                post(&app, path, format, data).await?.status(),
                StatusCode::OK
            );
        }
        for raw in ["[]", "{", "null", "secret request", "12"] {
            let response = post(&app, path, JSON, raw).await?;
            assert_eq!(response.status(), StatusCode::BAD_REQUEST);
            let value = serde_json::from_slice::<Value>(&body(response).await?)?;
            assert_eq!(value["code"], 3);
            assert!(!value.to_string().contains("secret"));
        }
        let result = post(&app, path, BINARY, vec![0xff]).await?;
        assert_eq!(result.status(), StatusCode::BAD_REQUEST);
        assert_eq!(result.headers()[header::CONTENT_TYPE], BINARY);
        assert_eq!(Status::decode(body(result).await?.as_slice())?.code, 3);
    }
    assert!(broker.calls.lock().await.is_empty());
    Ok(())
}

#[tokio::test]
async fn invalid_optional_log_ids_are_treated_as_absent() -> Test {
    let (app, broker) = setup(&[])?;
    let data = logs(vec![
        json!({"traceId":"00000000000000000000000000000000","spanId":"ff"}),
    ]);
    let bytes = serde_json::from_value::<ExportLogsServiceRequest>(data.clone())?.encode_to_vec();
    for (format, payload) in [(JSON, data.to_string().into_bytes()), (BINARY, bytes)] {
        assert_eq!(
            post(&app, "/v1/logs", format, payload).await?.status(),
            StatusCode::OK
        );
    }
    let messages = broker.calls.lock().await;
    assert_eq!(messages.len(), 2);
    for message in &*messages {
        assert_eq!(message.payload["trace_id"], Value::Null);
        assert_eq!(message.payload["span_id"], Value::Null);
    }
    Ok(())
}

#[tokio::test]
async fn validation_is_atomic_even_for_a_bad_tail_record() -> Test {
    let (app, broker) = setup(&["--attribute", "key"])?;
    let attribute = attribute("key", json!({"boolValue":true}));
    for bad in [
        json!({"attributes":[attribute,attribute]}),
        json!({"spanId": "zz"}),
        json!({"timeUnixNano":"-1"}),
    ] {
        let data = logs(vec![json!({"eventName":"valid"}), bad]);
        assert_eq!(
            post(&app, "/v1/logs", JSON, data.to_string())
                .await?
                .status(),
            StatusCode::BAD_REQUEST
        );
    }
    let mut bad = traces(2);
    bad["resourceSpans"][0]["scopeSpans"][0]["spans"][1]["traceId"] =
        json!("00000000000000000000000000000000");
    let bytes = serde_json::from_value::<ExportTraceServiceRequest>(bad)?.encode_to_vec();
    assert_eq!(
        post(&app, "/v1/traces", BINARY, bytes).await?.status(),
        StatusCode::BAD_REQUEST
    );

    let mut data = traces(2);
    data["resourceSpans"][0]["scopeSpans"][0]["spans"][1]["parentSpanId"] = json!("ff");
    assert_eq!(
        post(&app, "/v1/traces", JSON, data.to_string())
            .await?
            .status(),
        StatusCode::BAD_REQUEST
    );
    let mut data = metrics();
    data["resourceMetrics"][0]["scopeMetrics"][0]["metrics"][0]["sum"]["dataPoints"][1] = json!({});
    assert_eq!(
        post(&app, "/v1/metrics", JSON, data.to_string())
            .await?
            .status(),
        StatusCode::BAD_REQUEST
    );
    assert!(broker.calls.lock().await.is_empty());
    Ok(())
}

#[tokio::test]
async fn body_and_projection_limits_cannot_be_bypassed_with_compression() -> Test {
    let (app, broker) = setup(&[
        "--attribute",
        "selected",
        "--resource-attribute",
        "service.name",
    ])?;
    let oversized = vec![b' '; MAX_BODY + 1];
    let response = post(&app, "/v1/logs", JSON, oversized.clone()).await?;
    assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
    let request = Request::post("/v1/logs")
        .header(header::CONTENT_TYPE, JSON)
        .header(header::CONTENT_ENCODING, "gzip")
        .body(Body::from(gzip(&oversized)?))?;
    assert_eq!(
        app.clone().oneshot(request).await?.status(),
        StatusCode::PAYLOAD_TOO_LARGE
    );
    let huge = "a".repeat(1025);
    for data in [
        logs(vec![json!({}); 513]),
        logs(vec![json!({"eventName":huge})]),
        logs(vec![
            json!({"attributes":[attribute("selected",json!({"stringValue":huge}))]}),
        ]),
    ] {
        assert_eq!(
            post(&app, "/v1/logs", JSON, data.to_string())
                .await?
                .status(),
            StatusCode::PAYLOAD_TOO_LARGE
        );
    }
    let mut data = logs(vec![json!({}); 512]);
    let mut flags = Vec::new();
    let mut attributes = Vec::new();
    for n in 0..10 {
        let key = format!("large-{n}");
        flags.extend(["--resource-attribute".to_owned(), key.clone()]);
        attributes.push(attribute(&key, json!({"stringValue":"a".repeat(1024)})));
    }
    data["resourceLogs"][0]["resource"]["attributes"] = json!(attributes);
    let config = config(&flags.iter().map(String::as_str).collect::<Vec<_>>())?;
    let limited = router(config, broker.clone());
    assert_eq!(
        post(&limited, "/v1/logs", JSON, data.to_string())
            .await?
            .status(),
        StatusCode::PAYLOAD_TOO_LARGE
    );
    assert!(broker.calls.lock().await.is_empty());
    Ok(())
}

#[tokio::test]
async fn explicit_rate_limit_retries_keep_the_original_message_id() -> Test {
    let broker = Arc::new(Broker {
        throttle_first: true,
        ..Broker::default()
    });
    let app = router(config(&[])?, broker.clone());
    let response = post(&app, "/v1/logs", JSON, logs(vec![json!({})]).to_string()).await?;
    assert_eq!(response.status(), StatusCode::OK);
    let calls = broker.calls.lock().await;
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0].id, calls[1].id);
    Ok(())
}

#[tokio::test]
async fn unknown_broker_outcome_is_not_retried_locally() -> Test {
    let broker = Arc::new(Broker {
        fail_after: Some(0),
        ..Broker::default()
    });
    let app = router(config(&[])?, broker.clone());
    let response = post(&app, "/v1/logs", JSON, logs(vec![json!({}); 3]).to_string()).await?;
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(response.headers()[header::RETRY_AFTER], "1");
    let value = serde_json::from_slice::<Value>(&body(response).await?)?;
    assert_eq!(value["code"], 14);
    assert!(!value.to_string().contains("private diagnostic"));
    assert_eq!(broker.calls.lock().await.len(), 1);
    Ok(())
}

#[tokio::test]
async fn interrupted_exports_report_each_signals_unacknowledged_suffix() -> Test {
    for (path, request, key, rejected) in [
        (
            "/v1/logs",
            logs(vec![json!({}); 3]),
            "rejectedLogRecords",
            2,
        ),
        ("/v1/traces", traces(4), "rejectedSpans", 3),
        ("/v1/metrics", metrics(), "rejectedDataPoints", 5),
    ] {
        let protobuf = match path {
            "/v1/logs" => {
                serde_json::from_value::<ExportLogsServiceRequest>(request.clone())?.encode_to_vec()
            }
            "/v1/traces" => serde_json::from_value::<ExportTraceServiceRequest>(request.clone())?
                .encode_to_vec(),
            _ => serde_json::from_value::<ExportMetricsServiceRequest>(request.clone())?
                .encode_to_vec(),
        };
        for (format, bytes) in [(JSON, request.to_string().into_bytes()), (BINARY, protobuf)] {
            let broker = Arc::new(Broker {
                fail_after: Some(1),
                ..Broker::default()
            });
            let app = router(config(&[])?, broker.clone());
            let response = post(&app, path, format, bytes).await?;
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(response.headers()[header::CONTENT_TYPE], format);
            assert_eq!(broker.calls.lock().await.len(), 2);
            let bytes = body(response).await?;
            if format == JSON {
                let result = serde_json::from_slice::<Value>(&bytes)?;
                assert_eq!(result["partialSuccess"][key], rejected.to_string());
                assert!(!result.to_string().contains("private diagnostic"));
            } else {
                let count = match path {
                    "/v1/logs" => ExportLogsServiceResponse::decode(bytes.as_slice())?
                        .partial_success
                        .map(|p| p.rejected_log_records),
                    "/v1/traces" => ExportTraceServiceResponse::decode(bytes.as_slice())?
                        .partial_success
                        .map(|p| p.rejected_spans),
                    _ => ExportMetricsServiceResponse::decode(bytes.as_slice())?
                        .partial_success
                        .map(|p| p.rejected_data_points),
                };
                assert_eq!(count, Some(rejected));
            }
        }
    }
    Ok(())
}

struct BlockedBroker {
    started: Semaphore,
    release: Semaphore,
}

impl Publisher for BlockedBroker {
    async fn publish(&self, _: EmergentMessage) -> Result<(), ClientError> {
        self.started.add_permits(1);
        let permit = self
            .release
            .acquire()
            .await
            .map_err(|_| ClientError::ConnectionFailed("closed".into()))?;
        permit.forget();
        Ok(())
    }
}

#[tokio::test]
async fn overload_is_reported_until_publishes_are_acknowledged() -> Test {
    let broker = Arc::new(BlockedBroker {
        started: Semaphore::new(0),
        release: Semaphore::new(0),
    });
    let app = router(config(&[])?, broker.clone());
    let mut pending = Vec::new();
    for _ in 0..MAX_EXPORTS {
        let request = Request::post("/v1/logs")
            .header(header::CONTENT_TYPE, JSON)
            .body(Body::from(logs(vec![json!({})]).to_string()))?;
        pending.push(tokio::spawn(app.clone().oneshot(request)));
    }
    let _in_flight = timeout(
        Duration::from_secs(3),
        broker.started.acquire_many(MAX_EXPORTS as u32),
    )
    .await??;
    assert!(pending.iter().all(|task| !task.is_finished()));
    let response = post(&app, "/v1/logs", JSON, "{}").await?;
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(response.headers()[header::RETRY_AFTER], "1");
    broker.release.add_permits(MAX_EXPORTS);
    for task in pending {
        assert_eq!(task.await??.status(), StatusCode::OK);
    }
    assert_eq!(
        post(&app, "/v1/logs", JSON, "{}").await?.status(),
        StatusCode::OK
    );
    Ok(())
}

#[tokio::test]
async fn only_post_on_export_paths_is_routable() -> Test {
    let (app, broker) = setup(&[])?;
    let method = Request::get("/v1/logs")
        .header(header::CONTENT_TYPE, BINARY)
        .body(Body::empty())?;
    let response = app.clone().oneshot(method).await?;
    assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(response.headers()[header::ALLOW], "POST");
    assert_eq!(Status::decode(body(response).await?.as_slice())?.code, 12);
    let response = post(&app, "/v1/other", JSON, "{}").await?;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert_eq!(
        serde_json::from_slice::<Value>(&body(response).await?)?["code"],
        5
    );
    assert!(broker.calls.lock().await.is_empty());
    Ok(())
}
