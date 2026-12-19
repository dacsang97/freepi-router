//! Local HTTP router.
//!
//! Two compatible front doors share the FreePi account pool of their listener:
//!   * OpenAI:    POST /v1/chat/completions, GET /v1/models
//!   * Anthropic: POST /v1/messages, POST /v1/messages/count_tokens

pub mod anthropic;
mod upstream;

use crate::backend::{LogLevel, RequestKind, Runtime};
use crate::pool::Scope;
use anthropic::{AnthropicStream, estimate_input_tokens};
use axum::{
    Json, Router,
    body::Body,
    extract::{DefaultBodyLimit, Extension, Path, State, rejection::BytesRejection},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use bytes::Bytes;
use futures_util::stream::{self, BoxStream, StreamExt};
use serde_json::{Value, json};
use std::io;
use std::sync::Arc;
use std::time::{Duration, Instant};

#[derive(Debug)]
pub struct ProxyError {
    pub status: u16,
    pub message: String,
    pub kind: &'static str,
}

impl ProxyError {
    pub fn new(status: u16, message: impl Into<String>, kind: &'static str) -> Self {
        Self {
            status,
            message: message.into(),
            kind,
        }
    }
}

const MAX_BODY: usize = 16 * 1024 * 1024;

pub fn router(runtime: Arc<Runtime>, scope: Scope) -> Router {
    Router::new()
        .route("/", get(root))
        .route("/health", get(health))
        .route("/healthz", get(health))
        .route("/v1/models", get(models).options(options))
        .route("/models", get(models).options(options))
        .route(
            "/v1/chat/completions",
            post(chat_completions).options(options),
        )
        .route("/chat/completions", post(chat_completions).options(options))
        .route("/v1/messages", post(messages).options(options))
        .route("/messages", post(messages).options(options))
        .route(
            "/v1/messages/count_tokens",
            post(count_tokens).options(options),
        )
        // `/a/<account>/...` serves the same API pinned to one account, so a
        // client can pick its account just by its base URL.
        .route("/a/{account}/v1/models", get(models).options(options))
        .route("/a/{account}/models", get(models).options(options))
        .route(
            "/a/{account}/v1/chat/completions",
            post(chat_completions_for_account).options(options),
        )
        .route(
            "/a/{account}/chat/completions",
            post(chat_completions_for_account).options(options),
        )
        .route(
            "/a/{account}/v1/messages",
            post(messages_for_account).options(options),
        )
        .route(
            "/a/{account}/messages",
            post(messages_for_account).options(options),
        )
        .route(
            "/a/{account}/v1/messages/count_tokens",
            post(count_tokens).options(options),
        )
        .fallback(not_found)
        .layer(DefaultBodyLimit::max(MAX_BODY))
        .layer(Extension(scope))
        .with_state(runtime)
}

async fn health() -> Json<Value> {
    Json(json!({
        "ok": true,
        "service": "freepi-router",
        "version": env!("CARGO_PKG_VERSION"),
    }))
}

async fn root() -> Json<Value> {
    Json(json!({
        "service": "freepi-router",
        "version": env!("CARGO_PKG_VERSION"),
        "status": "ok",
        "endpoints": {
            "openai": ["/v1/models", "/v1/chat/completions"],
            "anthropic": ["/v1/messages", "/v1/messages/count_tokens"]
        }
    }))
}

async fn not_found() -> Response {
    openai_error(404, "Not found", "not_found")
}

async fn options() -> Response {
    let mut response = StatusCode::NO_CONTENT.into_response();
    let headers = response.headers_mut();
    headers.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, "*".parse().unwrap());
    headers.insert(
        header::ACCESS_CONTROL_ALLOW_HEADERS,
        "authorization, content-type, x-api-key, anthropic-version, anthropic-beta"
            .parse()
            .unwrap(),
    );
    headers.insert(
        header::ACCESS_CONTROL_ALLOW_METHODS,
        "GET, POST, OPTIONS".parse().unwrap(),
    );
    response
}

// ---------------------------------------------------------------------------
// Authentication and error shapes
// ---------------------------------------------------------------------------

fn bearer(headers: &HeaderMap) -> Option<&str> {
    let value = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    let (scheme, token) = value.split_once(' ')?;
    scheme.eq_ignore_ascii_case("bearer").then(|| token.trim())
}

/// The desktop app's local API key. It is independent of the FreePi account
/// token and is always supplied by the router to the upstream.
fn authorized(runtime: &Runtime, headers: &HeaderMap) -> bool {
    let key = runtime.api_key();
    if key.is_empty() {
        return true;
    }
    if bearer(headers) == Some(key.as_str()) {
        return true;
    }
    headers
        .get("x-api-key")
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        == Some(key.as_str())
}

fn json_response(status: u16, body: Value) -> Response {
    let status = StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    (status, Json(body)).into_response()
}

fn openai_error(status: u16, message: impl Into<String>, kind: &str) -> Response {
    json_response(
        status,
        json!({
            "error": {
                "message": message.into(),
                "type": kind,
                "param": Value::Null,
                "code": Value::Null,
            }
        }),
    )
}

fn anthropic_error_type(status: u16) -> &'static str {
    match status {
        400 => "invalid_request_error",
        401 => "authentication_error",
        403 => "permission_error",
        404 => "not_found_error",
        409 => "overloaded_error",
        413 => "request_too_large",
        429 => "rate_limit_error",
        529 => "overloaded_error",
        500 | 502 | 504 => "api_error",
        503 => "overloaded_error",
        _ => "api_error",
    }
}

fn anthropic_error(status: u16, message: impl Into<String>, kind: &str) -> Response {
    json_response(
        status,
        json!({
            "type": "error",
            "error": { "type": kind, "message": message.into() }
        }),
    )
}

fn rejection_message(rejection: &BytesRejection) -> String {
    if rejection.status() == StatusCode::PAYLOAD_TOO_LARGE {
        format!(
            "Request body is larger than {} MB; downscale or remove images and retry.",
            MAX_BODY / (1024 * 1024)
        )
    } else {
        rejection.body_text()
    }
}

fn error_message(bytes: &Bytes) -> String {
    let raw = String::from_utf8_lossy(bytes);
    if let Ok(value) = serde_json::from_str::<Value>(&raw)
        && let Some(message) = value
            .get("error")
            .and_then(|error| error.get("message"))
            .and_then(Value::as_str)
            .or_else(|| value.get("message").and_then(Value::as_str))
        && !message.trim().is_empty()
    {
        return message.trim().to_string();
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        "FreePi returned an empty error".to_string()
    } else {
        trimmed.chars().take(1000).collect()
    }
}

fn format_request_prefix(proto: &str, model: &str, stream: bool) -> String {
    let model = model.trim();
    match (model.is_empty(), stream) {
        (true, false) => proto.to_string(),
        (true, true) => format!("{proto} (stream)"),
        (false, false) => format!("{proto} · {model}"),
        (false, true) => format!("{proto} · {model} (stream)"),
    }
}

fn log_upstream_ok(
    runtime: &Runtime,
    proto: &str,
    model: &str,
    stream: bool,
    status: u16,
    elapsed: Duration,
) {
    runtime.log(
        LogLevel::Info,
        format!(
            "{} · HTTP {status} ({}ms)",
            format_request_prefix(proto, model, stream),
            elapsed.as_millis()
        ),
    );
}

fn log_upstream_error(
    runtime: &Runtime,
    proto: &str,
    model: &str,
    stream: bool,
    status: u16,
    detail: &str,
    elapsed: Duration,
) {
    let level = if status >= 500 {
        LogLevel::Error
    } else {
        LogLevel::Warn
    };
    runtime.log(
        level,
        format!(
            "{} failed (HTTP {status}, {}ms): {detail}",
            format_request_prefix(proto, model, stream),
            elapsed.as_millis()
        ),
    );
}

// ---------------------------------------------------------------------------
// OpenAI-compatible endpoints
// ---------------------------------------------------------------------------

async fn models(State(runtime): State<Arc<Runtime>>, headers: HeaderMap) -> Response {
    let anthropic_style = headers.contains_key("anthropic-version");
    if !authorized(&runtime, &headers) {
        return if anthropic_style {
            anthropic_error(401, "Invalid router API key.", "authentication_error")
        } else {
            openai_error(401, "Invalid router API key.", "auth_error")
        };
    }
    let data = runtime.models_json().await;
    if anthropic_style {
        let models: Vec<Value> = data
            .iter()
            .filter_map(|model| {
                let id = model.get("id").and_then(Value::as_str)?;
                Some(json!({
                    "type": "model",
                    "id": id,
                    "display_name": id,
                    "created_at": "2025-01-01T00:00:00Z"
                }))
            })
            .collect();
        let first_id = models
            .first()
            .and_then(|model| model.get("id"))
            .cloned()
            .unwrap_or(Value::Null);
        let last_id = models
            .last()
            .and_then(|model| model.get("id"))
            .cloned()
            .unwrap_or(Value::Null);
        return json_response(
            200,
            json!({
                "data": models,
                "has_more": false,
                "first_id": first_id,
                "last_id": last_id
            }),
        );
    }
    json_response(200, json!({ "object": "list", "data": data }))
}

async fn chat_completions(
    State(runtime): State<Arc<Runtime>>,
    Extension(scope): Extension<Scope>,
    headers: HeaderMap,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    chat_completions_in(runtime, scope, headers, body).await
}

async fn chat_completions_for_account(
    State(runtime): State<Arc<Runtime>>,
    Path(account): Path<String>,
    headers: HeaderMap,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    chat_completions_in(runtime, Scope::Account(account), headers, body).await
}

async fn chat_completions_in(
    runtime: Arc<Runtime>,
    scope: Scope,
    headers: HeaderMap,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    if !authorized(&runtime, &headers) {
        runtime.log(
            LogLevel::Warn,
            "OpenAI request rejected (HTTP 401): Invalid router API key.",
        );
        return openai_error(401, "Invalid router API key.", "auth_error");
    }
    let started = Instant::now();
    runtime.record_request(RequestKind::OpenAi);
    let body = match body {
        Ok(body) => body,
        Err(rejection) => {
            runtime.record_error();
            let status = rejection.status().as_u16();
            let message = rejection_message(&rejection);
            log_upstream_error(
                &runtime,
                "OpenAI",
                "",
                false,
                status,
                &message,
                started.elapsed(),
            );
            return openai_error(status, message, "invalid_request");
        }
    };
    let value: Value = match serde_json::from_slice(&body) {
        Ok(Value::Object(value)) => Value::Object(value),
        Ok(_) => {
            runtime.record_error();
            let message = "The request body must be a JSON object.";
            log_upstream_error(
                &runtime,
                "OpenAI",
                "",
                false,
                400,
                message,
                started.elapsed(),
            );
            return openai_error(400, message, "invalid_request");
        }
        Err(error) => {
            runtime.record_error();
            let message = format!("Invalid JSON body: {error}");
            log_upstream_error(
                &runtime,
                "OpenAI",
                "",
                false,
                400,
                &message,
                started.elapsed(),
            );
            return openai_error(400, message, "invalid_request");
        }
    };
    let model = value
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let stream_requested = value
        .get("stream")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    match upstream::send_upstream(&runtime, &scope, value).await {
        Ok(upstream) => {
            let status = upstream.status();
            if status >= 400 {
                runtime.record_error();
                match upstream.into_buffered().await {
                    Ok(buffered) => {
                        let message = error_message(buffered.body());
                        log_upstream_error(
                            &runtime,
                            "OpenAI",
                            &model,
                            stream_requested,
                            buffered.status,
                            &message,
                            started.elapsed(),
                        );
                        upstream::Upstream::Buffered(buffered).into_openai_response()
                    }
                    Err(error) => {
                        log_upstream_error(
                            &runtime,
                            "OpenAI",
                            &model,
                            stream_requested,
                            error.status,
                            &error.message,
                            started.elapsed(),
                        );
                        openai_error(error.status, &error.message, error.kind)
                    }
                }
            } else {
                let prefix = format_request_prefix("OpenAI", &model, stream_requested);
                runtime.note_completion_activity(&prefix);
                log_upstream_ok(
                    &runtime,
                    "OpenAI",
                    &model,
                    stream_requested,
                    status,
                    started.elapsed(),
                );
                upstream.into_openai_response_guarded(runtime)
            }
        }
        Err(error) => {
            runtime.record_error();
            log_upstream_error(
                &runtime,
                "OpenAI",
                &model,
                stream_requested,
                error.status,
                &error.message,
                started.elapsed(),
            );
            openai_error(error.status, &error.message, error.kind)
        }
    }
}

// ---------------------------------------------------------------------------
// Anthropic-compatible endpoints
// ---------------------------------------------------------------------------

async fn messages(
    State(runtime): State<Arc<Runtime>>,
    Extension(scope): Extension<Scope>,
    headers: HeaderMap,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    messages_in(runtime, scope, headers, body).await
}

async fn messages_for_account(
    State(runtime): State<Arc<Runtime>>,
    Path(account): Path<String>,
    headers: HeaderMap,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    messages_in(runtime, Scope::Account(account), headers, body).await
}

async fn messages_in(
    runtime: Arc<Runtime>,
    scope: Scope,
    headers: HeaderMap,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    if !authorized(&runtime, &headers) {
        runtime.log(
            LogLevel::Warn,
            "Anthropic request rejected (HTTP 401): Invalid router API key.",
        );
        return anthropic_error(401, "Invalid router API key.", "authentication_error");
    }
    let started = Instant::now();
    runtime.record_request(RequestKind::Anthropic);
    let body = match body {
        Ok(body) => body,
        Err(rejection) => {
            runtime.record_error();
            let status = rejection.status().as_u16();
            let message = rejection_message(&rejection);
            log_upstream_error(
                &runtime,
                "Anthropic",
                "",
                false,
                status,
                &message,
                started.elapsed(),
            );
            return anthropic_error(status, message, anthropic_error_type(status));
        }
    };

    let request: Value = match serde_json::from_slice(&body) {
        Ok(Value::Object(value)) => Value::Object(value),
        Ok(_) => {
            runtime.record_error();
            let message = "The request body must be a JSON object.";
            log_upstream_error(
                &runtime,
                "Anthropic",
                "",
                false,
                400,
                message,
                started.elapsed(),
            );
            return anthropic_error(400, message, "invalid_request_error");
        }
        Err(error) => {
            runtime.record_error();
            let message = format!("Invalid JSON body: {error}");
            log_upstream_error(
                &runtime,
                "Anthropic",
                "",
                false,
                400,
                &message,
                started.elapsed(),
            );
            return anthropic_error(400, message, "invalid_request_error");
        }
    };

    let stream_requested = request
        .get("stream")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let requested_model = request
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();

    let mut openai_request = match anthropic::anthropic_request_to_openai(&request) {
        Ok(value) => value,
        Err(error) => {
            runtime.record_error();
            log_upstream_error(
                &runtime,
                "Anthropic",
                &requested_model,
                stream_requested,
                400,
                &error,
                started.elapsed(),
            );
            return anthropic_error(400, error, "invalid_request_error");
        }
    };
    let model = if requested_model.trim().is_empty() {
        match runtime.default_model().await {
            Some(default) => {
                openai_request["model"] = Value::String(default.clone());
                default
            }
            None => requested_model.clone(),
        }
    } else {
        requested_model.clone()
    };
    let input_estimate = estimate_input_tokens(&request);

    let upstream = match upstream::send_upstream(&runtime, &scope, openai_request).await {
        Ok(upstream) => upstream,
        Err(error) => {
            runtime.record_error();
            log_upstream_error(
                &runtime,
                "Anthropic",
                &model,
                stream_requested,
                error.status,
                &error.message,
                started.elapsed(),
            );
            return anthropic_error(
                error.status,
                &error.message,
                anthropic_error_type(error.status),
            );
        }
    };
    let status = upstream.status();
    if status >= 400 {
        runtime.record_error();
        let retry_after = upstream.retry_after();
        let bytes = upstream.into_bytes().await.unwrap_or_default();
        let message = error_message(&bytes);
        log_upstream_error(
            &runtime,
            "Anthropic",
            &model,
            stream_requested,
            status,
            &message,
            started.elapsed(),
        );
        let mut response = anthropic_error(status, message, anthropic_error_type(status));
        if let Some(value) = retry_after
            && let Ok(value) = axum::http::HeaderValue::from_str(&value)
        {
            response.headers_mut().insert(header::RETRY_AFTER, value);
        }
        return response;
    }

    let content_type = upstream.content_type().unwrap_or_default();
    if stream_requested
        && content_type
            .to_ascii_lowercase()
            .contains("text/event-stream")
    {
        let prefix = format_request_prefix("Anthropic", &model, true);
        runtime.note_completion_activity(&prefix);
        log_upstream_ok(
            &runtime,
            "Anthropic",
            &model,
            true,
            status,
            started.elapsed(),
        );
        let bytes = upstream.into_guarded_byte_stream(runtime);
        return anthropic_stream_response(model, input_estimate, bytes);
    }

    let bytes = match upstream.into_bytes().await {
        Ok(bytes) => bytes,
        Err(error) => {
            runtime.record_error();
            log_upstream_error(
                &runtime,
                "Anthropic",
                &model,
                false,
                502,
                &error,
                started.elapsed(),
            );
            return anthropic_error(502, error, "api_error");
        }
    };
    let response: Value = match serde_json::from_slice(&bytes) {
        Ok(value) => value,
        Err(error) => {
            runtime.record_error();
            let message = format!("FreePi returned a non-JSON reply: {error}");
            log_upstream_error(
                &runtime,
                "Anthropic",
                &model,
                false,
                502,
                &message,
                started.elapsed(),
            );
            return anthropic_error(502, message, "api_error");
        }
    };
    match anthropic::openai_response_to_anthropic(&response, &model) {
        Ok(response) => {
            let prefix = format_request_prefix("Anthropic", &model, false);
            runtime.note_completion_activity(&prefix);
            runtime.schedule_credit_check();
            log_upstream_ok(&runtime, "Anthropic", &model, false, 200, started.elapsed());
            json_response(200, response)
        }
        Err(error) => {
            runtime.record_error();
            log_upstream_error(
                &runtime,
                "Anthropic",
                &model,
                false,
                502,
                &error,
                started.elapsed(),
            );
            anthropic_error(502, error, "api_error")
        }
    }
}

async fn count_tokens(
    State(runtime): State<Arc<Runtime>>,
    headers: HeaderMap,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    if !authorized(&runtime, &headers) {
        return anthropic_error(401, "Invalid router API key.", "authentication_error");
    }
    let body = match body {
        Ok(body) => body,
        Err(rejection) => {
            let status = rejection.status().as_u16();
            return anthropic_error(
                status,
                rejection_message(&rejection),
                anthropic_error_type(status),
            );
        }
    };
    let request: Value = match serde_json::from_slice(&body) {
        Ok(Value::Object(value)) => Value::Object(value),
        Ok(_) => {
            return anthropic_error(
                400,
                "The request body must be a JSON object.",
                "invalid_request_error",
            );
        }
        Err(error) => {
            return anthropic_error(
                400,
                format!("Invalid JSON body: {error}"),
                "invalid_request_error",
            );
        }
    };
    json_response(
        200,
        json!({ "input_tokens": estimate_input_tokens(&request) }),
    )
}

// ---------------------------------------------------------------------------
// OpenAI SSE -> Anthropic SSE streaming
// ---------------------------------------------------------------------------

#[derive(Default)]
struct SseParser {
    buffer: Vec<u8>,
}

impl SseParser {
    fn push(&mut self, bytes: &[u8]) -> Vec<String> {
        self.buffer.extend_from_slice(bytes);
        let mut out = Vec::new();
        while let Some(position) = self.buffer.iter().position(|byte| *byte == b'\n') {
            let line: Vec<u8> = self.buffer.drain(..=position).collect();
            if let Some(payload) = parse_data_line(&line) {
                out.push(payload);
            }
        }
        out
    }

    fn finish(&mut self) -> Vec<String> {
        let mut out = Vec::new();
        if !self.buffer.is_empty() {
            let line = std::mem::take(&mut self.buffer);
            if let Some(payload) = parse_data_line(&line) {
                out.push(payload);
            }
        }
        out
    }
}

fn parse_data_line(line: &[u8]) -> Option<String> {
    let line = String::from_utf8_lossy(line);
    let line = line.trim_end_matches(['\r', '\n']);
    let rest = line.strip_prefix("data:")?.trim_start();
    (!rest.is_empty()).then(|| rest.to_string())
}

struct StreamState {
    upstream: BoxStream<'static, Result<Bytes, io::Error>>,
    parser: SseParser,
    translator: AnthropicStream,
    finished: bool,
}

fn anthropic_stream_response(
    model: String,
    input_tokens: u64,
    upstream: BoxStream<'static, Result<Bytes, io::Error>>,
) -> Response {
    let mut translator = AnthropicStream::new(model, input_tokens);
    let start = translator.start_event();
    let state = StreamState {
        upstream,
        parser: SseParser::default(),
        translator,
        finished: false,
    };

    let rest = stream::unfold(state, |mut state| async move {
        loop {
            if state.finished {
                return None;
            }
            match state.upstream.next().await {
                Some(Ok(bytes)) => {
                    let payloads = state.parser.push(&bytes);
                    // A trailing data line without a newline is still processed by
                    // finish(); normal OpenAI SSE always ends each line with \n.
                    if payloads.is_empty() {
                        continue;
                    }
                    let mut out = String::new();
                    for payload in payloads {
                        if payload.trim() == "[DONE]" {
                            out.push_str(&state.translator.finish());
                            state.finished = true;
                            break;
                        }
                        match serde_json::from_str::<Value>(&payload) {
                            Ok(chunk) => {
                                out.push_str(&state.translator.handle_chunk(&chunk));
                            }
                            Err(_) => {
                                out.push_str(
                                    &state
                                        .translator
                                        .error_event("FreePi stream sent malformed JSON."),
                                );
                                state.finished = true;
                                break;
                            }
                        }
                        if state.translator.is_finished() {
                            state.finished = true;
                            break;
                        }
                    }
                    if out.is_empty() {
                        if state.finished {
                            return None;
                        }
                        continue;
                    }
                    return Some((Ok(Bytes::from(out)), state));
                }
                Some(Err(error)) => {
                    let mut event = state
                        .translator
                        .error_event(&format!("FreePi stream interrupted: {error}"));
                    if event.is_empty() {
                        event = "event: error\ndata: {\"type\":\"error\",\"error\":{\"type\":\"api_error\",\"message\":\"FreePi stream interrupted\"}}\n\n".to_string();
                    }
                    state.finished = true;
                    return Some((Ok(Bytes::from(event)), state));
                }
                None => {
                    let payloads = state.parser.finish();
                    let mut out = String::new();
                    for payload in payloads {
                        if payload.trim() == "[DONE]" {
                            out.push_str(&state.translator.finish());
                            break;
                        }
                        match serde_json::from_str::<Value>(&payload) {
                            Ok(chunk) => {
                                out.push_str(&state.translator.handle_chunk(&chunk));
                            }
                            Err(_) => {
                                out.push_str(
                                    &state
                                        .translator
                                        .error_event("FreePi stream sent malformed JSON."),
                                );
                                break;
                            }
                        }
                        if state.translator.is_finished() {
                            break;
                        }
                    }
                    if !state.translator.is_finished() {
                        if state.translator.saw_finish_reason() {
                            out.push_str(&state.translator.finish());
                        } else {
                            out.push_str(&state.translator.error_event(
                                "FreePi stream ended before a finish reason or [DONE].",
                            ));
                        }
                    }
                    state.finished = true;
                    if out.is_empty() {
                        return None;
                    }
                    return Some((Ok(Bytes::from(out)), state));
                }
            }
        }
    });

    let initial = stream::once(async move { Ok::<_, io::Error>(Bytes::from(start)) });
    let body = Body::from_stream(initial.chain(rest));
    axum::response::Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/event-stream")
        .header(header::CACHE_CONTROL, "no-cache")
        .header("x-accel-buffering", "no")
        .body(body)
        .expect("streaming response builder is valid")
}
