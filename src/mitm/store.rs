//! Shared store for intercepted API usage data.
//!
//! The MITM proxy writes usage data here; the API handlers read from it.
//! When custom tools are active, the MITM proxy sends real-time events
//! through a channel instead of writing to shared state.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tokio::sync::{mpsc, RwLock};
use tracing::{debug, info};

/// Token usage from an intercepted API response.
///
/// Covers both Anthropic JSON/SSE responses and Google gRPC protobuf responses.
/// Fields map to the superset of Anthropic's `usage` object and Google's `ModelUsageStats` proto.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ApiUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    /// Anthropic: cache_creation_input_tokens / Google: cache_write_tokens
    pub cache_creation_input_tokens: u64,
    /// Anthropic: cache_read_input_tokens / Google: cache_read_tokens
    pub cache_read_input_tokens: u64,
    /// Google-specific: thinking/reasoning output tokens (extended thinking)
    pub thinking_output_tokens: u64,
    /// The actual thinking/reasoning text from the model.
    /// Captured from Google SSE parts with `thought: true` or Anthropic thinking blocks.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thinking_text: Option<String>,
    /// The response text captured from SSE parts (for merge detection).
    #[serde(skip)]
    pub response_text: Option<String>,
    /// Google-specific: response output tokens (non-thinking portion)
    pub response_output_tokens: u64,

    /// The actual model that served the request.
    pub model: Option<String>,
    /// Stop reason / finish reason from the API.
    pub stop_reason: Option<String>,
    /// API provider (e.g. "anthropic", "google")
    pub api_provider: Option<String>,
    /// gRPC method path (e.g. "/google.internal.cloud.code.v1internal.PredictionService/GenerateContent")
    pub grpc_method: Option<String>,
    /// Timestamp when this usage was captured.
    pub captured_at: u64,
}

/// A captured function call from Google's API response.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CapturedFunctionCall {
    pub name: String,
    pub args: serde_json::Value,
    pub captured_at: u64,
}

/// A pending tool result from a client's function_call_output.
#[derive(Debug, Clone)]
pub struct PendingToolResult {
    pub name: String,
    pub result: serde_json::Value,
}

/// A single round of tool calling: the model's function calls paired with
/// the client's execution results.
///
/// In multi-step tool use, each round has its own calls and results.
/// This preserves per-turn data so history rewriting can map each
/// "Tool call completed" model turn to the correct functionCall/functionResponse.
#[derive(Debug, Clone)]
pub struct ToolRound {
    pub calls: Vec<CapturedFunctionCall>,
    pub results: Vec<PendingToolResult>,
}

/// An upstream error captured from Google's API response.
/// Stored by the MITM proxy so API handlers can return it to the client
/// instead of hanging forever waiting for a response that won't come.
#[derive(Debug, Clone)]
pub struct UpstreamError {
    /// HTTP status code from Google (e.g. 400, 429, 500).
    pub status: u16,
    /// Raw error body from Google (usually JSON).
    #[allow(dead_code)]
    pub body: String,
    /// Parsed error message, if available.
    pub message: Option<String>,
    /// Google error status string (e.g. "INVALID_ARGUMENT", "RESOURCE_EXHAUSTED").
    pub error_status: Option<String>,
}

/// A pending image to inject via MITM into the Google API request.
/// The LS doesn't forward images from our SendUserCascadeMessage proto,
/// so we inject them directly at the MITM layer.
#[derive(Debug, Clone)]
pub struct PendingImage {
    /// Base64-encoded image data (no prefix).
    pub base64_data: String,
    /// MIME type, e.g. "image/png".
    pub mime_type: String,
}

/// Client-specified generation parameters for MITM injection.
/// Set by API handlers, consumed by the MITM modify layer.
#[derive(Debug, Clone, Default)]
pub struct GenerationParams {
    pub temperature: Option<f64>,
    pub top_p: Option<f64>,
    pub top_k: Option<u32>,
    pub max_output_tokens: Option<u64>,
    pub stop_sequences: Option<Vec<String>>,
    /// Frequency penalty (OpenAI) — mapped to frequencyPenalty in Gemini.
    pub frequency_penalty: Option<f64>,
    /// Presence penalty (OpenAI) — mapped to presencePenalty in Gemini.
    pub presence_penalty: Option<f64>,
    /// Reasoning effort — mapped to thinkingConfig.thinkingLevel in Gemini 3.
    /// Values: "low", "medium", "high" (maps 1:1 to Google's thinkingLevel).
    pub reasoning_effort: Option<String>,
    /// Response MIME type — injected as generationConfig.responseMimeType.
    /// e.g., "application/json" for JSON mode.
    pub response_mime_type: Option<String>,
    /// Response schema — injected as generationConfig.responseSchema.
    /// Used for structured output (json_schema format).
    pub response_schema: Option<serde_json::Value>,
    /// Enable Google Search grounding — injects {"googleSearch": {}} into tools.
    /// Default off. When enabled, model responses include groundingMetadata.
    pub google_search: bool,
}

// ─── Channel-based event pipeline ────────────────────────────────────────────

/// Events sent from the MITM proxy to API handlers through a per-request channel.
/// Replaces the old polling-based approach (shared atomics + RwLocks) with
/// instant, race-free delivery.
#[derive(Debug, Clone)]
pub enum MitmEvent {
    /// Incremental thinking/reasoning text from the model.
    ThinkingDelta(String),
    /// Incremental response text from the model.
    TextDelta(String),
    /// Model requested function call(s).
    FunctionCall(Vec<CapturedFunctionCall>),
    /// Response streaming is complete (finishReason received).
    ResponseComplete,
    /// Google API returned an error.
    UpstreamError(UpstreamError),
    /// Grounding metadata (search results) from the response.
    Grounding(serde_json::Value),
    /// Token usage data from the response.
    Usage(ApiUsage),
}

/// Thread-safe store for intercepted data.
///
/// Keyed by a unique request ID that we can correlate with cascade operations.
/// In practice, we use the cascade ID + a sequence number.
#[derive(Clone)]
pub struct MitmStore {
    /// Most recent usage per cascade ID.
    latest_usage: Arc<RwLock<HashMap<String, ApiUsage>>>,
    /// Global aggregate stats.
    stats: Arc<RwLock<MitmStats>>,
    /// Pending function calls captured from Google responses.
    /// Key: cascade hint or "_latest". Value: list of function calls.
    /// Used by the non-tool LS path (normal sync responses).
    pending_function_calls: Arc<RwLock<HashMap<String, Vec<CapturedFunctionCall>>>>,
    /// Set when the MITM forwards the first LLM request with custom tools.
    /// Blocks ALL subsequent LS requests until the API handler clears it.
    request_in_flight: Arc<AtomicBool>,

    // ── Channel-based event pipeline (replaces old polling) ──────────────
    /// Active channel sender for the current tool-path request.
    /// When present, the MITM proxy sends events through this instead of
    /// writing to shared state. The channel's existence = request in-flight.
    active_channel: Arc<RwLock<Option<mpsc::Sender<MitmEvent>>>>,

    // ── Tool call support ────────────────────────────────────────────────
    /// Active tool definitions (Gemini format) for MITM injection.
    active_tools: Arc<RwLock<Option<Vec<serde_json::Value>>>>,
    /// Active tool config (Gemini toolConfig format).
    active_tool_config: Arc<RwLock<Option<serde_json::Value>>>,
    /// Pending tool results for MITM to inject as functionResponse.
    pending_tool_results: Arc<RwLock<Vec<PendingToolResult>>>,
    /// Mapping call_id → function name for tool result routing.
    call_id_to_name: Arc<RwLock<HashMap<String, String>>>,
    /// Last captured function calls (for conversation history rewriting).
    last_function_calls: Arc<RwLock<Vec<CapturedFunctionCall>>>,
    /// Multi-round tool call history for correct per-turn history rewriting.
    /// Set by completions/responses handler, consumed by modify_request.
    tool_rounds: Arc<RwLock<Vec<ToolRound>>>,

    // ── Cascade correlation ──────────────────────────────────────────────
    /// Active cascade ID set by the API layer before sending a message.
    /// Used by the MITM proxy to correlate intercepted traffic to cascades.
    active_cascade_id: Arc<RwLock<Option<String>>>,

    // ── Legacy direct response capture (used by search.rs) ───────────────
    /// Captured response text from MITM. Used as fallback by search endpoint.
    captured_response_text: Arc<RwLock<Option<String>>>,

    // ── Generation parameters for MITM injection ─────────────────────────
    /// Client-specified sampling parameters to inject into Google API requests.
    generation_params: Arc<RwLock<Option<GenerationParams>>>,

    // ── Grounding metadata capture ──────────────────────────────────────
    /// Captured grounding metadata from Google API responses (search results).
    captured_grounding: Arc<RwLock<Option<serde_json::Value>>>,

    // ── Pending image for MITM injection ─────────────────────────────────
    /// Image to inject into the next Google API request via MITM.
    pending_image: Arc<RwLock<Option<PendingImage>>>,

    // ── Upstream error capture (legacy, used when no channel) ────────────
    /// Error from Google's API, captured by MITM for forwarding to client.
    upstream_error: Arc<RwLock<Option<UpstreamError>>>,

    // ── Standard LS input: real user text for MITM injection ─────────────
    /// The real user text to inject into the Google API request.
    /// API handlers store this before sending a dummy prompt to the LS.
    pending_user_text: Arc<RwLock<Option<String>>>,
}

/// Aggregate statistics across all intercepted traffic.
#[derive(Debug, Clone, Default, Serialize)]
pub struct MitmStats {
    pub total_requests: u64,
    pub total_input_tokens: u64,
    pub total_output_tokens: u64,
    pub total_cache_read_tokens: u64,
    pub total_cache_creation_tokens: u64,
    pub total_thinking_output_tokens: u64,
    pub total_response_output_tokens: u64,
    /// Per-model usage breakdown (model name → stats).
    pub per_model: HashMap<String, ModelStats>,
}

/// Per-model usage counters.
#[derive(Debug, Clone, Default, Serialize)]
pub struct ModelStats {
    pub requests: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_creation_tokens: u64,
}

impl MitmStore {
    pub fn new() -> Self {
        Self {
            latest_usage: Arc::new(RwLock::new(HashMap::new())),
            stats: Arc::new(RwLock::new(MitmStats::default())),
            pending_function_calls: Arc::new(RwLock::new(HashMap::new())),
            request_in_flight: Arc::new(AtomicBool::new(false)),
            active_channel: Arc::new(RwLock::new(None)),
            active_tools: Arc::new(RwLock::new(None)),
            active_tool_config: Arc::new(RwLock::new(None)),
            pending_tool_results: Arc::new(RwLock::new(Vec::new())),
            call_id_to_name: Arc::new(RwLock::new(HashMap::new())),
            last_function_calls: Arc::new(RwLock::new(Vec::new())),
            tool_rounds: Arc::new(RwLock::new(Vec::new())),
            active_cascade_id: Arc::new(RwLock::new(None)),
            captured_response_text: Arc::new(RwLock::new(None)),
            generation_params: Arc::new(RwLock::new(None)),
            captured_grounding: Arc::new(RwLock::new(None)),
            pending_image: Arc::new(RwLock::new(None)),
            upstream_error: Arc::new(RwLock::new(None)),
            pending_user_text: Arc::new(RwLock::new(None)),
        }
    }

    /// Record a completed API exchange with usage data.
    pub async fn record_usage(&self, cascade_id: Option<&str>, usage: ApiUsage) {
        debug!(
            input = usage.input_tokens,
            output = usage.output_tokens,
            cache_read = usage.cache_read_input_tokens,
            cache_create = usage.cache_creation_input_tokens,
            thinking = usage.thinking_output_tokens,
            response = usage.response_output_tokens,
            model = ?usage.model,
            provider = ?usage.api_provider,
            grpc = ?usage.grpc_method,
            "MITM captured API usage"
        );

        // Update aggregate stats
        {
            let mut stats = self.stats.write().await;
            stats.total_requests += 1;
            stats.total_input_tokens += usage.input_tokens;
            stats.total_output_tokens += usage.output_tokens;
            stats.total_cache_read_tokens += usage.cache_read_input_tokens;
            stats.total_cache_creation_tokens += usage.cache_creation_input_tokens;
            stats.total_thinking_output_tokens += usage.thinking_output_tokens;
            stats.total_response_output_tokens += usage.response_output_tokens;

            // Per-model breakdown
            if let Some(ref model_name) = usage.model {
                let model_stats = stats.per_model.entry(model_name.clone()).or_default();
                model_stats.requests += 1;
                model_stats.input_tokens += usage.input_tokens;
                model_stats.output_tokens += usage.output_tokens;
                model_stats.cache_read_tokens += usage.cache_read_input_tokens;
                model_stats.cache_creation_tokens += usage.cache_creation_input_tokens;
            }
        }

        // Store latest usage for the cascade (if we can identify it).
        //
        // Merge logic for v1internal thinking summaries:
        // The LS makes TWO Google API calls per thinking request:
        //   Call 1: response + thinking token count (thinking_output_tokens > 0, no thinking text)
        //   Call 2: thinking summary text (thinking_output_tokens == 0, response_text has the summary)
        //
        // When Call 2 arrives, we merge its response_text as thinking_text into Call 1's usage.
        let key = if let Some(cid) = cascade_id {
            cid.to_string()
        } else if let Some(active) = self.active_cascade_id.read().await.as_ref() {
            active.clone()
        } else {
            "_latest".to_string()
        };
        let mut latest = self.latest_usage.write().await;

        if let Some(existing) = latest.get_mut(&key) {
            if existing.thinking_output_tokens > 0
                && existing.thinking_text.is_none()
                && usage.thinking_output_tokens == 0
                && usage.response_text.is_some()
            {
                // Call 2: thinking summary — merge into existing Call 1 usage
                existing.thinking_text = usage.response_text;
                debug!(
                    thinking_text_len = existing.thinking_text.as_ref().map_or(0, |t| t.len()),
                    "MITM: merged thinking summary text into existing usage"
                );
            } else {
                // Normal case: replace existing usage
                latest.insert(key, usage);
            }
        } else {
            latest.insert(key, usage);
        }

        // Evict old entries to prevent unbounded memory growth
        const MAX_ENTRIES: usize = 500;
        if latest.len() > MAX_ENTRIES {
            // Find the oldest entry by captured_at and remove it
            let oldest_key = latest
                .iter()
                .min_by_key(|(_, v)| v.captured_at)
                .map(|(k, _)| k.clone());
            if let Some(key) = oldest_key {
                latest.remove(&key);
            }
        }
    }

    /// Get the latest usage for a cascade, consuming it (one-shot read).
    ///
    /// Peek at usage data for a cascade without consuming it.
    /// Used to check if thinking text has been merged before taking.
    pub async fn peek_usage(&self, cascade_id: &str) -> Option<ApiUsage> {
        let latest = self.latest_usage.read().await;
        latest.get(cascade_id).cloned()
    }

    /// Only returns exact cascade_id matches — no cross-cascade fallback.
    /// The `_latest` key is only consumed when the caller explicitly requests it
    /// (i.e., when the MITM couldn't identify the cascade).
    pub async fn take_usage(&self, cascade_id: &str) -> Option<ApiUsage> {
        let mut latest = self.latest_usage.write().await;
        latest.remove(cascade_id)
    }

    /// Get aggregate stats.
    pub async fn stats(&self) -> MitmStats {
        self.stats.read().await.clone()
    }

    /// Record a captured function call from Google's response.
    ///
    /// Falls back to `active_cascade_id` (set by the API handler) when no
    /// cascade hint is available from the request body, matching
    /// `record_usage`'s fallback behavior for consistent correlation.
    pub async fn record_function_call(&self, cascade_id: Option<&str>, fc: CapturedFunctionCall) {
        let key = if let Some(cid) = cascade_id {
            cid.to_string()
        } else if let Some(active) = self.active_cascade_id.read().await.as_ref() {
            active.clone()
        } else {
            "_latest".to_string()
        };
        info!(
            cascade = %key,
            tool = %fc.name,
            args = %fc.args,
            "MITM store: captured functionCall"
        );
        let mut pending = self.pending_function_calls.write().await;
        pending.entry(key).or_default().push(fc);
    }

    /// Take pending function calls for a specific cascade.
    ///
    /// Priority: exact cascade_id → active_cascade_id → `_latest` → any key.
    /// This prevents cross-cascade contamination when multiple requests are
    /// in-flight simultaneously.
    pub async fn take_function_calls(&self, cascade_id: &str) -> Option<Vec<CapturedFunctionCall>> {
        let mut pending = self.pending_function_calls.write().await;

        // 1. Exact cascade match
        if let Some(result) = pending.remove(cascade_id) {
            return Some(result);
        }

        // 2. Active cascade (set by API handler)
        if let Some(active) = self.active_cascade_id.read().await.as_ref() {
            if active != cascade_id {
                if let Some(result) = pending.remove(active.as_str()) {
                    return Some(result);
                }
            }
        }

        // 3. Fallback to _latest
        if let Some(result) = pending.remove("_latest") {
            return Some(result);
        }

        // 4. Last resort: any key
        if let Some(key) = pending.keys().next().cloned() {
            return pending.remove(&key);
        }

        None
    }

    /// Take any pending function calls (ignoring cascade ID).
    /// Legacy method — prefer `take_function_calls(cascade_id)` for proper correlation.
    pub async fn take_any_function_calls(&self) -> Option<Vec<CapturedFunctionCall>> {
        let mut pending = self.pending_function_calls.write().await;
        let result = pending.remove("_latest");
        if result.is_some() {
            return result;
        }
        if let Some(key) = pending.keys().next().cloned() {
            return pending.remove(&key);
        }
        None
    }

    // ── Channel-based event pipeline ─────────────────────────────────────

    /// Install a channel sender for the current tool-path request.
    /// The MITM proxy will send events through this channel.
    pub async fn set_channel(&self, tx: mpsc::Sender<MitmEvent>) {
        *self.active_channel.write().await = Some(tx);
        // NOTE: Do NOT set request_in_flight here. The MITM proxy's
        // try_mark_request_in_flight() is the sole setter — setting it
        // here causes compare_exchange(false,true) to always fail,
        // blocking every real LS request.
    }

    /// Take the active channel sender (used by MITM proxy to grab it).
    /// Returns None if no channel is active.
    pub async fn take_channel(&self) -> Option<mpsc::Sender<MitmEvent>> {
        self.active_channel.write().await.take()
    }


    /// Drop the active channel and clear in-flight state.
    /// Called when the API handler is done with the current request.
    pub async fn drop_channel(&self) {
        *self.active_channel.write().await = None;
        self.request_in_flight.store(false, Ordering::SeqCst);
    }

    // ── Tool context methods ─────────────────────────────────────────────

    /// Set active tool definitions (already in Gemini format).
    pub async fn set_tools(&self, tools: Vec<serde_json::Value>) {
        *self.active_tools.write().await = Some(tools);
    }

    /// Get active tool definitions.
    pub async fn get_tools(&self) -> Option<Vec<serde_json::Value>> {
        self.active_tools.read().await.clone()
    }

    /// Clear active tool definitions.
    pub async fn clear_tools(&self) {
        *self.active_tools.write().await = None;
        *self.active_tool_config.write().await = None;
        // Also clear accumulated tool rounds to prevent stale data
        self.tool_rounds.write().await.clear();
    }

    /// Set active tool config (Gemini toolConfig format).
    pub async fn set_tool_config(&self, config: serde_json::Value) {
        *self.active_tool_config.write().await = Some(config);
    }

    /// Get active tool config.
    pub async fn get_tool_config(&self) -> Option<serde_json::Value> {
        self.active_tool_config.read().await.clone()
    }

    /// Add a pending tool result for MITM injection.
    pub async fn add_tool_result(&self, result: PendingToolResult) {
        info!(name = %result.name, "Storing pending tool result");
        self.pending_tool_results.write().await.push(result);
    }

    /// Take (consume) all pending tool results.
    pub async fn take_tool_results(&self) -> Vec<PendingToolResult> {
        std::mem::take(&mut *self.pending_tool_results.write().await)
    }

    /// Register a call_id → function name mapping.
    pub async fn register_call_id(&self, call_id: String, name: String) {
        self.call_id_to_name.write().await.insert(call_id, name);
    }

    /// Look up function name by call_id.
    pub async fn lookup_call_id(&self, call_id: &str) -> Option<String> {
        self.call_id_to_name.read().await.get(call_id).cloned()
    }

    /// Save the last captured function calls (for history rewriting).
    pub async fn set_last_function_calls(&self, calls: Vec<CapturedFunctionCall>) {
        *self.last_function_calls.write().await = calls;
    }

    /// Get the last captured function calls.
    pub async fn get_last_function_calls(&self) -> Vec<CapturedFunctionCall> {
        self.last_function_calls.read().await.clone()
    }

    /// Store multi-round tool call history for correct per-turn history rewriting.
    pub async fn set_tool_rounds(&self, rounds: Vec<ToolRound>) {
        *self.tool_rounds.write().await = rounds;
    }

    /// Take (consume) multi-round tool call history.
    pub async fn take_tool_rounds(&self) -> Vec<ToolRound> {
        std::mem::take(&mut *self.tool_rounds.write().await)
    }

    /// Get (non-destructive clone) multi-round tool call history.
    /// Used by proxy.rs to read rounds without consuming them, so they
    /// persist across multiple LS requests in the same cascade.
    pub async fn get_tool_rounds(&self) -> Vec<ToolRound> {
        self.tool_rounds.read().await.clone()
    }

    // ── Legacy direct response capture (search.rs fallback) ──────────────

    /// Set (replace) the captured response text.
    /// Used by MITM proxy for non-channel path (search endpoint fallback).
    pub async fn set_response_text(&self, text: &str) {
        *self.captured_response_text.write().await = Some(text.to_string());
    }

    /// Take the captured response text (consumes it).
    pub async fn take_response_text(&self) -> Option<String> {
        self.captured_response_text.write().await.take()
    }

    /// Clear stale state between requests.
    /// Drops any active channel and clears in-flight flags.
    pub async fn clear_response_async(&self) {
        self.request_in_flight.store(false, Ordering::SeqCst);
        *self.active_channel.write().await = None;
        *self.captured_response_text.write().await = None;
    }

    /// Atomically try to mark request as in-flight.
    /// Returns true if this caller won the race (was first to set it).
    /// Returns false if already in-flight (someone else set it first).
    pub fn try_mark_request_in_flight(&self) -> bool {
        self.request_in_flight
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
    }

    /// Check if a request is currently in-flight.
    #[allow(dead_code)]
    pub fn is_request_in_flight(&self) -> bool {
        self.request_in_flight.load(Ordering::SeqCst)
    }

    /// Clear the in-flight flag so the LS can make follow-up requests.
    pub fn clear_request_in_flight(&self) {
        self.request_in_flight.store(false, Ordering::SeqCst);
    }

    // ── Cascade correlation ──────────────────────────────────────────────

    /// Set the active cascade ID (called by API handlers before sending a message).
    /// The MITM proxy will use this to correlate intercepted traffic.
    pub async fn set_active_cascade(&self, cascade_id: &str) {
        *self.active_cascade_id.write().await = Some(cascade_id.to_string());
    }

    /// Get the active cascade ID.
    #[allow(dead_code)]
    pub async fn get_active_cascade(&self) -> Option<String> {
        self.active_cascade_id.read().await.clone()
    }

    /// Clear the active cascade ID (called after response is complete).
    #[allow(dead_code)]
    pub async fn clear_active_cascade(&self) {
        *self.active_cascade_id.write().await = None;
    }

    // ── Generation parameters ────────────────────────────────────────────

    /// Store client-specified generation parameters for MITM injection.
    pub async fn set_generation_params(&self, params: GenerationParams) {
        *self.generation_params.write().await = Some(params);
    }

    /// Read current generation parameters (non-consuming).
    pub async fn get_generation_params(&self) -> Option<GenerationParams> {
        self.generation_params.read().await.clone()
    }

    /// Clear generation parameters.
    pub async fn clear_generation_params(&self) {
        *self.generation_params.write().await = None;
    }

    // ── Grounding metadata capture ──────────────────────────────────────

    /// Store captured grounding metadata from API response.
    pub async fn set_grounding(&self, meta: serde_json::Value) {
        *self.captured_grounding.write().await = Some(meta);
    }

    /// Take (consume) captured grounding metadata.
    #[allow(dead_code)]
    pub async fn take_grounding(&self) -> Option<serde_json::Value> {
        self.captured_grounding.write().await.take()
    }

    /// Peek at grounding metadata without consuming.
    #[allow(dead_code)]
    pub async fn peek_grounding(&self) -> Option<serde_json::Value> {
        self.captured_grounding.read().await.clone()
    }

    // ── Pending image for MITM injection ─────────────────────────────────

    /// Store a pending image for MITM injection.
    pub async fn set_pending_image(&self, image: PendingImage) {
        *self.pending_image.write().await = Some(image);
    }

    /// Take (consume) pending image for injection.
    pub async fn take_pending_image(&self) -> Option<PendingImage> {
        self.pending_image.write().await.take()
    }

    // ── Upstream error capture ───────────────────────────────────────────

    /// Store an upstream error from Google's API.
    pub async fn set_upstream_error(&self, error: UpstreamError) {
        *self.upstream_error.write().await = Some(error);
    }

    /// Take (consume) captured upstream error.
    pub async fn take_upstream_error(&self) -> Option<UpstreamError> {
        self.upstream_error.write().await.take()
    }

    /// Clear any stored upstream error.
    pub async fn clear_upstream_error(&self) {
        *self.upstream_error.write().await = None;
    }

    // ── Pending user text for MITM injection ─────────────────────────────

    /// Store the real user text for MITM injection.
    /// Called by API handlers before sending a dummy prompt to the LS.
    pub async fn set_pending_user_text(&self, text: String) {
        *self.pending_user_text.write().await = Some(text);
    }

    /// Take (consume) the pending user text.
    /// Called by the MITM proxy when building ToolContext.
    pub async fn take_pending_user_text(&self) -> Option<String> {
        self.pending_user_text.write().await.take()
    }
}
