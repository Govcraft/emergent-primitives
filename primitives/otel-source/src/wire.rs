//! OTLP/HTTP framing and responses. Never echo a decoder error or request bytes.
use crate::config::Signal;
use axum::{
    Json,
    http::{HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use flate2::read::MultiGzDecoder;
use opentelemetry_proto::tonic::collector::{
    logs::v1::{ExportLogsPartialSuccess, ExportLogsServiceResponse},
    metrics::v1::{ExportMetricsPartialSuccess, ExportMetricsServiceResponse},
    trace::v1::{ExportTracePartialSuccess, ExportTraceServiceResponse},
};
use prost::Message;
use serde::{Serialize, de::DeserializeOwned};
use serde_json::json;
use std::io::Read;

pub const MAX_BODY: usize = 1024 * 1024;
const PROTOBUF: &str = "application/x-protobuf";
const PARTIAL: &str = "publication interrupted after first acknowledgements";

#[derive(Clone, Copy, Debug)]
pub enum Encoding {
    Json,
    Protobuf,
}

impl Encoding {
    pub fn parse(header: &HeaderValue) -> Result<Self, ExportError> {
        let media_type = header
            .to_str()
            .ok()
            .and_then(|s| s.split(';').next())
            .map(str::trim)
            .ok_or(ExportError::Unsupported)?;
        if media_type.eq_ignore_ascii_case("application/json") {
            Ok(Self::Json)
        } else if media_type.eq_ignore_ascii_case(PROTOBUF) {
            Ok(Self::Protobuf)
        } else {
            Err(ExportError::Unsupported)
        }
    }

    pub fn decode<T: Message + Default + DeserializeOwned>(
        self,
        bytes: &[u8],
    ) -> Result<T, ExportError> {
        match self {
            Self::Json if bytes.trim_ascii_start().first() == Some(&b'{') => {
                serde_json::from_slice(bytes).map_err(|_| ExportError::Malformed)
            }
            Self::Json => Err(ExportError::Malformed),
            Self::Protobuf => T::decode(bytes).map_err(|_| ExportError::Malformed),
        }
    }

    pub fn success(self, signal: Signal, rejected: usize) -> Response {
        if rejected == 0 {
            return match self {
                Self::Json => Json(json!({})).into_response(),
                Self::Protobuf => protobuf(Vec::new()),
            };
        }
        if matches!(self, Self::Json) {
            let key = match signal {
                Signal::Logs => "rejectedLogRecords",
                Signal::Traces => "rejectedSpans",
                Signal::Metrics => "rejectedDataPoints",
            };
            // The JSON mapping for protobuf int64 is a decimal string.
            return Json(json!({"partialSuccess": {
                (key): rejected.to_string(),
                "errorMessage": PARTIAL
            }}))
            .into_response();
        }
        let payload = match signal {
            Signal::Logs => ExportLogsServiceResponse {
                partial_success: Some(ExportLogsPartialSuccess {
                    rejected_log_records: rejected as i64,
                    error_message: PARTIAL.into(),
                }),
            }
            .encode_to_vec(),
            Signal::Traces => ExportTraceServiceResponse {
                partial_success: Some(ExportTracePartialSuccess {
                    rejected_spans: rejected as i64,
                    error_message: PARTIAL.into(),
                }),
            }
            .encode_to_vec(),
            Signal::Metrics => ExportMetricsServiceResponse {
                partial_success: Some(ExportMetricsPartialSuccess {
                    rejected_data_points: rejected as i64,
                    error_message: PARTIAL.into(),
                }),
            }
            .encode_to_vec(),
        };
        protobuf(payload)
    }
}

fn protobuf(bytes: Vec<u8>) -> Response {
    ([(header::CONTENT_TYPE, PROTOBUF)], bytes).into_response()
}

pub fn inflate(bytes: &[u8]) -> Result<Vec<u8>, ExportError> {
    let mut body = Vec::new();
    MultiGzDecoder::new(bytes)
        .take(MAX_BODY as u64 + 1)
        .read_to_end(&mut body)
        .map_err(|_| ExportError::Malformed)?;
    if body.len() > MAX_BODY {
        return Err(ExportError::TooLarge);
    }
    Ok(body)
}

/// google.rpc.Status without the optional repeated details.
#[derive(Message, Serialize)]
pub struct Status {
    #[prost(int32, tag = "1")]
    pub code: i32,
    #[prost(string, tag = "2")]
    pub message: String,
}

#[derive(Debug)]
pub enum ExportError {
    NotFound,
    WrongMethod,
    Malformed,
    TooLarge,
    Unauthorized,
    Unsupported,
    TimedOut,
    Busy,
    Unavailable,
}

impl ExportError {
    pub fn response(self, encoding: Encoding) -> Response {
        let (status, code, message) = match self {
            Self::NotFound => (StatusCode::NOT_FOUND, 5, "unknown OTLP endpoint"),
            Self::WrongMethod => (StatusCode::METHOD_NOT_ALLOWED, 12, "use POST for OTLP"),
            Self::Malformed => (StatusCode::BAD_REQUEST, 3, "invalid OTLP request"),
            Self::TooLarge => (
                StatusCode::PAYLOAD_TOO_LARGE,
                8,
                "OTLP request exceeds limit",
            ),
            Self::Unauthorized => (StatusCode::UNAUTHORIZED, 16, "bearer token required"),
            Self::Unsupported => (
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                3,
                "unsupported OTLP encoding",
            ),
            Self::TimedOut => (StatusCode::REQUEST_TIMEOUT, 4, "request body timed out"),
            Self::Busy => (StatusCode::TOO_MANY_REQUESTS, 8, "receiver busy"),
            Self::Unavailable => (
                StatusCode::SERVICE_UNAVAILABLE,
                14,
                "publication unavailable",
            ),
        };
        let error = Status {
            code,
            message: message.into(),
        };
        let mut response = match encoding {
            Encoding::Json => Json(error).into_response(),
            Encoding::Protobuf => protobuf(error.encode_to_vec()),
        };
        *response.status_mut() = status;
        match self {
            Self::WrongMethod => {
                response
                    .headers_mut()
                    .insert(header::ALLOW, HeaderValue::from_static("POST"));
            }
            Self::Unauthorized => {
                response
                    .headers_mut()
                    .insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
            }
            Self::Busy | Self::Unavailable => {
                response
                    .headers_mut()
                    .insert(header::RETRY_AFTER, HeaderValue::from_static("1"));
            }
            _ => {}
        }
        response
    }
}
