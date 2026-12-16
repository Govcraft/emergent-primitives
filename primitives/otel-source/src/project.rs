//! Project approved metadata into payloads only. No exporter-controlled field is
//! copied to an Emergent envelope, including the topic and correlation fields.
use crate::{
    config::{Attributes, Signal},
    wire::{Encoding, ExportError, MAX_BODY},
};
use opentelemetry_proto::tonic::{
    collector::{
        logs::v1::ExportLogsServiceRequest, metrics::v1::ExportMetricsServiceRequest,
        trace::v1::ExportTraceServiceRequest,
    },
    common::v1::{KeyValue, any_value::Value as Scalar},
    logs::v1::LogRecord,
    metrics::v1::{Metric, NumberDataPoint, metric::Data, number_data_point::Value as Number},
    resource::v1::Resource,
    trace::v1::Span,
};
use serde_json::{Map, Value, json};
use std::collections::BTreeSet;

const MAX_RECORDS: usize = 512;
const MAX_FIELD: usize = 1024;

fn bounded(text: &str) -> Result<&str, ExportError> {
    if text.len() > MAX_FIELD {
        return Err(ExportError::TooLarge);
    }
    Ok(text)
}

fn select(values: &[KeyValue], keys: &BTreeSet<String>) -> Result<Value, ExportError> {
    let mut selected = Map::new();
    for kv in values.iter().filter(|kv| keys.contains(&kv.key)) {
        let value = match kv.value.as_ref().and_then(|item| item.value.as_ref()) {
            Some(Scalar::StringValue(text)) => Value::from(bounded(text)?),
            Some(Scalar::BoolValue(value)) => Value::from(*value),
            Some(Scalar::IntValue(value)) => Value::from(*value),
            Some(Scalar::DoubleValue(value)) if value.is_finite() => Value::from(*value),
            // An allowed key never grants access to nested fields or binary data.
            _ => continue,
        };
        if selected.insert(kv.key.clone(), value).is_some() {
            return Err(ExportError::Malformed);
        }
    }
    Ok(Value::Object(selected))
}

fn resource(value: Option<Resource>, policy: &Attributes) -> Result<Value, ExportError> {
    select(&value.unwrap_or_default().attributes, &policy.resource)
}

fn id(bytes: &[u8], size: usize) -> Result<String, ExportError> {
    if bytes.len() != size || bytes.iter().all(|b| *b == 0) {
        return Err(ExportError::Malformed);
    }
    Ok(hex::encode(bytes))
}

fn optional_id(bytes: &[u8], size: usize) -> Result<Option<String>, ExportError> {
    (!bytes.is_empty()).then(|| id(bytes, size)).transpose()
}

fn log(record: LogRecord, policy: &Attributes) -> Result<Value, ExportError> {
    let attrs = select(&record.attributes, &policy.record)?;
    let name = if record.event_name.is_empty() {
        attrs.get("event.name").and_then(Value::as_str)
    } else {
        Some(bounded(&record.event_name)?)
    };
    // OTLP treats missing or invalid IDs on a log as no association.
    // The trace and span IDs on a span itself are mandatory.
    Ok(json!({
        "name": name,
        "attributes": attrs,
        "trace_id": id(&record.trace_id, 16).ok(),
        "span_id": id(&record.span_id, 8).ok(),
        "time_unix_nano": record.time_unix_nano.to_string(),
        "observed_time_unix_nano": record.observed_time_unix_nano.to_string(),
        "severity_number": record.severity_number,
    }))
}

fn span(span: Span, policy: &Attributes) -> Result<Value, ExportError> {
    if span.name.is_empty() || span.start_time_unix_nano > span.end_time_unix_nano {
        return Err(ExportError::Malformed);
    }
    Ok(json!({
        "name": bounded(&span.name)?,
        "attributes": select(&span.attributes, &policy.record)?,
        "trace_id": id(&span.trace_id, 16)?,
        "span_id": id(&span.span_id, 8)?,
        "parent_span_id": optional_id(&span.parent_span_id, 8)?,
        "time_unix_nano": span.start_time_unix_nano.to_string(),
        "end_time_unix_nano": span.end_time_unix_nano.to_string(),
        "kind": span.kind,
        "status_code": span.status.map(|status| status.code).unwrap_or_default(),
    }))
}

/// Validate the entire request before sending any payloads. A large shared
/// resource can amplify a small export into hundreds of large messages.
struct Batch<'a> {
    policy: &'a Attributes,
    events: Vec<Value>,
    remaining: usize,
}

impl Batch<'_> {
    fn push(&mut self, mut event: Value, resource: &Value) -> Result<(), ExportError> {
        if self.events.len() >= MAX_RECORDS {
            return Err(ExportError::TooLarge);
        }
        event["resource_attributes"] = resource.clone();
        let size = serde_json::to_vec(&event)
            .map_err(|_| ExportError::Malformed)?
            .len();
        self.remaining = self
            .remaining
            .checked_sub(size)
            .ok_or(ExportError::TooLarge)?;
        self.events.push(event);
        Ok(())
    }

    fn logs(&mut self, request: ExportLogsServiceRequest) -> Result<(), ExportError> {
        for group in request.resource_logs {
            let resource = resource(group.resource, self.policy)?;
            for scope in group.scope_logs {
                for record in scope.log_records {
                    self.push(log(record, self.policy)?, &resource)?;
                }
            }
        }
        Ok(())
    }

    fn traces(&mut self, request: ExportTraceServiceRequest) -> Result<(), ExportError> {
        for group in request.resource_spans {
            let resource = resource(group.resource, self.policy)?;
            for scope in group.scope_spans {
                for record in scope.spans {
                    self.push(span(record, self.policy)?, &resource)?;
                }
            }
        }
        Ok(())
    }

    fn metrics(&mut self, request: ExportMetricsServiceRequest) -> Result<(), ExportError> {
        for group in request.resource_metrics {
            let resource = resource(group.resource, self.policy)?;
            for scope in group.scope_metrics {
                for metric in scope.metrics {
                    self.metric(metric, &resource)?;
                }
            }
        }
        Ok(())
    }

    fn metric(&mut self, metric: Metric, resource: &Value) -> Result<(), ExportError> {
        if metric.name.is_empty() {
            return Err(ExportError::Malformed);
        }
        let name = bounded(&metric.name)?;
        let unit = bounded(&metric.unit)?;
        let mut point =
            |mut payload: Value, attrs: &[KeyValue], start: u64, time: u64, flags: u32| {
                payload["name"] = Value::from(name);
                payload["unit"] = Value::from(unit);
                payload["start_time_unix_nano"] = Value::String(start.to_string());
                payload["time_unix_nano"] = Value::String(time.to_string());
                payload["flags"] = Value::from(flags);
                payload["attributes"] = select(attrs, &self.policy.record)?;
                self.push(payload, resource)
            };

        match metric.data.ok_or(ExportError::Malformed)? {
            Data::Gauge(gauge) => {
                for p in gauge.data_points {
                    point(
                        json!({"kind": "gauge", "value": number(&p)?}),
                        &p.attributes,
                        p.start_time_unix_nano,
                        p.time_unix_nano,
                        p.flags,
                    )?;
                }
            }
            Data::Sum(sum) => {
                for p in sum.data_points {
                    point(
                        json!({"kind": "sum", "value": number(&p)?,
                        "aggregation_temporality": sum.aggregation_temporality,
                        "is_monotonic": sum.is_monotonic}),
                        &p.attributes,
                        p.start_time_unix_nano,
                        p.time_unix_nano,
                        p.flags,
                    )?;
                }
            }
            Data::Histogram(histogram) => {
                for p in histogram.data_points {
                    point(
                        json!({"kind": "histogram", "count": p.count, "sum": p.sum, "min": p.min, "max": p.max,
                        "aggregation_temporality": histogram.aggregation_temporality}),
                        &p.attributes,
                        p.start_time_unix_nano,
                        p.time_unix_nano,
                        p.flags,
                    )?;
                }
            }
            Data::ExponentialHistogram(histogram) => {
                for p in histogram.data_points {
                    point(
                        json!({"kind": "exponential_histogram", "count": p.count, "sum": p.sum, "min": p.min, "max": p.max,
                        "aggregation_temporality": histogram.aggregation_temporality}),
                        &p.attributes,
                        p.start_time_unix_nano,
                        p.time_unix_nano,
                        p.flags,
                    )?;
                }
            }
            Data::Summary(summary) => {
                for p in summary.data_points {
                    point(
                        json!({"kind": "summary", "count": p.count, "sum": p.sum}),
                        &p.attributes,
                        p.start_time_unix_nano,
                        p.time_unix_nano,
                        p.flags,
                    )?;
                }
            }
        }
        Ok(())
    }
}

fn number(point: &NumberDataPoint) -> Result<Value, ExportError> {
    // OTLP's NO_RECORDED_VALUE flag identifies a missing/stale point.
    if point.flags & 1 != 0 {
        return Ok(Value::Null);
    }
    match point.value {
        Some(Number::AsInt(value)) => Ok(Value::from(value)),
        Some(Number::AsDouble(value)) if value.is_finite() => Ok(Value::from(value)),
        _ => Err(ExportError::Malformed),
    }
}

pub fn project(
    signal: Signal,
    encoding: Encoding,
    bytes: &[u8],
    policy: &Attributes,
) -> Result<Vec<Value>, ExportError> {
    let mut batch = Batch {
        policy,
        events: Vec::new(),
        remaining: MAX_BODY * 4,
    };
    match signal {
        Signal::Logs => batch.logs(encoding.decode(bytes)?)?,
        Signal::Traces => batch.traces(encoding.decode(bytes)?)?,
        Signal::Metrics => batch.metrics(encoding.decode(bytes)?)?,
    }
    Ok(batch.events)
}
