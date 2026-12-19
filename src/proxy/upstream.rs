//! Shared upstream call used by both protocol front-ends.
//!
//! FreePi has one account-level completion slot and requires an ad impression
//! before free completions succeed. The retry rules mirror `freepi-bridge`:
//! recover once from `403 ads_required`, `409 concurrent_session`,
//! `409 model_at_capacity`, and transient `502/503` responses.

use super::ProxyError;
use crate::backend::{LogLevel, Runtime};
use crate::pool::{AccountCtx, Scope, parse_retry_after};
use axum::http::header::{CONTENT_TYPE, RETRY_AFTER};
use bytes::Bytes;
use futures_util::stream::{self, BoxStream};
use futures_util::{StreamExt, TryStreamExt};
use serde_json::Value;
use std::{io, sync::Arc, time::Duration};

/// FreePi's own bridge waits up to 180 s for upstream response headers before
/// giving up. Long generations may stream for much longer once headers arrive.
const HEADER_TIMEOUT: Duration = Duration::from_secs(180);
/// Error responses are buffered for retry inspection; bound that read too.
const ERROR_BODY_TIMEOUT: Duration = Duration::from_secs(60);

/// FreePi serves one completion per account at a time. The permit stays with
/// the response until its body has been read or dropped.
pub type Slot = tokio::sync::OwnedSemaphorePermit;

pub enum Upstream {
    Live(reqwest::Response, Slot),
    Buffered(Buffered),
}

pub struct Buffered {
    pub(crate) status: u16,
    content_type: Option<String>,
    retry_after: Option<String>,
    body: Bytes,
}

impl Buffered {
    pub fn body(&self) -> &Bytes {
        &self.body
    }
}

impl Upstream {
    pub fn status(&self) -> u16 {
        match self {
            Self::Live(response, _) => response.status().as_u16(),
            Self::Buffered(buffered) => buffered.status,
        }
    }

    pub fn content_type(&self) -> Option<String> {
        match self {
            Self::Live(response, _) => header_string(response.headers(), CONTENT_TYPE.as_str()),
            Self::Buffered(buffered) => buffered.content_type.clone(),
        }
    }

    pub fn retry_after(&self) -> Option<String> {
        match self {
            Self::Live(response, _) => header_string(response.headers(), RETRY_AFTER.as_str()),
            Self::Buffered(buffered) => buffered.retry_after.clone(),
        }
    }

    /// Convert to a stream that can be handed to `Body::from_stream`. This is
    /// used by the OpenAI passthrough and by the Anthropic SSE translator.
    pub fn into_byte_stream(self) -> BoxStream<'static, Result<Bytes, io::Error>> {
        match self {
            Self::Live(response, slot) => response
                .bytes_stream()
                .map_err(io::Error::other)
                .map(move |chunk| {
                    // Keep the slot until the stream is finished or dropped.
                    let _held = &slot;
                    chunk
                })
                .boxed(),
            Self::Buffered(buffered) => stream::once(async move { Ok(buffered.body) }).boxed(),
        }
    }

    pub fn into_guarded_byte_stream(
        self,
        runtime: Arc<Runtime>,
    ) -> BoxStream<'static, Result<Bytes, io::Error>> {
        CreditCheckStream {
            inner: self.into_byte_stream(),
            runtime,
        }
        .boxed()
    }

    pub async fn into_bytes(self) -> Result<Bytes, String> {
        match self {
            Self::Live(response, _slot) => response
                .bytes()
                .await
                .map_err(|e| format!("Could not read the FreePi response: {e}")),
            Self::Buffered(buffered) => Ok(buffered.body),
        }
    }

    pub async fn into_buffered(self) -> Result<Buffered, ProxyError> {
        match self {
            Self::Live(response, _slot) => buffer(response).await,
            Self::Buffered(buffered) => Ok(buffered),
        }
    }

    /// Pass-through response for the OpenAI-compatible endpoint.
    pub fn into_openai_response(self) -> axum::response::Response {
        self.build_openai_response(None)
    }

    pub fn into_openai_response_guarded(self, runtime: Arc<Runtime>) -> axum::response::Response {
        self.build_openai_response(Some(runtime))
    }

    fn build_openai_response(self, guard: Option<Arc<Runtime>>) -> axum::response::Response {
        let status = self.status();
        let content_type = self.content_type();
        let retry_after = self.retry_after();
        let stream = match guard {
            Some(runtime) => self.into_guarded_byte_stream(runtime),
            None => self.into_byte_stream(),
        };
        let body = axum::body::Body::from_stream(stream);
        let mut builder = axum::response::Response::builder().status(status);
        if let Some(content_type) = content_type {
            builder = builder.header(CONTENT_TYPE, content_type);
        }
        if let Some(retry_after) = retry_after {
            builder = builder.header(RETRY_AFTER, retry_after);
        }
        builder
            .body(body)
            .expect("streaming response builder is valid")
    }
}

struct CreditCheckStream {
    inner: BoxStream<'static, Result<Bytes, io::Error>>,
    runtime: Arc<Runtime>,
}

impl futures_util::Stream for CreditCheckStream {
    type Item = Result<Bytes, io::Error>;

    fn poll_next(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        self.inner.as_mut().poll_next(cx)
    }
}

impl Drop for CreditCheckStream {
    fn drop(&mut self) {
        self.runtime.schedule_credit_check();
    }
}

fn header_string(headers: &reqwest::header::HeaderMap, name: &str) -> Option<String> {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(str::to_string)
}

async fn buffer(response: reqwest::Response) -> Result<Buffered, ProxyError> {
    let status = response.status().as_u16();
    let content_type = header_string(response.headers(), CONTENT_TYPE.as_str());
    let retry_after = header_string(response.headers(), RETRY_AFTER.as_str());
    let body = tokio::time::timeout(ERROR_BODY_TIMEOUT, response.bytes())
        .await
        .map_err(|_| {
            ProxyError::new(
                504,
                "FreePi timed out while sending its error response.",
                "timeout_error",
            )
        })?
        .map_err(|e| {
            ProxyError::new(
                502,
                format!("Could not read the FreePi reply: {e}"),
                "upstream_error",
            )
        })?;
    Ok(Buffered {
        status,
        content_type,
        retry_after,
        body,
    })
}

async fn send_chat(
    runtime: &Arc<Runtime>,
    account: &AccountCtx,
    version: &str,
    body: &Value,
) -> Result<reqwest::Response, ProxyError> {
    let mut request = runtime
        .http()
        .post(format!("{}/v1/chat/completions", runtime.base_url()))
        .bearer_auth(&account.token)
        .header(CONTENT_TYPE, "application/json")
        .header("x-client-version", version)
        .header("x-session-id", runtime.session_id_for(account))
        .header("x-turn-id", runtime.turn_id_for(account))
        // Explicitly opt out of FreePi retaining the latest prompt/reply
        // pair for inline ads. The router serves arbitrary client
        // conversations and never forwards their text to the ad service.
        .header("x-ad-context", "none");
    if let Some(ad_token) = runtime.take_ad_token_for(account) {
        request = request.header("x-freepi-ad-token", ad_token);
    }
    let request = request.json(body);

    tokio::time::timeout(HEADER_TIMEOUT, request.send())
        .await
        .map_err(|_| {
            ProxyError::new(
                504,
                "FreePi did not answer within 180 seconds.",
                "timeout_error",
            )
        })?
        .map_err(|e| {
            ProxyError::new(
                502,
                format!("Could not reach FreePi: {e}"),
                "upstream_error",
            )
        })
}

const IMAGE_OMITTED_TEXT: &str =
    "[image omitted: image input is not available for this FreePi account]";

fn redact_inline_data_images(text: &mut String) -> usize {
    let bytes = text.as_bytes();
    let needle = b"data:image/";
    let mut i = 0;
    let mut last_copied = 0;
    let mut count = 0;
    let mut out = String::new();

    while i + needle.len() <= bytes.len() {
        if !bytes[i..i + needle.len()].eq_ignore_ascii_case(needle) {
            i += 1;
            continue;
        }

        let after_scheme = i + needle.len();
        let header_limit = (after_scheme + 64).min(bytes.len());
        let mut comma = None;
        let mut scan = after_scheme;
        while scan < header_limit {
            let b = bytes[scan];
            if b == b',' {
                comma = Some(scan);
                break;
            }
            if b.is_ascii_whitespace()
                || matches!(b, b'"' | b'\'' | b'`' | b'<' | b'>' | b')' | b']')
            {
                break;
            }
            scan += 1;
        }

        let end = if let Some(comma_pos) = comma {
            let is_base64 = bytes[after_scheme..comma_pos]
                .windows(7)
                .last()
                .is_some_and(|w| w.eq_ignore_ascii_case(b";base64"));
            let mut pos = comma_pos + 1;
            if is_base64 {
                while pos < bytes.len()
                    && (bytes[pos].is_ascii_alphanumeric()
                        || matches!(bytes[pos], b'+' | b'/' | b'=' | b'-' | b'_'))
                {
                    pos += 1;
                }
            } else {
                while pos < bytes.len()
                    && !bytes[pos].is_ascii_whitespace()
                    && !matches!(bytes[pos], b'"' | b'\'' | b'`' | b'<' | b'>' | b')' | b']')
                {
                    pos += 1;
                }
            }
            pos
        } else {
            let mut pos = after_scheme;
            while pos < bytes.len()
                && !bytes[pos].is_ascii_whitespace()
                && !matches!(bytes[pos], b'"' | b'\'' | b'`' | b'<' | b'>' | b')' | b']')
            {
                pos += 1;
            }
            pos
        };

        out.push_str(&text[last_copied..i]);
        out.push_str(IMAGE_OMITTED_TEXT);
        count += 1;
        last_copied = end;
        i = end;
    }

    if count > 0 {
        out.push_str(&text[last_copied..]);
        *text = out;
    }
    count
}

fn omit_content_value(content: &mut Value) -> usize {
    match content {
        Value::String(text) => redact_inline_data_images(text),
        Value::Array(parts) => {
            let mut omitted = 0;
            for part in parts {
                let kind = part.get("type").and_then(Value::as_str);
                if matches!(kind, Some("image_url" | "input_image" | "image"))
                    || part.get("image_url").is_some()
                    || part.get("source").is_some()
                {
                    *part = serde_json::json!({
                        "type": "text",
                        "text": IMAGE_OMITTED_TEXT,
                    });
                    omitted += 1;
                    continue;
                }
                if let Some(Value::String(text)) = part.get_mut("text") {
                    omitted += redact_inline_data_images(text);
                }
                if let Some(nested) = part.get_mut("content") {
                    omitted += omit_content_value(nested);
                }
            }
            omitted
        }
        _ => 0,
    }
}

fn omit_image_inputs(body: &mut Value) -> usize {
    let Some(messages) = body.get_mut("messages").and_then(Value::as_array_mut) else {
        return 0;
    };
    let mut omitted = 0;
    for message in messages {
        if let Some(content) = message.get_mut("content") {
            omitted += omit_content_value(content);
        }
    }
    omitted
}

/// Identify a conversation by its opening: everything up to and including the
/// first user message. Later turns keep that opening, so they share the key.
/// Subagents open differently and so are separate conversations.
/// `None` for a first turn (nothing to protect yet) or an unreadable body.
fn conversation_key(body: &Value) -> Option<u64> {
    use std::hash::{Hash, Hasher};
    let messages = body.get("messages")?.as_array()?;
    let first_user = messages
        .iter()
        .position(|m| m.get("role").and_then(Value::as_str) == Some("user"))?;
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    for message in &messages[..=first_user] {
        message.to_string().hash(&mut hasher);
    }
    Some(hasher.finish())
}

/// A conversation that already has an assistant turn is a continuation.
fn is_continuation(body: &Value) -> bool {
    body.get("messages")
        .and_then(Value::as_array)
        .is_some_and(|messages| {
            messages
                .iter()
                .any(|m| m.get("role").and_then(Value::as_str) == Some("assistant"))
        })
}

/// Send a chat request on behalf of a listener.
///
/// A conversation that has started on one account stays on it: FreePi rejects
/// a conversation that moves between accounts. If that account is resting the
/// client gets a 429 to retry later instead of a switch.
///
/// A pool listener tries accounts in order (the one that last worked first).
/// When FreePi answers with a configured failover status (401 and 429 by
/// default) that account rests and the same request goes to the next one. A
/// listener pinned to one account never switches.
pub async fn send_upstream(
    runtime: &Arc<Runtime>,
    scope: &Scope,
    body: Value,
) -> Result<Upstream, ProxyError> {
    if let Some(reason) = runtime.credit_pause_reason() {
        return Err(ProxyError::new(
            429,
            format!("Router paused by Credit Guard: {reason}. Resume in Freepi Router."),
            "credit_guard_paused",
        ));
    }
    let (mut candidates, mut resting) = runtime.candidates(scope);
    let conversation = conversation_key(&body);
    if runtime.auto_switch()
        && is_continuation(&body)
        && let Some(key) = conversation
        && let Some(pinned) = runtime.pinned_account(key)
    {
        if let Some(position) = candidates.iter().position(|a| a.id == pinned) {
            let account = candidates.remove(position);
            candidates = vec![account];
        } else if let Some(wait) = runtime.cooldown_left(&pinned) {
            candidates.clear();
            resting = Some(wait);
        }
        // Pinned account gone from the config: the conversation is free again.
    }
    // Prefer an account that is not already serving a request (stable sort).
    candidates.sort_by_key(|account| runtime.slot_busy(&account.id));
    if candidates.is_empty() {
        if resting.is_some() && runtime.pool_all_rejected() {
            return Err(ProxyError::new(
                401,
                "Every FreePi account was rejected (401). Sign in again from the app.",
                "auth_error",
            ));
        }
        if let Some(wait) = resting {
            return Err(ProxyError::new(
                429,
                format!(
                    "Every FreePi account is resting after a 429/401. Try again in {}s.",
                    wait.as_secs().max(1)
                ),
                "rate_limit_error",
            ));
        }
        return Err(match scope {
            Scope::Account(id) => ProxyError::new(
                401,
                format!("Account \"{id}\" is not signed in, is switched off, or does not exist."),
                "auth_error",
            ),
            Scope::Pool => ProxyError::new(
                401,
                "No FreePi account is signed in. Sign in from the app or set FREEPI_TOKEN.",
                "auth_error",
            ),
        });
    }
    let failover_statuses = runtime.failover_statuses();
    let can_switch = runtime.auto_switch();
    let mut remaining = candidates.into_iter().peekable();
    // The most useful failed answer so far, in case every account fails.
    let mut held: Option<Upstream> = None;
    // Accounts that failed during this request. They only start resting once
    // the request shows the failure was theirs: another account got through,
    // or FreePi gave an explicit wait. Otherwise one request FreePi refuses on
    // its own (too large, say) would bench the whole pool.
    let mut failed: Vec<(AccountCtx, u16, Option<Duration>)> = Vec::new();
    loop {
        let account = remaining.next().expect("at least one candidate");
        runtime.note_account_request(&account);
        let upstream = send_with_account(runtime, &account, body.clone()).await?;
        let status = upstream.status();
        if can_switch && failover_statuses.contains(&status) {
            let retry_after = parse_retry_after(upstream.retry_after().as_deref());
            failed.push((account, status, retry_after));
            // A 429 tells the client to retry later; a 401 tells it to give
            // up. When accounts disagree, report the retryable one.
            held = Some(match held.take() {
                Some(previous) if status == 401 && previous.status() != 401 => previous,
                _ => upstream,
            });
            if remaining.peek().is_some() {
                continue;
            }
            // Nobody got through.
            for (failed_account, failed_status, wait) in &failed {
                let probe = *failed_status != 401 && wait.is_none();
                runtime.note_account_failover(failed_account, *failed_status, *wait, None, probe);
            }
            return Ok(held.take().expect("a failed answer is held"));
        }
        if can_switch {
            // This account answered, so the earlier failures were theirs.
            for (failed_account, failed_status, wait) in &failed {
                runtime.note_account_failover(
                    failed_account,
                    *failed_status,
                    *wait,
                    Some(&account),
                    false,
                );
            }
            if status < 400 {
                runtime.note_account_ok(&account);
                if let Some(key) = conversation {
                    runtime.pin_conversation(key, &account.id);
                }
            }
        }
        return Ok(upstream);
    }
}

async fn send_with_account(
    runtime: &Arc<Runtime>,
    account: &AccountCtx,
    mut body: Value,
) -> Result<Upstream, ProxyError> {
    let version = runtime.version().await;
    let mut ads_retried = false;
    let mut image_omitted_retried = false;
    let mut capacity_ad_retried = false;
    let mut capacity_fallback = false;
    let mut reset_retried = false;
    let mut overload_retried = false;

    // Wait for this account's slot; a second request would only earn a 429.
    let slot = runtime.acquire_slot(&account.id).await;

    loop {
        let response = send_chat(runtime, account, &version, &body).await?;
        let status = response.status().as_u16();

        if status == 401 {
            runtime.handle_unauthorized_for(account);
            return Ok(Upstream::Live(response, slot));
        }

        if status == 403 {
            let buffered = buffer(response).await?;
            let text = String::from_utf8_lossy(&buffered.body);
            if text.contains("ads_required") && runtime.auto_ad() && !ads_retried {
                ads_retried = true;
                if runtime.refresh_ad_for_request(account).await {
                    runtime.log(
                        LogLevel::Ad,
                        "Upstream asked for an ad; refreshed and retried.",
                    );
                    continue;
                }
            }
            if text.contains("image_input_not_allowed") && !image_omitted_retried {
                let omitted = omit_image_inputs(&mut body);
                if omitted > 0 {
                    image_omitted_retried = true;
                    runtime.log(
                        LogLevel::Warn,
                        format!(
                            "FreePi refused image input ({omitted} image(s) omitted; account needs GitHub >= 7 days or credits); retried text-only."
                        ),
                    );
                    continue;
                }
            }
            return Ok(Upstream::Buffered(buffered));
        }

        if status == 409 {
            let buffered = buffer(response).await?;
            let text = String::from_utf8_lossy(&buffered.body);
            if text.contains("concurrent_session") && !reset_retried {
                reset_retried = true;
                if runtime.reset_session(account).await {
                    runtime.log(
                        LogLevel::Warn,
                        "Released a stale FreePi session lease and retried.",
                    );
                    continue;
                }
                return Ok(Upstream::Buffered(buffered));
            }
            if text.contains("model_at_capacity") {
                if runtime.auto_ad() && !capacity_ad_retried {
                    capacity_ad_retried = true;
                    if runtime.refresh_ad_for_request(account).await {
                        continue;
                    }
                }
                let wanted = body
                    .get("model")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let target = runtime.default_model().await.unwrap_or_default();
                if !capacity_fallback && !target.is_empty() && target != wanted {
                    capacity_fallback = true;
                    body["model"] = Value::String(target.clone());
                    runtime.log(
                        LogLevel::Warn,
                        format!("Model {wanted} is at capacity; trying {target}."),
                    );
                    continue;
                }
                return Ok(Upstream::Buffered(buffered));
            }
            return Ok(Upstream::Buffered(buffered));
        }

        if (status == 502 || status == 503) && !overload_retried {
            let buffered = buffer(response).await?;
            let text = String::from_utf8_lossy(&buffered.body);
            if text.contains("upstream_error") || text.contains("overloaded") {
                overload_retried = true;
                runtime.log(
                    LogLevel::Warn,
                    format!("FreePi returned HTTP {status}; retrying once."),
                );
                tokio::time::sleep(Duration::from_secs(2)).await;
                continue;
            }
            return Ok(Upstream::Buffered(buffered));
        }

        return Ok(Upstream::Live(response, slot));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn omit_image_inputs_strips_inline_data_images_and_structured_parts() {
        let mut body = json!({
            "model": "deepseek-v4.1-flash",
            "messages": [
                {
                    "role": "tool",
                    "tool_call_id": "call_1",
                    "content": "<img src=\"data:image/png;base64,iVBORw0KGgoAAA==\"><div>ok</div>"
                },
                {
                    "role": "user",
                    "content": [
                        { "type": "text", "text": "before DATA:IMAGE/SVG+XML,%3Csvg%3E after" },
                        { "type": "image_url", "image_url": { "url": "https://example.com/a.png" } }
                    ]
                }
            ]
        });

        let omitted = omit_image_inputs(&mut body);
        assert_eq!(omitted, 3);
        assert_eq!(
            body["messages"][0]["content"],
            format!("<img src=\"{IMAGE_OMITTED_TEXT}\"><div>ok</div>")
        );
        assert_eq!(
            body["messages"][1]["content"][0]["text"],
            format!("before {IMAGE_OMITTED_TEXT} after")
        );
        assert_eq!(body["messages"][1]["content"][1]["type"], "text");
        assert_eq!(
            body["messages"][1]["content"][1]["text"],
            IMAGE_OMITTED_TEXT
        );
    }
}
