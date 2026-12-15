//! On-disk configuration and the small amount of path policy the app needs.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::{
    env, fs,
    io::Write,
    path::{Path, PathBuf},
};
use uuid::Uuid;

pub const DEFAULT_BASE_URL: &str = "https://api.freepi.ai";
pub const DEFAULT_PORT: u16 = 8787;
pub const DEFAULT_AD_REFRESH_SECS: u64 = 600;
pub const MIN_AD_REFRESH_SECS: u64 = 30;
pub const APP_VERSION: &str = env!("CARGO_PKG_VERSION");
/// Bumped only when the FreePi consent text changes. Keep in sync with free-pi-cli.
pub const CONSENT_VERSION: &str = "4";

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AppConfig {
    pub port: u16,
    pub api_key: String,
    pub auto_ad: bool,
    pub ad_refresh_secs: u64,
    pub base_url: String,
    /// Only the JWT created by this app's own sign-in. An imported `FREEPI_TOKEN`
    /// or FreePi CLI credential is never copied here.
    pub token: String,
    /// Origin of the server that minted `token`, e.g. `https://api.freepi.ai`.
    /// Kept so changing `base_url` cannot leak the app JWT to another server.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_issuer: Option<String>,
    /// Set by the in-app "Sign out of FreePi" action. While true, ambient
    /// credentials (`FREEPI_TOKEN`, FreePi CLI credentials.json) are ignored so
    /// logout from this app is complete. A new app sign-in clears it.
    pub signed_out: bool,
    /// When true, the router checks `/me` after completions and pauses forwarding
    /// if the active account's credits decrease.
    pub pause_on_credit_drop: bool,
    /// Optional Discord incoming webhook URL used to alert when credits drop.
    pub discord_webhook_url: String,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            port: DEFAULT_PORT,
            api_key: generate_api_key(),
            auto_ad: true,
            ad_refresh_secs: DEFAULT_AD_REFRESH_SECS,
            base_url: DEFAULT_BASE_URL.to_string(),
            token: String::new(),
            token_issuer: None,
            signed_out: false,
            pause_on_credit_drop: false,
            discord_webhook_url: String::new(),
        }
    }
}

impl AppConfig {
    /// Clamp values that must never be zero or dangerously small.
    pub fn normalize(&mut self) {
        if self.port == 0 {
            self.port = DEFAULT_PORT;
        }
        if self.ad_refresh_secs < MIN_AD_REFRESH_SECS {
            self.ad_refresh_secs = MIN_AD_REFRESH_SECS;
        }
        self.base_url = self.base_url.trim().trim_end_matches('/').to_string();
        if self.base_url.is_empty() {
            self.base_url = DEFAULT_BASE_URL.to_string();
        }
        if self.api_key.trim().is_empty() {
            self.api_key = generate_api_key();
        } else {
            self.api_key = self.api_key.trim().to_string();
        }
        if self.token.trim().is_empty()
            || self
                .token_issuer
                .as_deref()
                .is_some_and(|issuer| issuer.trim().is_empty())
        {
            self.token_issuer = None;
        }
        // A token in the config is an app sign-in again (for example after a
        // manual edit or an interrupted logout); it must not stay suppressed.
        if !self.token.trim().is_empty() {
            self.signed_out = false;
        }
        self.discord_webhook_url = self.discord_webhook_url.trim().to_string();
    }
}

/// Validates a Discord incoming webhook URL. Empty clears the saved webhook.
pub fn validate_discord_webhook(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(String::new());
    }
    let parsed = reqwest::Url::parse(trimmed).map_err(|_| {
        "Enter a valid Discord webhook URL (https://discord.com/api/webhooks/...).".to_string()
    })?;
    let host = parsed
        .host_str()
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    if cfg!(test) && parsed.scheme() == "http" && (host == "127.0.0.1" || host == "localhost") {
        return Ok(trimmed.to_string());
    }
    let allowed_host = matches!(
        host.as_str(),
        "discord.com" | "discordapp.com" | "ptb.discord.com" | "canary.discord.com"
    );
    let path = parsed.path();
    let has_webhook_path = path
        .strip_prefix("/api/webhooks/")
        .is_some_and(|rest| !rest.trim_matches('/').is_empty());
    if parsed.scheme() == "https" && allowed_host && has_webhook_path {
        Ok(trimmed.to_string())
    } else {
        Err("Enter a valid Discord webhook URL (https://discord.com/api/webhooks/...).".to_string())
    }
}

pub fn generate_api_key() -> String {
    format!("fr-{}", Uuid::new_v4().simple())
}

pub fn app_dir() -> PathBuf {
    if let Some(dir) = env::var_os("FREEPI_ROUTER_DIR").filter(|v| !v.is_empty()) {
        return PathBuf::from(dir);
    }
    home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".freepi-router")
}

pub fn config_path() -> PathBuf {
    app_dir().join("config.json")
}

pub fn home_dir() -> Option<PathBuf> {
    env::var_os("HOME")
        .or_else(|| env::var_os("USERPROFILE"))
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

/// Credentials written by `free-pi-cli` / `FREEPI_CREDENTIALS`.
pub fn free_pi_credentials_path() -> PathBuf {
    if let Some(path) = env::var_os("FREEPI_CREDENTIALS").filter(|v| !v.is_empty()) {
        return PathBuf::from(path);
    }
    home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".free-pi")
        .join("agent")
        .join("credentials.json")
}

/// Load the config, creating it (with a generated local API key) on first run.
///
/// The second return value is a warning to show in the activity log. A missing
/// or empty file is not a warning; an unreadable/corrupt file is.
pub fn load_or_create() -> Result<(AppConfig, PathBuf, Option<String>)> {
    let path = config_path();
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("could not create {}", parent.display()))?;
    }

    let (config, mut warning) = if path.exists() {
        tighten_permissions(&path)?;
        let raw = fs::read_to_string(&path)
            .with_context(|| format!("could not read {}", path.display()))?;
        let before: AppConfig = serde_json::from_str(&raw)
            .with_context(|| format!("{} is not valid JSON config", path.display()))?;
        let had_key = !before.api_key.trim().is_empty();
        let mut parsed = before.clone();
        parsed.normalize();
        let warning = if !had_key {
            Some("Generated a local router API key.".to_string())
        } else {
            None
        };
        if parsed == before {
            (parsed, warning)
        } else {
            save(&path, &parsed)?;
            (parsed, warning)
        }
    } else {
        let config = AppConfig::default();
        save(&path, &config)?;
        (config, None)
    };

    // Config::default() already generates a key; this only catches exotic cases.
    if config.api_key.trim().is_empty() {
        warning = Some("Generated a local router API key.".to_string());
        let mut fixed = config;
        fixed.api_key = generate_api_key();
        save(&path, &fixed)?;
        return Ok((fixed, path, warning));
    }

    Ok((config, path, warning))
}

/// Make an older pre-existing config owner-only, even when its contents did
/// not need normalizing. This protects a JWT written by an older build or by
/// hand with an unexpectedly permissive mode.
fn tighten_permissions(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let metadata =
            fs::metadata(path).with_context(|| format!("could not stat {}", path.display()))?;
        let mut permissions = metadata.permissions();
        if permissions.mode() & 0o777 != 0o600 {
            permissions.set_mode(0o600);
            fs::set_permissions(path, permissions)
                .with_context(|| format!("could not secure {}", path.display()))?;
        }
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

pub fn save(path: &Path, config: &AppConfig) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let json = serde_json::to_vec_pretty(config)?;
    let tmp = path.with_extension("json.tmp");
    write_private(&tmp, &json)?;
    fs::rename(&tmp, path)?;
    Ok(())
}

pub(crate) fn write_private(path: &Path, bytes: &[u8]) -> Result<()> {
    let mut options = fs::OpenOptions::new();
    options.create(true).truncate(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options
        .open(path)
        .with_context(|| format!("could not write {}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = file.set_permissions(fs::Permissions::from_mode(0o600));
    }
    file.write_all(bytes)?;
    file.sync_all().ok();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clamps_refresh_interval_and_port() {
        let mut config = AppConfig {
            port: 0,
            api_key: "  key  ".into(),
            auto_ad: true,
            ad_refresh_secs: 1,
            base_url: "https://example.test///".into(),
            token: String::new(),
            token_issuer: None,
            signed_out: false,
            ..Default::default()
        };
        config.normalize();
        assert_eq!(config.port, DEFAULT_PORT);
        assert_eq!(config.ad_refresh_secs, MIN_AD_REFRESH_SECS);
        assert_eq!(config.base_url, "https://example.test");
        assert_eq!(config.api_key, "key");
    }

    #[test]
    fn generates_a_non_empty_key() {
        let config = AppConfig::default();
        assert!(config.api_key.starts_with("fr-"));
        assert!(config.api_key.len() > 20);
    }

    #[cfg(unix)]
    #[test]
    fn existing_config_is_tightened_to_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        fs::write(&path, b"{}").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o644
        );
        tighten_permissions(&path).unwrap();
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    #[test]
    fn config_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let config = AppConfig {
            token: "jwt".into(),
            ..Default::default()
        };
        save(&path, &config).unwrap();
        let raw = fs::read_to_string(&path).unwrap();
        let parsed: AppConfig = serde_json::from_str(&raw).unwrap();
        assert_eq!(parsed.token, "jwt");
        assert_eq!(parsed.port, DEFAULT_PORT);
        assert_eq!(parsed.api_key, config.api_key);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
    }

    #[test]
    fn discord_webhook_validation_restricts_hosts_and_paths() {
        assert_eq!(validate_discord_webhook("").unwrap(), "");
        assert_eq!(
            validate_discord_webhook("  https://discord.com/api/webhooks/123/abc  ").unwrap(),
            "https://discord.com/api/webhooks/123/abc"
        );
        assert!(validate_discord_webhook("https://ptb.discord.com/api/webhooks/1/a").is_ok());
        assert!(validate_discord_webhook("https://evil.example/api/webhooks/1/a").is_err());
        assert!(validate_discord_webhook("http://discord.com/api/webhooks/1/a").is_err());
        assert!(validate_discord_webhook("https://discord.com/channels/1").is_err());
    }
}
