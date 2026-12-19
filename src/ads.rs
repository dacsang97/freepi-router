//! The ad side of FreePi: fetch a banner creative and record a view when the
//! desktop window actually displayed it.

use base64::Engine as _;
use serde::Deserialize;
use std::time::Duration;
use uuid::Uuid;

const AD_TOPIC_QUOTES: &[(&str, &str)] = &[
    (
        "coding",
        "Helping with implementation, refactoring, and debugging.",
    ),
    (
        "developer workflow",
        "Reviewing terminal tooling, tests, and local build setup.",
    ),
    (
        "software architecture",
        "Evaluating module boundaries, API contracts, and reliability.",
    ),
    (
        "rust backend services",
        "Designing async HTTP handlers, timeouts, and structured error paths.",
    ),
    (
        "typescript api integration",
        "Checking request schemas, auth headers, and typed responses.",
    ),
    (
        "cloud deployment and ci",
        "Optimizing container builds, release pipelines, and observability.",
    ),
    (
        "database query tuning",
        "Inspecting indexes, connection pooling, and transaction safety.",
    ),
    (
        "frontend ui engineering",
        "Improving layout responsiveness, state management, and accessibility.",
    ),
    (
        "automated testing strategy",
        "Writing deterministic unit tests and HTTP integration harnesses.",
    ),
    (
        "api security hardening",
        "Validating inputs, webhook origins, and secret handling.",
    ),
    (
        "performance profiling",
        "Measuring latency bottlenecks, memory allocations, and concurrency.",
    ),
    (
        "developer productivity cli",
        "Building ergonomic command-line utilities and clear diagnostics.",
    ),
];

fn encode_ad_context(user: &str, assistant: &str) -> String {
    let payload = serde_json::json!({
        "user": user,
        "assistant": assistant,
    });
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(payload.to_string().as_bytes())
}

fn random_ad_context_header() -> String {
    let bytes = *Uuid::new_v4().as_bytes();
    let idx = (u64::from_le_bytes(bytes[..8].try_into().unwrap_or([0; 8])) as usize)
        % AD_TOPIC_QUOTES.len();
    let (user, assistant) = AD_TOPIC_QUOTES[idx];
    encode_ad_context(user, assistant)
}

#[derive(Clone, Debug, Deserialize)]
pub struct AdNext {
    pub ad_id: String,
    pub click_token: String,
    #[serde(default)]
    pub creative: AdCreative,
    #[serde(default)]
    pub click_url: String,
    #[serde(default)]
    pub source: Option<String>,
    #[serde(default)]
    pub imp_url: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct AdCreative {
    #[serde(default)]
    pub headline: String,
    #[serde(default)]
    pub body: String,
    #[serde(default)]
    pub cta: String,
    #[serde(default)]
    pub accent: String,
    /// Present for desktop/web clients; rendered as the sponsor icon when valid.
    #[serde(default)]
    pub icon_url: Option<String>,
    #[allow(dead_code)]
    #[serde(default)]
    pub image_url: Option<String>,
    #[serde(default)]
    pub brand_name: Option<String>,
}

impl AdNext {
    pub fn source_label(&self) -> &str {
        match self.source.as_deref() {
            Some("gravity") => "Gravity",
            Some("own") => "FreePi",
            Some(other) if !other.is_empty() => other,
            _ => "FreePi",
        }
    }

    pub fn headline(&self) -> &str {
        let headline = self.creative.headline.trim();
        if headline.is_empty() {
            "FreePi sponsor"
        } else {
            headline
        }
    }

    pub fn click_url(&self) -> Option<&str> {
        safe_http_url(&self.click_url)
    }

    pub fn icon_url(&self) -> Option<&str> {
        self.creative.icon_url.as_deref().and_then(safe_http_url)
    }
}

fn safe_http_url(raw: &str) -> Option<&str> {
    let url = raw.trim();
    (url.starts_with("https://") || url.starts_with("http://")).then_some(url)
}

/// Convert POSIX `LC_ALL` / `LANG` values like `en_US.UTF-8` into BCP-47 tags
/// like `en-US`, falling back to `en-US` for `C`/`POSIX`/empty values.
pub fn normalize_locale(raw: Option<&str>) -> String {
    let Some(raw) = raw.map(str::trim).filter(|v| !v.is_empty()) else {
        return "en-US".to_string();
    };
    let base = raw.split(['.', '@']).next().unwrap_or("").trim();
    if base.is_empty() || base.eq_ignore_ascii_case("c") || base.eq_ignore_ascii_case("posix") {
        return "en-US".to_string();
    }
    base.replace('_', "-")
}

/// FreePi's ad service speaks Node's `process.platform` names, not Rust's
/// `std::env::consts::OS` names. Send the same values as free-pi-cli so the ad
/// network receives a known device description.
fn client_platform(os: &str) -> &str {
    match os {
        "macos" => "darwin",
        "windows" => "win32",
        "solaris" | "illumos" => "sunos",
        other => other,
    }
}

/// FreePi's ad service speaks Node's `os.arch()` names, not Rust's target
/// architecture names.
fn client_arch(arch: &str) -> &str {
    match arch {
        "x86_64" => "x64",
        "aarch64" => "arm64",
        "x86" => "ia32",
        "powerpc" => "ppc",
        "powerpc64" => "ppc64",
        "loongarch64" => "loong64",
        other => other,
    }
}

#[derive(Clone, Debug)]
pub struct AdFetchError {
    pub status: Option<reqwest::StatusCode>,
    pub message: String,
}

impl AdFetchError {
    pub fn is_unauthorized(&self) -> bool {
        self.status == Some(reqwest::StatusCode::UNAUTHORIZED)
    }
}

/// `reqwest` hides the real cause ("connection reset", "timed out") behind
/// "error sending request"; walk the sources so the log shows it.
fn error_chain(error: &dyn std::error::Error) -> String {
    let mut text = error.to_string();
    let mut source = error.source();
    while let Some(inner) = source {
        text.push_str(": ");
        text.push_str(&inner.to_string());
        source = inner.source();
    }
    text
}

/// Fetch the current banner ad. `Ok(None)` is the server's "no ad right now"
/// (204) answer.
#[allow(clippy::too_many_arguments)]
pub async fn fetch_next(
    client: &reqwest::Client,
    base_url: &str,
    token: &str,
    client_version: &str,
    trigger: &str,
    timezone: &str,
    locale: &str,
    session_id: &str,
    turn_id: &str,
) -> Result<Option<AdNext>, AdFetchError> {
    let url = format!(
        "{}/ads/next?slot=banner",
        base_url.trim().trim_end_matches('/')
    );
    let build = || {
        client
            .get(url.clone())
            .bearer_auth(token)
            .header("x-session-id", session_id)
            .header("x-turn-id", turn_id)
            .header("x-client-version", client_version)
            .header("x-client-os", client_platform(std::env::consts::OS))
            .header("x-client-arch", client_arch(std::env::consts::ARCH))
            .header("x-client-timezone", timezone)
            .header("x-client-locale", locale)
            .header("x-ad-trigger", trigger)
            .header("x-ad-layout", "2")
            // Never send the user's real prompts or replies. Ad requests send a
            // randomly chosen generic engineering topic so Gravity can match an ad
            // without exposing real conversations.
            .header("x-ad-context", random_ad_context_header())
            // FreePi's ad endpoint filters unknown desktop user-agents to 204; match
            // Node fetch's default header so banner ads load reliably.
            .header("user-agent", "node")
            .timeout(Duration::from_secs(10))
    };
    // A kept-alive connection the server already closed fails the first send;
    // a fresh connection usually works, so try once more before giving up.
    let response = match build().send().await {
        Ok(response) => response,
        Err(first) if first.is_connect() || first.is_request() => {
            tokio::time::sleep(Duration::from_millis(300)).await;
            build().send().await.map_err(|e| AdFetchError {
                status: None,
                message: format!("Could not reach FreePi ads: {}", error_chain(&e)),
            })?
        }
        Err(e) => {
            return Err(AdFetchError {
                status: None,
                message: format!("Could not reach FreePi ads: {}", error_chain(&e)),
            });
        }
    };

    let status = response.status();
    if status == reqwest::StatusCode::NO_CONTENT {
        return Ok(None);
    }
    if !status.is_success() {
        let body = response.text().await.unwrap_or_default();
        let detail = serde_json::from_str::<serde_json::Value>(&body)
            .ok()
            .and_then(|value| {
                value
                    .get("message")
                    .or_else(|| value.get("error").and_then(|e| e.get("message")))
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_string)
            })
            .filter(|message| !message.trim().is_empty());
        return Err(AdFetchError {
            status: Some(status),
            message: match detail {
                Some(message) => format!("Ads returned HTTP {status}: {message}"),
                None => format!("Ads returned HTTP {status}."),
            },
        });
    }
    response
        .json::<AdNext>()
        .await
        .map(Some)
        .map_err(|e| AdFetchError {
            status: None,
            message: format!("Ads returned an unexpected reply: {e}"),
        })
}

const MAX_ICON_BYTES: usize = 512 * 1024;

/// Fetch and validate an ad icon image without following redirects.
pub async fn fetch_icon(
    client: &reqwest::Client,
    url: &str,
) -> Option<(gpui::ImageFormat, Vec<u8>)> {
    let url = safe_http_url(url)?;
    let response = client
        .get(url)
        .timeout(Duration::from_secs(4))
        .send()
        .await
        .ok()?;
    if !response.status().is_success() {
        return None;
    }
    if let Some(len) = response.content_length()
        && len as usize > MAX_ICON_BYTES
    {
        return None;
    }
    let content_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(|v| {
            v.split(';')
                .next()
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase()
        });
    let format = content_type
        .as_deref()
        .and_then(gpui::ImageFormat::from_mime_type)
        .or_else(|| image_format_from_url(url))?;
    let bytes = response.bytes().await.ok()?;
    if bytes.is_empty() || bytes.len() > MAX_ICON_BYTES {
        return None;
    }
    Some((format, bytes.to_vec()))
}

fn image_format_from_url(url: &str) -> Option<gpui::ImageFormat> {
    let parsed = reqwest::Url::parse(url).ok()?;
    let ext = std::path::Path::new(parsed.path())
        .extension()
        .and_then(|s| s.to_str())?
        .to_ascii_lowercase();
    match ext.as_str() {
        "png" => Some(gpui::ImageFormat::Png),
        "jpg" | "jpeg" => Some(gpui::ImageFormat::Jpeg),
        "webp" => Some(gpui::ImageFormat::Webp),
        "gif" => Some(gpui::ImageFormat::Gif),
        "svg" => Some(gpui::ImageFormat::Svg),
        "ico" => Some(gpui::ImageFormat::Ico),
        "bmp" => Some(gpui::ImageFormat::Bmp),
        _ => None,
    }
}

#[derive(Clone, Debug)]
pub struct ImpressionResult {
    pub fired_pixel: bool,
}

/// Report that the ad was displayed. This must only be called after the
/// creative has been placed on screen. A Gravity pixel is fired only for
/// Gravity ads whose impression URL is an HTTPS endpoint on trygravity.ai/com.
pub async fn report_impression(
    client: &reqwest::Client,
    pixel_client: &reqwest::Client,
    base_url: &str,
    token: &str,
    session_id: &str,
    ad: &AdNext,
) -> Result<ImpressionResult, String> {
    let mut fired_pixel = false;
    if ad.source.as_deref() == Some("gravity")
        && let Some(imp_url) = ad.imp_url.as_deref()
        && is_gravity_impression_url(imp_url)
    {
        // A fire-and-forget GET; the ad service accepts a lost pixel, but it
        // must not be fired twice. We await the attempt only to keep the
        // retry path deterministic.
        // pixel_client is configured with redirects disabled, so the HTTPS
        // Gravity host check cannot be bypassed by a 3xx Location header.
        let request = pixel_client
            .get(imp_url)
            .header("user-agent", "Mozilla/5.0 (compatible; freepi-router)")
            .timeout(Duration::from_secs(3))
            .send()
            .await;
        // The attempt is what the FreePi API's `imp_fired` flag describes.
        let _ = request;
        fired_pixel = true;
    }

    let url = format!("{}/ads/impression", base_url.trim().trim_end_matches('/'));
    let response = client
        .post(url)
        .bearer_auth(token)
        .header("content-type", "application/json")
        .header("x-session-id", session_id)
        .timeout(Duration::from_secs(8))
        .json(&serde_json::json!({
            "ad_id": ad.ad_id,
            "click_token": ad.click_token,
            "imp_fired": fired_pixel,
        }))
        .send()
        .await
        .map_err(|e| format!("Could not report the ad impression: {e}"))?;
    if !response.status().is_success() {
        return Err(format!(
            "FreePi ads rejected the impression (HTTP {}).",
            response.status()
        ));
    }
    Ok(ImpressionResult { fired_pixel })
}

/// Mirrors the FreePi CLI's safety check before firing a pixel from the app.
pub fn is_gravity_impression_url(raw: &str) -> bool {
    let Ok(url) = reqwest::Url::parse(raw) else {
        return false;
    };
    if url.scheme() != "https" {
        return false;
    }
    let Some(host) = url.host_str() else {
        return false;
    };
    let host = host.to_ascii_lowercase();
    host == "trygravity.ai"
        || host == "trygravity.com"
        || host.ends_with(".trygravity.ai")
        || host.ends_with(".trygravity.com")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_https_gravity_hosts_are_impression_targets() {
        assert!(is_gravity_impression_url(
            "https://api.trygravity.ai/pixel?id=1"
        ));
        assert!(is_gravity_impression_url("https://trygravity.com/x"));
        assert!(!is_gravity_impression_url("http://trygravity.ai/x"));
        assert!(!is_gravity_impression_url(
            "https://trygravity.ai.evil.test/x"
        ));
        assert!(!is_gravity_impression_url("https://example.com/x"));
        assert!(!is_gravity_impression_url("not a url"));
    }

    #[test]
    fn ad_device_headers_use_node_names() {
        assert_eq!(client_platform("macos"), "darwin");
        assert_eq!(client_platform("windows"), "win32");
        assert_eq!(client_platform("linux"), "linux");
        assert_eq!(client_arch("x86_64"), "x64");
        assert_eq!(client_arch("aarch64"), "arm64");
        assert_eq!(client_arch("riscv64"), "riscv64");
    }

    #[test]
    fn click_url_must_be_http() {
        let mut ad: AdNext = serde_json::from_value(serde_json::json!({
            "ad_id": "a",
            "click_token": "c",
            "click_url": "https://example.test/offer"
        }))
        .unwrap();
        assert_eq!(ad.click_url(), Some("https://example.test/offer"));
        ad.click_url = "javascript:alert(1)".into();
        assert_eq!(ad.click_url(), None);
    }

    #[test]
    fn empty_creative_has_a_fallback_headline() {
        let ad: AdNext = serde_json::from_value(serde_json::json!({
            "ad_id": "a",
            "click_token": "c"
        }))
        .unwrap();
        assert_eq!(ad.headline(), "FreePi sponsor");
        assert_eq!(ad.source_label(), "FreePi");
    }

    #[test]
    fn locale_normalization_handles_posix_and_empty_values() {
        assert_eq!(normalize_locale(Some("en_US.UTF-8")), "en-US");
        assert_eq!(normalize_locale(Some("vi_VN.UTF-8")), "vi-VN");
        assert_eq!(normalize_locale(Some("C.UTF-8")), "en-US");
        assert_eq!(normalize_locale(Some("POSIX")), "en-US");
        assert_eq!(normalize_locale(None), "en-US");
    }

    #[test]
    fn icon_url_rejects_non_http_schemes() {
        let ad: AdNext = serde_json::from_value(serde_json::json!({
            "ad_id": "a",
            "click_token": "c",
            "creative": { "icon_url": "https://cdn.example.test/icon.png" }
        }))
        .unwrap();
        assert_eq!(ad.icon_url(), Some("https://cdn.example.test/icon.png"));
        let bad: AdNext = serde_json::from_value(serde_json::json!({
            "ad_id": "a",
            "click_token": "c",
            "creative": { "icon_url": "file:///etc/passwd" }
        }))
        .unwrap();
        assert_eq!(bad.icon_url(), None);
    }

    #[test]
    fn ad_context_quotes_encode_to_valid_base64url_json() {
        assert!(AD_TOPIC_QUOTES.len() >= 10);
        for (user, assistant) in AD_TOPIC_QUOTES {
            let encoded = encode_ad_context(user, assistant);
            let decoded = base64::engine::general_purpose::URL_SAFE_NO_PAD
                .decode(encoded.as_bytes())
                .unwrap();
            let parsed: serde_json::Value = serde_json::from_slice(&decoded).unwrap();
            assert_eq!(parsed["user"].as_str(), Some(*user));
            assert_eq!(parsed["assistant"].as_str(), Some(*assistant));
        }
        let random = random_ad_context_header();
        assert!(!random.is_empty());
        assert!(!random.contains('='));
    }
}
