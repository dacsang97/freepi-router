//! The ad side of FreePi: fetch a banner creative and record a view when the
//! desktop window actually displayed it.

use serde::Deserialize;
use std::time::Duration;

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
    /// Present for desktop/web clients. This build renders the text
    /// creative, so the image fields are parsed but not painted.
    #[allow(dead_code)]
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
        let url = self.click_url.trim();
        (url.starts_with("https://") || url.starts_with("http://")).then_some(url)
    }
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

/// Fetch the current banner ad. `Ok(None)` is the server's "no ad right now"
/// (204) answer.
pub async fn fetch_next(
    client: &reqwest::Client,
    base_url: &str,
    token: &str,
    client_version: &str,
    trigger: &str,
    timezone: &str,
    session_id: &str,
) -> Result<Option<AdNext>, String> {
    let url = format!(
        "{}/ads/next?slot=banner",
        base_url.trim().trim_end_matches('/')
    );
    let response = client
        .get(url)
        .bearer_auth(token)
        .header("x-session-id", session_id)
        .header("x-turn-id", uuid::Uuid::new_v4().to_string())
        .header("x-client-version", client_version)
        .header("x-client-os", client_platform(std::env::consts::OS))
        .header("x-client-arch", client_arch(std::env::consts::ARCH))
        .header("x-client-timezone", timezone)
        .header("x-client-locale", "en-US")
        .header("x-ad-trigger", trigger)
        .header("x-ad-layout", "2")
        // Do not send the user's prompt or replies to the ad service. The
        // router handles arbitrary client conversations, so this explicit
        // opt-out is the privacy-preserving default.
        .header("x-ad-context", "none")
        .header(
            "user-agent",
            format!("freepi-router/{}", env!("CARGO_PKG_VERSION")),
        )
        .timeout(Duration::from_secs(10))
        .send()
        .await
        .map_err(|e| format!("Could not reach FreePi ads: {e}"))?;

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
        return Err(match detail {
            Some(message) => format!("Ads returned HTTP {status}: {message}"),
            None => format!("Ads returned HTTP {status}."),
        });
    }
    response
        .json::<AdNext>()
        .await
        .map(Some)
        .map_err(|e| format!("Ads returned an unexpected reply: {e}"))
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
}
