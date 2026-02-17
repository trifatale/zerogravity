//! Gemini-native endpoint (/v1/gemini) — zero-translation tool call passthrough.
//!
//! Accepts tools in Gemini `functionDeclarations` format directly,
//! returns `functionCall` in Gemini format directly.
//! No OpenAI ↔ Gemini format conversion.
//! Supports both sync (`stream: false`) and streaming (`stream: true`) modes.

use axum::{
    extract::State,
    http::StatusCode,
    response::{sse::Event, IntoResponse, Json, Sse},
};
use rand::Rng;
use std::sync::Arc;
use tracing::{info, warn};

use super::models::{lookup_model, DEFAULT_MODEL, MODELS};
use super::polling::{
    extract_response_text, extract_thinking_content, is_response_done, poll_for_response,
};
use super::util::{err_response, upstream_err_response};
use super::AppState;
use crate::mitm::store::PendingToolResult;

/// Gemini-native request format.
#[derive(serde::Deserialize)]
pub(crate) struct GeminiRequest {
    pub model: Option<String>,
    /// User input text.
    pub input: serde_json::Value,
    /// Gemini-native tools: [{"functionDeclarations": [...]}]
    #[serde(default)]
    pub tools: Option<Vec<serde_json::Value>>,
    /// Gemini-native toolConfig: {"functionCallingConfig": {"mode": "AUTO"}}
    #[serde(default)]
    pub tool_config: Option<serde_json::Value>,
    /// Session/conversation ID.
    #[serde(default)]
    pub conversation: Option<serde_json::Value>,
    #[serde(default = "default_timeout")]
    pub timeout: u64,
    #[serde(default)]
    pub stream: bool,
    /// Tool results in Gemini format: [{"functionResponse": {"name": "...", "response": {...}}}]
    #[serde(default)]
    pub tool_results: Option<Vec<serde_json::Value>>,
    /// Sampling temperature.
    #[serde(default)]
    pub temperature: Option<f64>,
    /// Nucleus sampling (topP).
    #[serde(default, alias = "topP")]
    pub top_p: Option<f64>,
    /// Top-K sampling.
    #[serde(default, alias = "topK")]
    pub top_k: Option<u32>,
    /// Max output tokens.
    #[serde(default, alias = "maxOutputTokens")]
    pub max_output_tokens: Option<u64>,
    /// Stop sequences.
    #[serde(default, alias = "stopSequences")]
    pub stop_sequences: Option<Vec<String>>,
    /// Thinking level for Gemini 3 models: "minimal", "low", "medium", "high".
    /// Maps directly to thinkingConfig.thinkingLevel.
    #[serde(default, alias = "thinkingLevel")]
    pub thinking_level: Option<String>,
    /// Enable Google Search grounding. See Gemini API docs.
    /// When true, injects {"googleSearch": {}} into tools via MITM.
    #[serde(default, alias = "googleSearch")]
    pub google_search: bool,
    /// Response MIME type for structured output, e.g. "application/json".
    /// Injected as generationConfig.responseMimeType via MITM.
    #[serde(default, alias = "responseMimeType")]
    pub response_mime_type: Option<String>,
    /// Response schema for structured output (JSON Schema object).
    /// Injected as generationConfig.responseSchema via MITM.
    #[serde(default, alias = "responseSchema")]
    pub response_schema: Option<serde_json::Value>,
}

fn default_timeout() -> u64 {
    120
}

fn extract_conversation_id(conv: &Option<serde_json::Value>) -> Option<String> {
    match conv {
        Some(serde_json::Value::String(s)) => Some(s.clone()),
        Some(obj) => obj["id"].as_str().map(|s| s.to_string()),
        None => None,
    }
}

/// Build Gemini-format usageMetadata from MITM store.
async fn build_usage_metadata(
    store: &crate::mitm::store::MitmStore,
    cascade_id: &str,
) -> serde_json::Value {
    let usage = store
        .take_usage(cascade_id)
        .await
        .or(store.take_usage("_latest").await);
    if let Some(usage) = usage {
        serde_json::json!({
            "promptTokenCount": usage.input_tokens,
            "candidatesTokenCount": usage.output_tokens,
            "totalTokenCount": usage.input_tokens + usage.output_tokens,
            "thoughtsTokenCount": usage.thinking_output_tokens,
            "cachedContentTokenCount": usage.cache_read_input_tokens,
        })
    } else {
        serde_json::json!({
            "promptTokenCount": 0,
            "candidatesTokenCount": 0,
            "totalTokenCount": 0,
        })
    }
}

pub(crate) async fn handle_gemini(
    State(state): State<Arc<AppState>>,
    Json(body): Json<GeminiRequest>,
) -> axum::response::Response {
    info!(
        "POST /v1/gemini model={} stream={}",
        body.model.as_deref().unwrap_or(DEFAULT_MODEL),
        body.stream
    );

    let model_name = body.model.as_deref().unwrap_or(DEFAULT_MODEL);
    let model = match lookup_model(model_name) {
        Some(m) => m,
        None => {
            let names: Vec<&str> = MODELS.iter().map(|m| m.name).collect();
            return err_response(
                StatusCode::BAD_REQUEST,
                format!("Unknown model: {model_name}. Available: {names:?}"),
                "invalid_request_error",
            );
        }
    };

    let token = state.backend.oauth_token().await;
    if token.is_empty() {
        return err_response(
            StatusCode::UNAUTHORIZED,
            "No OAuth token. POST to /v1/token or set ANTIGRAVITY_OAUTH_TOKEN env var.".into(),
            "authentication_error",
        );
    }

    // Extract user text and optional image
    let mut image: Option<crate::proto::ImageData> = None;
    let user_text = match &body.input {
        serde_json::Value::String(s) => s.clone(),
        serde_json::Value::Array(arr) => {
            // Support array input: strings, {text: "..."}, or {inlineData: {mimeType, data}}
            let mut parts: Vec<String> = Vec::new();
            for item in arr {
                match item {
                    serde_json::Value::String(s) => parts.push(s.clone()),
                    serde_json::Value::Object(obj) => {
                        if let Some(text) = obj.get("text").and_then(|v| v.as_str()) {
                            parts.push(text.to_string());
                        }
                        // Gemini-native inlineData format
                        if image.is_none() {
                            if let Some(inline) = obj.get("inlineData") {
                                if let (Some(mime), Some(b64)) =
                                    (inline["mimeType"].as_str(), inline["data"].as_str())
                                {
                                    if let Some(img) = super::util::parse_data_uri(&format!(
                                        "data:{mime};base64,{b64}"
                                    )) {
                                        image = Some(img);
                                    }
                                }
                            }
                            // Also support OpenAI-style image_url in Gemini input
                            if let Some(img) = super::util::extract_image_from_content(item) {
                                image = Some(img);
                            }
                        }
                    }
                    _ => {}
                }
            }
            if parts.is_empty() {
                return err_response(
                    StatusCode::BAD_REQUEST,
                    "Gemini input array contains no text parts".to_string(),
                    "invalid_request_error",
                );
            }
            parts.join("\n")
        }
        _ => {
            return err_response(
                StatusCode::BAD_REQUEST,
                "Gemini endpoint requires input as a string or array of text parts".to_string(),
                "invalid_request_error",
            );
        }
    };

    // Store tools directly in Gemini format (no conversion needed!)
    if let Some(ref tools) = body.tools {
        if !tools.is_empty() {
            state.mitm_store.set_tools(tools.clone()).await;
            info!(
                count = tools.len(),
                "Stored Gemini-native tools for MITM injection"
            );
        }
    }
    if let Some(ref config) = body.tool_config {
        state.mitm_store.set_tool_config(config.clone()).await;
    }

    // Handle tool results (Gemini format: functionResponse)
    if let Some(ref results) = body.tool_results {
        let mut pending: Vec<PendingToolResult> = Vec::new();
        for r in results {
            if let Some(fr) = r.get("functionResponse") {
                let name = fr["name"].as_str().unwrap_or("unknown").to_string();
                let response = fr.get("response").cloned().unwrap_or(serde_json::json!({}));
                // Legacy compat
                state
                    .mitm_store
                    .add_tool_result(PendingToolResult {
                        name: name.clone(),
                        result: response.clone(),
                    })
                    .await;
                pending.push(PendingToolResult {
                    name,
                    result: response,
                });
            }
        }
        if !pending.is_empty() {
            // Build a ToolRound from captured function calls + client results.
            // Accumulate with existing rounds for multi-round history rewriting.
            let last_calls = state.mitm_store.get_last_function_calls().await;
            let mut rounds = state.mitm_store.take_tool_rounds().await;
            rounds.push(crate::mitm::store::ToolRound {
                calls: last_calls,
                results: pending,
            });
            state.mitm_store.set_tool_rounds(rounds).await;
        }
        info!(
            count = results.len(),
            "Stored Gemini-native tool results for MITM injection (built tool round)"
        );
    }

    // Store generation parameters for MITM injection
    {
        use crate::mitm::store::GenerationParams;
        let gp = GenerationParams {
            temperature: body.temperature,
            top_p: body.top_p,
            top_k: body.top_k,
            max_output_tokens: body.max_output_tokens,
            stop_sequences: body.stop_sequences.clone(),
            frequency_penalty: None,
            presence_penalty: None,
            reasoning_effort: body.thinking_level.clone(),
            response_mime_type: body.response_mime_type.clone(),
            response_schema: body.response_schema.clone(),
            google_search: body.google_search,
        };
        if gp.temperature.is_some()
            || gp.top_p.is_some()
            || gp.top_k.is_some()
            || gp.max_output_tokens.is_some()
            || gp.stop_sequences.is_some()
            || gp.reasoning_effort.is_some()
            || gp.response_mime_type.is_some()
            || gp.response_schema.is_some()
            || gp.google_search
        {
            state.mitm_store.set_generation_params(gp).await;
        } else {
            state.mitm_store.clear_generation_params().await;
        }
    }

    // Session/conversation management
    let session_id_str = extract_conversation_id(&body.conversation);
    let cascade_id = if let Some(ref sid) = session_id_str {
        match state
            .sessions
            .get_or_create(Some(sid), || state.backend.create_cascade())
            .await
        {
            Ok(sr) => sr.cascade_id,
            Err(e) => {
                return err_response(
                    StatusCode::BAD_GATEWAY,
                    format!("StartCascade failed: {e}"),
                    "server_error",
                );
            }
        }
    } else {
        match state.backend.create_cascade().await {
            Ok(cid) => cid,
            Err(e) => {
                return err_response(
                    StatusCode::BAD_GATEWAY,
                    format!("StartCascade failed: {e}"),
                    "server_error",
                );
            }
        }
    };

    // Send message
    state.mitm_store.set_active_cascade(&cascade_id).await;
    // Store image for MITM injection (LS doesn't forward images to Google API)
    if let Some(ref img) = image {
        use base64::Engine;
        state
            .mitm_store
            .set_pending_image(crate::mitm::store::PendingImage {
                base64_data: base64::engine::general_purpose::STANDARD.encode(&img.data),
                mime_type: img.mime_type.clone(),
            })
            .await;
    }
    match state
        .backend
        .send_message_with_image(&cascade_id, &user_text, model.model_enum, image.as_ref())
        .await
    {
        Ok((200, _)) => {
            let bg = Arc::clone(&state.backend);
            let cid = cascade_id.clone();
            tokio::spawn(async move {
                let _ = bg.update_annotations(&cid).await;
            });
        }
        Ok((status, _)) => {
            return err_response(
                StatusCode::BAD_GATEWAY,
                format!("Antigravity returned {status}"),
                "server_error",
            );
        }
        Err(e) => {
            return err_response(
                StatusCode::BAD_GATEWAY,
                format!("Send message failed: {e}"),
                "server_error",
            );
        }
    }

    // Dispatch to sync or stream
    let model_name = model_name.to_string();
    let timeout = body.timeout;
    if body.stream {
        gemini_stream(state, model_name, cascade_id, timeout).await
    } else {
        gemini_sync(state, model_name, cascade_id, timeout).await
    }
}

// ─── Sync ────────────────────────────────────────────────────────────────────

async fn gemini_sync(
    state: Arc<AppState>,
    model_name: String,
    cascade_id: String,
    timeout: u64,
) -> axum::response::Response {
    let has_custom_tools = state.mitm_store.get_tools().await.is_some();

    // Clear stale response and upstream errors
    state.mitm_store.clear_response_async().await;
    state.mitm_store.clear_upstream_error().await;

    // ── MITM bypass: when tools active, poll MitmStore directly ──
    if has_custom_tools {
        let start = std::time::Instant::now();
        while start.elapsed().as_secs() < timeout {
            // Check for upstream errors from MITM (Google API errors)
            if let Some(err) = state.mitm_store.take_upstream_error().await {
                return upstream_err_response(&err);
            }

            // Check for function calls
            let captured = state.mitm_store.take_any_function_calls().await;
            if let Some(ref calls) = captured {
                if !calls.is_empty() {
                    let parts: Vec<serde_json::Value> = calls
                        .iter()
                        .map(|fc| {
                            serde_json::json!({
                                "functionCall": {
                                    "name": fc.name,
                                    "args": fc.args,
                                }
                            })
                        })
                        .collect();

                    return Json(serde_json::json!({
                        "candidates": [{
                            "content": {
                                "parts": parts,
                                "role": "model",
                            },
                            "finishReason": "STOP",
                        }],
                        "modelVersion": model_name,
                    }))
                    .into_response();
                }
            }

            // Check for completed text response
            if state.mitm_store.is_response_complete() {
                let text = state
                    .mitm_store
                    .take_response_text()
                    .await
                    .unwrap_or_default();
                let thinking = state.mitm_store.take_thinking_text().await;

                // Guard against stale response_complete with no data
                if text.is_empty() && thinking.is_none() {
                    warn!("Gemini sync bypass: stale response_complete — clearing");
                    state.mitm_store.clear_response_async().await;
                    tokio::time::sleep(tokio::time::Duration::from_millis(200)).await;
                    continue;
                }

                let mut parts: Vec<serde_json::Value> = Vec::new();
                if let Some(ref t) = thinking {
                    parts.push(serde_json::json!({"text": t, "thought": true}));
                }
                parts.push(serde_json::json!({"text": text}));

                return Json(serde_json::json!({
                    "candidates": [{
                        "content": {
                            "parts": parts,
                            "role": "model",
                        },
                        "finishReason": "STOP",
                    }],
                    "modelVersion": model_name,
                    "usageMetadata": build_usage_metadata(&state.mitm_store, &cascade_id).await,
                }))
                .into_response();
            }

            tokio::time::sleep(tokio::time::Duration::from_millis(200)).await;
        }

        // Timeout — return proper error with status code
        return (
            axum::http::StatusCode::GATEWAY_TIMEOUT,
            Json(serde_json::json!({
                "error": {
                    "message": format!("Timeout: no response from Google API after {timeout}s"),
                    "type": "upstream_error",
                    "code": 504,
                }
            })),
        )
        .into_response();
    }

    // ── Normal LS path (no custom tools) ──
    let poll_result = poll_for_response(&state, &cascade_id, timeout).await;
    if let Some(ref err) = poll_result.upstream_error {
        return upstream_err_response(err);
    }

    // Check for captured function calls — return in Gemini format
    let captured_tool_calls = state.mitm_store.take_any_function_calls().await;

    if let Some(ref calls) = captured_tool_calls {
        info!(
            count = calls.len(),
            tools = ?calls.iter().map(|c| &c.name).collect::<Vec<_>>(),
            "Returning captured function calls (Gemini format)"
        );

        let parts: Vec<serde_json::Value> = calls
            .iter()
            .map(|fc| {
                serde_json::json!({
                    "functionCall": {
                        "name": fc.name,
                        "args": fc.args,
                    }
                })
            })
            .collect();

        return Json(serde_json::json!({
            "candidates": [{
                "content": {
                    "parts": parts,
                    "role": "model",
                },
                "finishReason": "STOP",
            }],
            "modelVersion": model_name,
            "usageMetadata": build_usage_metadata(&state.mitm_store, &cascade_id).await,
        }))
        .into_response();
    }

    // Normal text response — include thinking if present
    let mut parts: Vec<serde_json::Value> = Vec::new();
    if let Some(ref thinking) = poll_result.thinking {
        parts.push(serde_json::json!({"text": thinking, "thought": true}));
    }
    parts.push(serde_json::json!({"text": poll_result.text}));

    Json(serde_json::json!({
        "candidates": [{
            "content": {
                "parts": parts,
                "role": "model",
            },
            "finishReason": "STOP",
        }],
        "modelVersion": model_name,
        "usageMetadata": build_usage_metadata(&state.mitm_store, &cascade_id).await,
    }))
    .into_response()
}

// ─── Streaming ───────────────────────────────────────────────────────────────

async fn gemini_stream(
    state: Arc<AppState>,
    model_name: String,
    cascade_id: String,
    timeout: u64,
) -> axum::response::Response {
    let stream = async_stream::stream! {
        let start = std::time::Instant::now();
        let mut last_text = String::new();
        let mut last_thinking = String::new();
        let has_custom_tools = state.mitm_store.get_tools().await.is_some();

        // Clear stale response
        state.mitm_store.clear_response_async().await;

        while start.elapsed().as_secs() < timeout {
            // Check for upstream errors from MITM (Google API errors)
            if let Some(err) = state.mitm_store.take_upstream_error().await {
                let error_msg = super::util::upstream_error_message(&err);
                let error_type = super::util::upstream_error_type(&err);
                yield Ok::<_, std::convert::Infallible>(Event::default().data(serde_json::to_string(&serde_json::json!({
                    "error": {
                        "message": error_msg,
                        "type": error_type,
                        "code": err.status,
                    }
                })).unwrap()));
                yield Ok(Event::default().data("[DONE]".to_string()));
                break;
            }

            // ── Check for MITM-captured function calls FIRST ──
            let captured = state.mitm_store.take_any_function_calls().await;
            if let Some(ref calls) = captured {
                if !calls.is_empty() {
                    let parts: Vec<serde_json::Value> = calls
                        .iter()
                        .map(|fc| {
                            serde_json::json!({
                                "functionCall": {
                                    "name": fc.name,
                                    "args": fc.args,
                                }
                            })
                        })
                        .collect();

                    let usage_meta = build_usage_metadata(&state.mitm_store, &cascade_id).await;
                    yield Ok::<_, std::convert::Infallible>(Event::default().data(serde_json::to_string(&serde_json::json!({
                        "candidates": [{
                            "content": {
                                "parts": parts,
                                "role": "model",
                            },
                            "finishReason": "STOP",
                        }],
                        "usageMetadata": usage_meta,
                        "modelVersion": model_name,
                    })).unwrap_or_default()));
                    yield Ok(Event::default().data("[DONE]"));
                    return;
                }
            }

            // ── MITM bypass path (custom tools active) ──
            if has_custom_tools {
                // Stream thinking
                if let Some(tc) = state.mitm_store.peek_thinking_text().await {
                    if tc.len() > last_thinking.len() {
                        let delta = tc[last_thinking.len()..].to_string();
                        last_thinking = tc;

                        yield Ok(Event::default().data(serde_json::to_string(&serde_json::json!({
                            "candidates": [{
                                "content": {
                                    "parts": [{"text": delta, "thought": true}],
                                    "role": "model",
                                },
                            }],
                            "modelVersion": model_name,
                        })).unwrap_or_default()));
                    }
                }

                // Stream text
                if let Some(text) = state.mitm_store.peek_response_text().await {
                    if !text.is_empty() && text.len() > last_text.len() {
                        let delta = &text[last_text.len()..];

                        yield Ok(Event::default().data(serde_json::to_string(&serde_json::json!({
                            "candidates": [{
                                "content": {
                                    "parts": [{"text": delta}],
                                    "role": "model",
                                },
                            }],
                            "modelVersion": model_name,
                        })).unwrap_or_default()));
                        last_text = text;
                    }
                }

                // Check completion
                let complete = state.mitm_store.is_response_complete();
                if complete && !last_text.is_empty() {
                    // Final chunk with finishReason + usageMetadata
                    let usage_meta = build_usage_metadata(&state.mitm_store, &cascade_id).await;
                    yield Ok(Event::default().data(serde_json::to_string(&serde_json::json!({
                        "candidates": [{
                            "content": {
                                "parts": [{"text": ""}],
                                "role": "model",
                            },
                            "finishReason": "STOP",
                        }],
                        "usageMetadata": usage_meta,
                        "modelVersion": model_name,
                    })).unwrap_or_default()));
                    yield Ok(Event::default().data("[DONE]"));
                    return;
                } else if complete && last_text.is_empty() && last_thinking.is_empty() {
                    // Stale state — clear and retry
                    warn!("Gemini stream bypass: stale response_complete — clearing");
                    state.mitm_store.clear_response_async().await;
                }

                let poll_ms: u64 = rand::thread_rng().gen_range(150..300);
                tokio::time::sleep(tokio::time::Duration::from_millis(poll_ms)).await;
                continue;
            }

            // ── Normal LS path (no custom tools) ──
            if let Ok((status, data)) = state.backend.get_steps(&cascade_id).await {
                if status == 200 {
                    if let Some(steps) = data["steps"].as_array() {
                        // Stream thinking
                        if let Some(tc) = extract_thinking_content(steps) {
                            if tc.len() > last_thinking.len() {
                                let delta = tc[last_thinking.len()..].to_string();
                                last_thinking = tc;

                                yield Ok(Event::default().data(serde_json::to_string(&serde_json::json!({
                                    "candidates": [{
                                        "content": {
                                            "parts": [{"text": delta, "thought": true}],
                                            "role": "model",
                                        },
                                    }],
                                    "modelVersion": model_name,
                                })).unwrap_or_default()));
                            }
                        }

                        // Stream text
                        let text = extract_response_text(steps);
                        if !text.is_empty() && text.len() > last_text.len() {
                            let delta = if text.starts_with(&*last_text) {
                                &text[last_text.len()..]
                            } else {
                                &text
                            };

                            if !delta.is_empty() {
                                yield Ok(Event::default().data(serde_json::to_string(&serde_json::json!({
                                    "candidates": [{
                                        "content": {
                                            "parts": [{"text": delta}],
                                            "role": "model",
                                        },
                                    }],
                                    "modelVersion": model_name,
                                })).unwrap_or_default()));
                                last_text = text.to_string();
                            }
                        }

                        // Done check
                        if is_response_done(steps) && !last_text.is_empty() {
                            let usage_meta = build_usage_metadata(&state.mitm_store, &cascade_id).await;
                            yield Ok(Event::default().data(serde_json::to_string(&serde_json::json!({
                                "candidates": [{
                                    "content": {
                                        "parts": [{"text": ""}],
                                        "role": "model",
                                    },
                                    "finishReason": "STOP",
                                }],
                                "usageMetadata": usage_meta,
                                "modelVersion": model_name,
                            })).unwrap_or_default()));
                            yield Ok(Event::default().data("[DONE]"));
                            return;
                        }
                    }
                }
            }

            let poll_ms: u64 = rand::thread_rng().gen_range(200..350);
            tokio::time::sleep(tokio::time::Duration::from_millis(poll_ms)).await;
        }

        // Timeout — emit proper error
        yield Ok(Event::default().data(serde_json::to_string(&serde_json::json!({
            "error": {
                "message": format!("Timeout: no response from Google API after {timeout}s"),
                "type": "upstream_error",
                "code": 504,
            }
        })).unwrap_or_default()));
        yield Ok(Event::default().data("[DONE]"));
    };

    Sse::new(stream)
        .keep_alive(
            axum::response::sse::KeepAlive::new()
                .interval(std::time::Duration::from_secs(15))
                .text(""),
        )
        .into_response()
}
