//! Shared utilities for API handlers.

use axum::{
    http::StatusCode,
    response::{sse::Event, IntoResponse, Json},
};
use base64::Engine;
use std::time::{SystemTime, UNIX_EPOCH};
use tracing::warn;

use super::types::{ErrorDetail, ErrorResponse};
use crate::proto::ImageData;

pub(crate) fn err_response(
    status: StatusCode,
    message: String,
    error_type: &str,
) -> axum::response::Response {
    let body = ErrorResponse {
        error: ErrorDetail {
            message,
            error_type: error_type.to_string(),
        },
    };
    (status, Json(body)).into_response()
}

/// Convert a MITM-captured upstream error from Google into an HTTP response.
/// Maps Google's HTTP status codes and preserves the error message.
pub(crate) fn upstream_err_response(
    err: &crate::mitm::store::UpstreamError,
) -> axum::response::Response {
    // Map Google's status code to HTTP status
    let status = StatusCode::from_u16(err.status).unwrap_or(StatusCode::BAD_GATEWAY);

    // Map Google error status to OpenAI-style error type
    let error_type = match err.error_status.as_deref() {
        Some("INVALID_ARGUMENT") => "invalid_request_error",
        Some("RESOURCE_EXHAUSTED") => "rate_limit_error",
        Some("PERMISSION_DENIED") | Some("UNAUTHENTICATED") => "authentication_error",
        Some("NOT_FOUND") => "not_found_error",
        Some("INTERNAL") | Some("UNAVAILABLE") => "server_error",
        _ => "upstream_error",
    };

    let message = err
        .message
        .clone()
        .unwrap_or_else(|| format!("Google API returned HTTP {}", err.status));

    err_response(status, message, error_type)
}

pub(crate) fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

pub(crate) fn responses_sse_event(event_type: &str, data: serde_json::Value) -> Event {
    Event::default()
        .event(event_type)
        .data(serde_json::to_string(&data).unwrap())
}

// ─── Image extraction ────────────────────────────────────────────────────────

/// Parse a base64 data URI like `data:image/png;base64,iVBOR...` into ImageData.
/// Also accepts plain URLs (returns None — we only support inline base64).
pub(crate) fn parse_data_uri(url: &str) -> Option<ImageData> {
    // data:image/png;base64,<data>
    let rest = url.strip_prefix("data:")?;
    let (header, b64) = rest.split_once(";base64,")?;
    let mime_type = header.to_string();

    match base64::engine::general_purpose::STANDARD.decode(b64) {
        Ok(data) => {
            tracing::info!(mime = %mime_type, size = data.len(), "Decoded inline image");
            Some(ImageData { mime_type, data })
        }
        Err(e) => {
            warn!(error = %e, "Failed to decode base64 image data");
            None
        }
    }
}

/// Extract an image from an OpenAI content array item.
///
/// Supports:
/// - Chat Completions: `{"type": "image_url", "image_url": {"url": "data:..."}}`
/// - Responses API:    `{"type": "input_image", "image_url": "data:..."}` or
///                     `{"type": "input_image", "url": "data:..."}`
pub(crate) fn extract_image_from_content(item: &serde_json::Value) -> Option<ImageData> {
    let item_type = item["type"].as_str().unwrap_or("");

    match item_type {
        // OpenAI Chat Completions format
        "image_url" => {
            let url = item["image_url"]["url"].as_str()?;
            parse_data_uri(url)
        }
        // OpenAI Responses API format
        "input_image" => {
            let url = item["image_url"]
                .as_str()
                .or_else(|| item["url"].as_str())?;
            parse_data_uri(url)
        }
        _ => None,
    }
}

/// Extract the first image from a content array (Value::Array of content parts).
pub(crate) fn extract_first_image(content: &serde_json::Value) -> Option<ImageData> {
    content
        .as_array()?
        .iter()
        .find_map(extract_image_from_content)
}
