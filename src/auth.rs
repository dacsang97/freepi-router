//! FreePi sign-in helpers.
//!
//! Primary flow matches `free-pi-cli`: browser "Connect this terminal" sign-in
//! (`POST /auth/connect/start`, then polling `POST /auth/connect/poll` while
//! the user signs in on `freepi.ai` with GitHub, Google, or email). When web
//! connect is unavailable or the user chooses it, falls back to the GitHub
//! device flow (`POST /auth/github/device`, `POST /auth/consent`,
//! `POST /auth/token`). Also accepts an existing token through `FREEPI_TOKEN`
//! or `~/.free-pi/agent/credentials.json`.

use crate::config::{self, AppConfig};
use serde::Deserialize;
use std::time::Duration;
use std::{env, fs};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TokenSource {
    App,
    Env,
    FreePiCli,
    None,
}

impl TokenSource {
    pub fn label(self) -> &'static str {
        match self {
            Self::App => "App sign-in",
            Self::Env => "FREEPI_TOKEN",
            Self::FreePiCli => "FreePi CLI",
            Self::None => "Not signed in",
        }
    }

    pub fn is_signed_in(self) -> bool {
        !matches!(self, Self::None)
    }
}

#[derive(Clone, Debug)]
pub struct ResolvedToken {
    pub token: String,
    pub source: TokenSource,
    /// Normalized origin that issued this token, when it can be established.
    pub issuer: Option<String>,
    /// Guest trial tokens cannot be revoked with /auth/logout-all.
    pub guest: bool,
}

/// Resolve the account token without copying imported credentials into the app's
/// config. Order: the app's own sign-in, then `FREEPI_TOKEN`, then FreePi CLI.
pub fn resolve_token(config: &AppConfig) -> Option<ResolvedToken> {
    // An explicit app-level sign-out wins over any ambient token source until
    // the user signs in through the app again. This is what makes the in-app
    // logout complete even when FREEPI_TOKEN or a CLI credential still exists.
    if config.signed_out {
        return None;
    }
    if !config.token.trim().is_empty() && app_token_is_for_origin(config) {
        let token = config.token.trim().to_string();
        return Some(ResolvedToken {
            guest: token_is_guest(&token),
            token,
            source: TokenSource::App,
            issuer: app_token_issuer(config),
        });
    }
    if let Some(token) = env::var("FREEPI_TOKEN")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
    {
        return Some(ResolvedToken {
            issuer: token_issuer_from_jwt(&token),
            guest: token_is_guest(&token),
            token,
            source: TokenSource::Env,
        });
    }
    read_cli_credential_for(&config.base_url).map(|credential| ResolvedToken {
        issuer: Some(credential.issuer),
        guest: token_is_guest(&credential.token),
        token: credential.token,
        source: TokenSource::FreePiCli,
    })
}

/// Read `{"token": "...", "issuer": "..."}` written by free-pi-cli. Invalid
/// files are ignored so a broken CLI sign-in can never prevent the desktop app
/// from starting. If the file names an issuer that does not match the
/// configured upstream, the credential belongs to another server and is ignored,
/// matching free-pi-cli's own issuer check.
struct CliCredential {
    token: String,
    issuer: String,
}

fn read_cli_credential_for(base_url: &str) -> Option<CliCredential> {
    let raw = fs::read_to_string(config::free_pi_credentials_path()).ok()?;
    credential_from_json(&raw, base_url)
}

fn credential_from_json(raw: &str, base_url: &str) -> Option<CliCredential> {
    let value: serde_json::Value = serde_json::from_str(raw).ok()?;
    let token = value
        .get("token")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|v| !v.is_empty())?;
    // A legacy credentials file has no issuer. Its JWT `iss` claim decides
    // where it belongs; a token without a usable claim defaults to production,
    // exactly like free-pi-cli. This token is never sent to another origin.
    let issuer = value
        .get("issuer")
        .and_then(serde_json::Value::as_str)
        .and_then(origin)
        .or_else(|| token_issuer_from_jwt(token))
        .or_else(|| origin(config::DEFAULT_BASE_URL))?;
    (Some(issuer.clone()) == origin(base_url)).then(|| CliCredential {
        token: token.to_string(),
        issuer,
    })
}

#[cfg(test)]
fn token_from_credentials(raw: &str, base_url: &str) -> Option<String> {
    credential_from_json(raw, base_url).map(|credential| credential.token)
}

/// True when the app's own token was minted by the configured upstream. A
/// config from before `token_issuer` existed is resolved through the JWT `iss`
/// claim, or production when the token has no usable claim.
fn app_token_issuer(config: &AppConfig) -> Option<String> {
    config
        .token_issuer
        .as_deref()
        .and_then(origin)
        .or_else(|| token_issuer_from_jwt(&config.token))
        .or_else(|| origin(config::DEFAULT_BASE_URL))
}

fn app_token_is_for_origin(config: &AppConfig) -> bool {
    let issuer = app_token_issuer(config);
    issuer.is_some() && issuer == origin(&config.base_url)
}

/// Unverified `iss` claim of a JWT, normalized to an origin. Used only to
/// decide which server a legacy stored credential belongs to.
fn jwt_payload(token: &str) -> Option<serde_json::Value> {
    use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
    let payload = token.split('.').nth(1)?.trim_end_matches('=');
    let decoded = URL_SAFE_NO_PAD.decode(payload).ok()?;
    serde_json::from_slice(&decoded).ok()
}

fn token_issuer_from_jwt(token: &str) -> Option<String> {
    origin(jwt_payload(token)?.get("iss")?.as_str()?)
}

/// Stable identifier for the account behind `token` (JWT `sub` when present,
/// otherwise the raw token). Used to detect account switches in `Runtime`.
pub fn account_identity(token: &str) -> String {
    if let Some(sub) = jwt_payload(token)
        .and_then(|value| {
            value
                .get("sub")
                .and_then(serde_json::Value::as_str)
                .map(str::to_string)
        })
        .filter(|sub| !sub.trim().is_empty())
    {
        format!("sub:{sub}")
    } else {
        token.trim().to_string()
    }
}

fn token_is_guest(token: &str) -> bool {
    jwt_payload(token)
        .and_then(|value| value.get("guest").and_then(serde_json::Value::as_bool))
        .unwrap_or(false)
}

/// True when `token` was minted by the server at `base_url`. A token without a
/// usable `iss` claim belongs to production, like the primary sign-in rules.
pub fn token_matches_origin(token: &str, base_url: &str) -> bool {
    let issuer = token_issuer_from_jwt(token).or_else(|| origin(config::DEFAULT_BASE_URL));
    issuer.is_some() && issuer == origin(base_url)
}

pub fn origin(url: &str) -> Option<String> {
    let url = reqwest::Url::parse(url.trim()).ok()?;
    if !matches!(url.scheme(), "http" | "https") {
        return None;
    }
    Some(url.origin().ascii_serialization())
}

/// `POST /auth/logout-all`: revoke every FreePi session for this account.
/// The caller must pass a no-redirect client so the Bearer token cannot be
/// forwarded through a 3xx response. Only an exact 204 counts as confirmed,
/// matching free-pi-cli's logout contract.
pub async fn revoke_all_session(
    client: &reqwest::Client,
    base_url: &str,
    token: &str,
) -> Result<(), String> {
    let url = format!("{}/auth/logout-all", base_url.trim().trim_end_matches('/'));
    let response = client
        .post(url)
        .bearer_auth(token)
        .timeout(Duration::from_secs(5))
        .send()
        .await
        .map_err(|error| format!("Could not reach FreePi to revoke the sign-in: {error}"))?;
    if response.status() == reqwest::StatusCode::NO_CONTENT {
        Ok(())
    } else {
        Err(format!(
            "FreePi did not confirm the sign-out (HTTP {}).",
            response.status()
        ))
    }
}

pub fn device_report() -> (Option<String>, Option<String>) {
    let timezone = iana_time_zone::get_timezone().ok();
    let locale = env::var("LC_ALL")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .or_else(|| env::var("LANG").ok().filter(|v| !v.trim().is_empty()));
    (timezone, locale)
}

#[derive(Clone, Debug, Deserialize)]
pub struct ConnectStart {
    pub session_id: String,
    pub poll_secret: String,
    pub confirm_code: String,
    pub connect_url: String,
    #[serde(default = "default_connect_expires")]
    pub expires_in: u64,
    #[serde(default = "default_connect_interval")]
    pub interval: u64,
}

fn default_connect_expires() -> u64 {
    1800
}

fn default_connect_interval() -> u64 {
    2
}

#[derive(Clone, Debug, Deserialize)]
pub struct DeviceStart {
    pub session_id: String,
    pub user_code: String,
    pub verification_uri: String,
    #[serde(default = "default_interval")]
    pub interval: u64,
    #[serde(default)]
    pub expires_in: Option<u64>,
    #[serde(default)]
    pub verification_uri_complete: Option<String>,
    #[serde(default)]
    pub poll_secret: Option<String>,
}

fn default_interval() -> u64 {
    5
}

impl DeviceStart {
    pub fn browser_url(&self) -> String {
        self.verification_uri_complete
            .clone()
            .unwrap_or_else(|| self.verification_uri.clone())
    }
}

/// Returns `raw` without ASCII control characters when it is an http(s) URL
/// with no whitespace, matching `free-pi-cli`'s safe-URL check while allowing
/// `http://` for local test/mirror upstreams.
pub fn safe_browser_url(raw: &str) -> Option<String> {
    let cleaned: String = raw.trim().chars().filter(|c| !c.is_control()).collect();
    if !(cleaned.starts_with("https://") || cleaned.starts_with("http://")) {
        return None;
    }
    if cleaned.chars().any(char::is_whitespace) {
        return None;
    }
    reqwest::Url::parse(&cleaned)
        .ok()
        .filter(|url| matches!(url.scheme(), "http" | "https") && url.host_str().is_some())
        .map(|_| cleaned)
}

#[derive(Clone, Debug)]
pub enum TokenPoll {
    Pending { retry_after: Option<u64> },
    Token(String),
}

#[derive(Clone, Debug)]
pub enum PollFailure {
    Transient(String),
    Terminal(String),
}

#[derive(Clone, Debug)]
pub enum ConnectStartError {
    Fallback(String),
    Terminal(String),
}

fn base_url(base_url: &str) -> String {
    base_url.trim().trim_end_matches('/').to_string()
}

fn error_text(status: reqwest::StatusCode, body: &serde_json::Value) -> String {
    let message = body
        .get("message")
        .and_then(serde_json::Value::as_str)
        .or_else(|| {
            body.get("error")
                .and_then(|error| error.get("message"))
                .and_then(serde_json::Value::as_str)
        })
        .map(str::trim)
        .filter(|v| !v.is_empty());
    match message {
        Some(message) => message.to_string(),
        None if status == reqwest::StatusCode::TOO_MANY_REQUESTS => {
            "Too many sign-in attempts. Wait a minute and try again.".to_string()
        }
        None => format!("FreePi sign-in failed (HTTP {status})."),
    }
}

async fn json_body(response: reqwest::Response) -> serde_json::Value {
    response
        .json::<serde_json::Value>()
        .await
        .unwrap_or_else(|_| serde_json::Value::Null)
}

/// `POST /auth/connect/start`: FreePi web "Connect this terminal" sign-in.
/// Consent is recorded by this call, so no separate `/auth/consent` call is needed.
pub async fn start_connect(
    client: &reqwest::Client,
    base: &str,
) -> Result<ConnectStart, ConnectStartError> {
    let url = format!("{}/auth/connect/start", base_url(base));
    let response = client
        .post(url)
        .timeout(Duration::from_secs(12))
        .json(&serde_json::json!({
            "consent_version": config::CONSENT_VERSION,
            "client": {
                "os": std::env::consts::OS,
                "cli_version": format!("freepi-router/{}", config::APP_VERSION),
            }
        }))
        .send()
        .await
        .map_err(|e| ConnectStartError::Fallback(format!("Can't reach FreePi: {e}")))?;
    let status = response.status();
    if !status.is_success() {
        let body = json_body(response).await;
        let code = body.get("code").and_then(serde_json::Value::as_str);
        if code == Some("region_unavailable") {
            return Err(ConnectStartError::Terminal(error_text(status, &body)));
        }
        return Err(ConnectStartError::Fallback(error_text(status, &body)));
    }
    let mut connect = response.json::<ConnectStart>().await.map_err(|e| {
        ConnectStartError::Fallback(format!("FreePi returned an unexpected sign-in reply: {e}"))
    })?;
    let Some(safe_url) = safe_browser_url(&connect.connect_url) else {
        return Err(ConnectStartError::Fallback(
            "FreePi web sign-in did not return a valid link.".to_string(),
        ));
    };
    connect.connect_url = safe_url;
    connect.confirm_code = connect
        .confirm_code
        .trim()
        .chars()
        .filter(|c| !c.is_control())
        .collect();
    Ok(connect)
}

/// `POST /auth/github/device` with the poll-secret opt-in.
pub async fn start_device(client: &reqwest::Client, base: &str) -> Result<DeviceStart, String> {
    let url = format!("{}/auth/github/device", base_url(base));
    let response = client
        .post(url)
        .timeout(Duration::from_secs(12))
        .json(&serde_json::json!({ "poll_secret": true }))
        .send()
        .await
        .map_err(|e| format!("Can't reach FreePi: {e}"))?;
    let status = response.status();
    if !status.is_success() {
        let body = json_body(response).await;
        return Err(error_text(status, &body));
    }
    response
        .json::<DeviceStart>()
        .await
        .map_err(|e| format!("FreePi returned an unexpected sign-in reply: {e}"))
}

/// `POST /auth/consent`. The button that starts this flow is labelled
/// "Agree & sign in", and the consent text is shown in the app.
pub async fn submit_consent(
    client: &reqwest::Client,
    base: &str,
    session_id: &str,
) -> Result<(), String> {
    let url = format!("{}/auth/consent", base_url(base));
    let response = client
        .post(url)
        .timeout(Duration::from_secs(12))
        .json(&serde_json::json!({
            "session_id": session_id,
            "consent_version": config::CONSENT_VERSION,
        }))
        .send()
        .await
        .map_err(|e| format!("Can't reach FreePi: {e}"))?;
    let status = response.status();
    if !status.is_success() {
        let body = json_body(response).await;
        return Err(error_text(status, &body));
    }
    Ok(())
}

/// `POST /auth/connect/poll` (web connect poll endpoint).
/// Uses a 120s timeout because the server claims delivery before signing the JWT;
/// a shorter timeout could fire mid-claim and trigger `409 already_used` on retry.
pub async fn poll_connect(
    client: &reqwest::Client,
    base: &str,
    session_id: &str,
    poll_secret: &str,
) -> Result<TokenPoll, PollFailure> {
    poll_endpoint(
        client,
        base,
        "/auth/connect/poll",
        session_id,
        Some(poll_secret),
        Duration::from_secs(120),
    )
    .await
}

/// `POST /auth/token` (the device-flow poll endpoint).
pub async fn poll_token(
    client: &reqwest::Client,
    base: &str,
    session_id: &str,
    poll_secret: Option<&str>,
) -> Result<TokenPoll, PollFailure> {
    poll_endpoint(
        client,
        base,
        "/auth/token",
        session_id,
        poll_secret,
        Duration::from_secs(30),
    )
    .await
}

async fn poll_endpoint(
    client: &reqwest::Client,
    base: &str,
    endpoint: &str,
    session_id: &str,
    poll_secret: Option<&str>,
    timeout: Duration,
) -> Result<TokenPoll, PollFailure> {
    let (timezone, locale) = device_report();
    let mut payload = serde_json::json!({ "session_id": session_id });
    if let Some(secret) = poll_secret.filter(|s| !s.is_empty()) {
        payload["poll_secret"] = serde_json::Value::String(secret.to_string());
    }
    if let Some(timezone) = timezone {
        payload["timezone"] = serde_json::Value::String(timezone);
    }
    if let Some(locale) = locale {
        payload["locale"] = serde_json::Value::String(locale);
    }

    let url = format!("{}{}", base_url(base), endpoint);
    let response = client
        .post(url)
        .timeout(timeout)
        .json(&payload)
        .send()
        .await
        .map_err(|e| PollFailure::Transient(format!("Can't reach FreePi: {e}")))?;
    let status = response.status();
    if !status.is_success() {
        let body = json_body(response).await;
        let code = body.get("code").and_then(serde_json::Value::as_str);
        let msg = body.get("message").and_then(serde_json::Value::as_str);

        if status == reqwest::StatusCode::FORBIDDEN && code == Some("consent_required") {
            return Err(PollFailure::Terminal(
                "FreePi did not record consent before polling.".to_string(),
            ));
        }
        if status == reqwest::StatusCode::FORBIDDEN && code == Some("denied") {
            return Err(PollFailure::Terminal(
                "Sign-in was cancelled in the browser. Start sign-in again.".to_string(),
            ));
        }
        if status == reqwest::StatusCode::GONE || msg == Some("expired_token") {
            return Err(PollFailure::Terminal(
                "This sign-in code expired. Start sign-in again.".to_string(),
            ));
        }
        if status == reqwest::StatusCode::CONFLICT || code == Some("already_used") {
            return Err(PollFailure::Terminal(
                "The browser sign-in completed, but the reply was lost. Start sign-in again."
                    .to_string(),
            ));
        }
        if code == Some("access_denied")
            || (status == reqwest::StatusCode::BAD_GATEWAY
                && code == Some("upstream_error")
                && msg == Some("access_denied"))
        {
            return Err(PollFailure::Terminal(
                "Sign-in was cancelled. Start sign-in again.".to_string(),
            ));
        }
        if code == Some("account_ceiling") {
            return Err(PollFailure::Terminal(error_text(status, &body)));
        }
        if status.is_server_error() || status == reqwest::StatusCode::TOO_MANY_REQUESTS {
            return Err(PollFailure::Transient(format!(
                "FreePi sign-in is temporarily unavailable (HTTP {status})."
            )));
        }
        return Err(PollFailure::Terminal(error_text(status, &body)));
    }

    let body = json_body(response).await;
    if let Some(token) = body
        .get("token")
        .and_then(serde_json::Value::as_str)
        .filter(|v| !v.is_empty())
    {
        return Ok(TokenPoll::Token(token.to_string()));
    }
    if body.get("status").and_then(serde_json::Value::as_str) == Some("pending") {
        return Ok(TokenPoll::Pending {
            retry_after: body.get("retry_after").and_then(serde_json::Value::as_u64),
        });
    }
    if body.get("code").and_then(serde_json::Value::as_str) == Some("consent_required") {
        return Err(PollFailure::Terminal(
            "FreePi did not record consent before polling.".to_string(),
        ));
    }
    Err(PollFailure::Terminal(
        "FreePi returned an unexpected sign-in reply. Try signing in again.".to_string(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_credentials_path_uses_home() {
        let path = config::free_pi_credentials_path();
        assert!(path.ends_with("credentials.json"));
    }

    #[test]
    fn cli_credentials_must_match_the_upstream_issuer() {
        let raw = r#"{"token":"jwt","issuer":"https://api.freepi.ai"}"#;
        assert_eq!(
            token_from_credentials(raw, "https://api.freepi.ai").as_deref(),
            Some("jwt")
        );
        assert_eq!(
            token_from_credentials(raw, "https://api.freepi.ai/").as_deref(),
            Some("jwt")
        );
        assert_eq!(token_from_credentials(raw, "https://mirror.test"), None);
        // No issuer and no JWT iss claim = the default production credential.
        // It must not be sent to another origin.
        assert_eq!(
            token_from_credentials(r#"{"token":"jwt"}"#, "https://mirror.test"),
            None
        );
        assert_eq!(
            token_from_credentials(r#"{"token":"jwt"}"#, "https://api.freepi.ai").as_deref(),
            Some("jwt")
        );
    }

    fn fake_jwt_with_claims(claims: serde_json::Value) -> String {
        use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
        let header = URL_SAFE_NO_PAD.encode(r#"{"alg":"none"}"#);
        let payload = URL_SAFE_NO_PAD.encode(claims.to_string());
        format!("{header}.{payload}.unstamped")
    }

    fn fake_jwt(issuer: &str) -> String {
        fake_jwt_with_claims(serde_json::json!({ "iss": issuer }))
    }

    #[test]
    fn signed_out_config_ignores_ambient_sign_in_sources() {
        let config = AppConfig {
            signed_out: true,
            ..Default::default()
        };
        // FREEPI_TOKEN / CLI files are ignored by contract after in-app logout.
        assert!(resolve_token(&config).is_none());
    }

    #[test]
    fn guest_claim_is_detected_in_jwt_payload() {
        let token = fake_jwt_with_claims(
            serde_json::json!({ "iss": "https://api.freepi.ai", "guest": true }),
        );
        assert!(token_is_guest(&token));
        let signed_in = fake_jwt("https://api.freepi.ai");
        assert!(!token_is_guest(&signed_in));
    }

    #[test]
    fn app_token_is_bound_to_its_issuer_origin() {
        let mut config = AppConfig {
            base_url: "https://api.freepi.ai".into(),
            token: "jwt".into(),
            token_issuer: Some("https://api.freepi.ai".into()),
            ..Default::default()
        };
        assert!(app_token_is_for_origin(&config));
        config.base_url = "https://mirror.test".into();
        assert!(!app_token_is_for_origin(&config));
    }

    #[test]
    fn legacy_cli_token_uses_its_jwt_issuer() {
        let token = fake_jwt("https://mirror.test");
        let raw = format!("{{\"token\":\"{token}\"}}");
        assert_eq!(
            token_from_credentials(&raw, "https://mirror.test").as_deref(),
            Some(token.as_str())
        );
        assert_eq!(token_from_credentials(&raw, "https://api.freepi.ai"), None);
    }

    #[test]
    fn token_source_labels_are_stable() {
        assert_eq!(TokenSource::App.label(), "App sign-in");
        assert_eq!(TokenSource::None.label(), "Not signed in");
    }

    #[test]
    fn safe_browser_url_accepts_http_and_rejects_unsafe_schemes() {
        assert_eq!(
            safe_browser_url("https://freepi.ai/connect#t=abc\n").as_deref(),
            Some("https://freepi.ai/connect#t=abc")
        );
        assert_eq!(
            safe_browser_url("http://127.0.0.1:8080/connect").as_deref(),
            Some("http://127.0.0.1:8080/connect")
        );
        assert_eq!(safe_browser_url("javascript:alert(1)"), None);
        assert_eq!(safe_browser_url("file:///etc/passwd"), None);
        assert_eq!(safe_browser_url("https://freepi.ai/a b"), None);
        assert_eq!(safe_browser_url(""), None);
    }
}
