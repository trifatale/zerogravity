//! Pure search endpoint (/v1/search) — triggers Google Search via the LS.
//!
//! Sends a minimal prompt to the LS with Google Search grounding enabled,
//! captures the grounding metadata from the response, and returns the
//! search results without the model's generated text.
//!
//! The LS triggers the actual search request to Google's servers;
//! we capture the results via MITM, never calling Google directly.

use axum::{
    extract::State,
    http::StatusCode,
    response::{IntoResponse, Json},
};
use std::sync::Arc;
use tracing::{info, warn};

use super::models::{lookup_model, MODELS};
use super::polling::poll_for_response;
use super::util::{err_response, upstream_err_response};
use super::AppState;

/// Search request body.
#[derive(serde::Deserialize)]
pub(crate) struct SearchRequest {
    /// Search query.
    pub query: String,
    /// Model to use for grounding. Defaults to gemini-3-flash (cheapest).
    #[serde(default = "default_search_model")]
    pub model: String,
    /// Timeout in seconds.
    #[serde(default = "default_search_timeout")]
    pub timeout: u64,
    /// Conversation/session ID for context reuse.
    #[serde(default)]
    pub conversation: Option<String>,
    /// Max output tokens — keep low since we only want grounding metadata.
    #[serde(default = "default_search_max_tokens")]
    pub max_output_tokens: u64,
}

fn default_search_model() -> String {
    "gemini-3-flash".to_string()
}

fn default_search_timeout() -> u64 {
    30
}

fn default_search_max_tokens() -> u64 {
    256
}

/// GET /v1/search?q=... — quick search via query param.
pub(crate) async fn handle_search_get(
    State(state): State<Arc<AppState>>,
    axum::extract::Query(params): axum::extract::Query<SearchQueryParams>,
) -> axum::response::Response {
    info!("GET /v1/search q={}", params.q);

    let body = SearchRequest {
        query: params.q,
        model: params.model.unwrap_or_else(default_search_model),
        timeout: params.timeout.unwrap_or(default_search_timeout()),
        conversation: None,
        max_output_tokens: params.max_tokens.unwrap_or(default_search_max_tokens()),
    };

    do_search(state, body).await
}

#[derive(serde::Deserialize)]
pub(crate) struct SearchQueryParams {
    pub q: String,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub timeout: Option<u64>,
    #[serde(default)]
    pub max_tokens: Option<u64>,
}

/// POST /v1/search — full search request.
pub(crate) async fn handle_search_post(
    State(state): State<Arc<AppState>>,
    Json(body): Json<SearchRequest>,
) -> axum::response::Response {
    info!("POST /v1/search q={}", body.query);
    do_search(state, body).await
}

async fn do_search(state: Arc<AppState>, body: SearchRequest) -> axum::response::Response {
    let model = match lookup_model(&body.model) {
        Some(m) => m,
        None => {
            let names: Vec<&str> = MODELS.iter().map(|m| m.name).collect();
            return err_response(
                StatusCode::BAD_REQUEST,
                format!("Unknown model: {}. Available: {names:?}", body.model),
                "invalid_request_error",
            );
        }
    };

    let token = state.backend.oauth_token().await;
    if token.is_empty() {
        return err_response(
            StatusCode::UNAUTHORIZED,
            "No OAuth token.".into(),
            "authentication_error",
        );
    }

    // Enable Google Search grounding via GenerationParams
    {
        use crate::mitm::store::GenerationParams;
        let gp = GenerationParams {
            max_output_tokens: Some(body.max_output_tokens),
            google_search: true,
            ..Default::default()
        };
        state.mitm_store.set_generation_params(gp).await;
    }

    // Clear any stale tools — we only want googleSearch
    state.mitm_store.clear_tools().await;

    // Create a prompt that encourages the model to ground its response
    let search_prompt = format!(
        "Search the web for the following query and provide a brief summary of the results:\n\n{}",
        body.query
    );

    // Session management
    let session_id_str = body.conversation.clone();
    let cascade_id = if let Some(ref sid) = session_id_str {
        match state
            .sessions
            .get_or_create(Some(sid), || state.backend.create_cascade())
            .await
        {
            Ok(sr) => sr.cascade_id,
            Err(e) => {
                return err_response(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("Failed to create session: {e}"),
                    "server_error",
                );
            }
        }
    } else {
        match state.backend.create_cascade().await {
            Ok(id) => id,
            Err(e) => {
                return err_response(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("Failed to create cascade: {e}"),
                    "server_error",
                );
            }
        }
    };

    // Set active cascade for MITM correlation
    state.mitm_store.set_active_cascade(&cascade_id).await;
    // Store real search prompt for MITM injection — LS gets a dummy prompt
    state.mitm_store.set_pending_user_text(search_prompt.clone()).await;

    // Send the search message
    if let Err(e) = state
        .backend
        .send_message(&cascade_id, ".", model.model_enum)
        .await
    {
        state.mitm_store.clear_active_cascade().await;
        state.mitm_store.clear_generation_params().await;
        return err_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Failed to send search message: {e}"),
            "server_error",
        );
    }

    // Poll for response
    let poll_result = poll_for_response(&state, &cascade_id, body.timeout).await;
    if let Some(ref err) = poll_result.upstream_error {
        return upstream_err_response(err);
    }

    // Extract grounding metadata
    let grounding = state.mitm_store.take_grounding().await;

    // The poll result text contains the model's summary (grounded response)
    let response_text = if !poll_result.text.is_empty() {
        poll_result.text.clone()
    } else {
        // Fall back to MITM captured text
        state.mitm_store.take_response_text().await.unwrap_or_default()
    };

    // Clean up
    state.mitm_store.clear_active_cascade().await;
    state.mitm_store.clear_generation_params().await;
    state.mitm_store.clear_response_async().await;

    // Build the search response
    let mut response = serde_json::json!({
        "object": "search_result",
        "query": body.query,
        "model": model.name,
        "summary": response_text,
    });

    // Include grounding metadata if available
    if let Some(ref gm) = grounding {
        // Extract structured search results
        let mut search_results = Vec::new();

        // groundingChunks → individual web results
        if let Some(chunks) = gm.get("groundingChunks").and_then(|v| v.as_array()) {
            for chunk in chunks {
                if let Some(web) = chunk.get("web") {
                    search_results.push(serde_json::json!({
                        "title": web.get("title").and_then(|v| v.as_str()).unwrap_or(""),
                        "url": web.get("uri").and_then(|v| v.as_str()).unwrap_or(""),
                    }));
                }
            }
        }

        // groundingSupports → citations with source references
        let mut citations = Vec::new();
        if let Some(supports) = gm.get("groundingSupports").and_then(|v| v.as_array()) {
            for support in supports {
                let text = support.get("segment")
                    .and_then(|s| s.get("text"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let indices: Vec<u64> = support.get("groundingChunkIndices")
                    .and_then(|v| v.as_array())
                    .map(|arr| arr.iter().filter_map(|i| i.as_u64()).collect())
                    .unwrap_or_default();
                let scores: Vec<f64> = support.get("confidenceScores")
                    .and_then(|v| v.as_array())
                    .map(|arr| arr.iter().filter_map(|s| s.as_f64()).collect())
                    .unwrap_or_default();

                citations.push(serde_json::json!({
                    "text": text,
                    "source_indices": indices,
                    "confidence_scores": scores,
                }));
            }
        }

        // searchEntryPoint → rendered search widget HTML
        let search_url = gm.get("searchEntryPoint")
            .and_then(|sep| sep.get("renderedContent"))
            .and_then(|v| v.as_str());

        // webSearchQueries → the actual queries Google used
        let queries = gm.get("webSearchQueries")
            .and_then(|v| v.as_array())
            .map(|arr| arr.iter().filter_map(|q| q.as_str().map(|s| s.to_string())).collect::<Vec<_>>());

        response["results"] = serde_json::json!(search_results);
        response["citations"] = serde_json::json!(citations);
        if let Some(qs) = queries {
            response["search_queries"] = serde_json::json!(qs);
        }
        if let Some(url) = search_url {
            response["search_widget_html"] = serde_json::json!(url);
        }

        // Include raw grounding metadata for advanced consumers
        response["grounding_metadata"] = gm.clone();
    } else {
        response["results"] = serde_json::json!([]);
        response["citations"] = serde_json::json!([]);
        warn!("Search completed but no grounding metadata captured — model may not have grounded");
    }

    // Include usage if available
    if let Some(ref u) = poll_result.usage {
        response["usage"] = serde_json::json!({
            "input_tokens": u.input_tokens,
            "output_tokens": u.output_tokens,
            "total_tokens": u.input_tokens + u.output_tokens,
        });
    }

    Json(response).into_response()
}
