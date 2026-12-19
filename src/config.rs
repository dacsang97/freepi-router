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

pub const DEFAULT_FAILOVER_COOLDOWN_SECS: u64 = 60;
pub const MAX_FAILOVER_COOLDOWN_SECS: u64 = 3600;
/// Rest after a 429 that every account answered and that carried no
/// `Retry-After`. That pattern also fits a request FreePi refuses for its own
/// sake, so the accounts are only probed again shortly, not benched.
pub const PROBE_COOLDOWN_SECS: u64 = 5;
/// How long an extra account that FreePi answered with 401 stays out of the pool.
pub const REJECTED_COOLDOWN_SECS: u64 = 3600;

/// An extra FreePi account kept next to the primary sign-in. Its token is only
/// ever sent to the configured FreePi server.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AccountConfig {
    /// Stable handle used by `listeners[].account`. Generated when empty.
    pub id: String,
    pub label: String,
    pub token: String,
    pub enabled: bool,
}

impl Default for AccountConfig {
    fn default() -> Self {
        Self {
            id: String::new(),
            label: String::new(),
            token: String::new(),
            enabled: true,
        }
    }
}

/// An additional local port served next to `port`.
///
/// `account: null` shares the pool and fails over between accounts. An account
/// id (or `"primary"`) pins the port to that one account with no failover.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ListenerConfig {
    pub port: u16,
    pub account: Option<String>,
}

fn default_true() -> bool {
    true
}

fn default_failover_statuses() -> Vec<u16> {
    vec![401, 429]
}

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
    /// Extra accounts that join the primary sign-in in the failover pool.
    pub accounts: Vec<AccountConfig>,
    /// Extra local ports. The main `port` always serves the whole pool.
    pub listeners: Vec<ListenerConfig>,
    /// Move to the next account when FreePi answers a failover status. With
    /// one account there is nothing to move to, so this only matters once
    /// accounts are added (adding one turns it back on).
    #[serde(default = "default_true")]
    pub auto_switch: bool,
    /// Turn the app/env/CLI sign-in off without signing out.
    #[serde(default = "default_true")]
    pub primary_enabled: bool,
    /// Account the pool tries first whenever it is not resting. `None` keeps
    /// the one that last worked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preferred_account: Option<String>,
    /// Upstream statuses that make the pool switch to the next account.
    #[serde(default = "default_failover_statuses")]
    pub failover_statuses: Vec<u16>,
    /// Cooldown for a 429 without a usable `Retry-After`.
    pub failover_cooldown_secs: u64,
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
            accounts: Vec::new(),
            listeners: Vec::new(),
            auto_switch: true,
            primary_enabled: true,
            preferred_account: None,
            failover_statuses: default_failover_statuses(),
            failover_cooldown_secs: DEFAULT_FAILOVER_COOLDOWN_SECS,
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
        self.normalize_pool();
    }

    fn normalize_pool(&mut self) {
        let mut seen = std::collections::HashSet::new();
        seen.insert(PRIMARY_ACCOUNT_ID.to_string());
        let mut tokens = std::collections::HashSet::new();
        self.accounts.retain_mut(|account| {
            account.token = account.token.trim().to_string();
            account.label = account.label.trim().to_string();
            account.id = account.id.trim().to_string();
            if account.token.is_empty() || !tokens.insert(account.token.clone()) {
                return false;
            }
            let url_safe = account
                .id
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_');
            if account.id.is_empty() || !url_safe || !seen.insert(account.id.clone()) {
                loop {
                    let id = format!("acc-{}", &Uuid::new_v4().simple().to_string()[..8]);
                    if seen.insert(id.clone()) {
                        account.id = id;
                        break;
                    }
                }
            }
            if account.label.is_empty() {
                account.label = account.id.clone();
            }
            true
        });

        if let Some(id) = &self.preferred_account
            && !seen.contains(id.as_str())
        {
            self.preferred_account = None;
        }

        let mut ports = std::collections::HashSet::new();
        ports.insert(self.port);
        self.listeners.retain_mut(|listener| {
            listener.account = listener
                .account
                .take()
                .map(|id| id.trim().to_string())
                .filter(|id| !id.is_empty());
            listener.port >= 1024 && ports.insert(listener.port)
        });

        self.failover_statuses
            .retain(|status| (400..600).contains(status));
        self.failover_statuses.sort_unstable();
        self.failover_statuses.dedup();
        self.failover_cooldown_secs = self
            .failover_cooldown_secs
            .clamp(1, MAX_FAILOVER_COOLDOWN_SECS);
    }
}

/// Id of the sign-in resolved by `auth::resolve_token` (app, env or CLI).
pub const PRIMARY_ACCOUNT_ID: &str = "primary";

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

    #[test]
    fn pool_settings_are_normalized() {
        let mut config = AppConfig {
            port: 8787,
            accounts: vec![
                AccountConfig {
                    id: "a".into(),
                    token: " tok-a ".into(),
                    ..Default::default()
                },
                // Duplicate token, empty token and a clashing id are repaired or dropped.
                AccountConfig {
                    id: "b".into(),
                    token: "tok-a".into(),
                    ..Default::default()
                },
                AccountConfig {
                    id: "c".into(),
                    token: "".into(),
                    ..Default::default()
                },
                AccountConfig {
                    id: "a".into(),
                    token: "tok-d".into(),
                    ..Default::default()
                },
                AccountConfig {
                    id: PRIMARY_ACCOUNT_ID.into(),
                    token: "tok-e".into(),
                    ..Default::default()
                },
            ],
            listeners: vec![
                ListenerConfig {
                    port: 8787,
                    account: None,
                },
                ListenerConfig {
                    port: 80,
                    account: None,
                },
                ListenerConfig {
                    port: 9000,
                    account: Some("  a ".into()),
                },
                ListenerConfig {
                    port: 9000,
                    account: None,
                },
                ListenerConfig {
                    port: 9001,
                    account: Some("".into()),
                },
            ],
            failover_statuses: vec![429, 200, 401, 429, 700],
            failover_cooldown_secs: 0,
            ..Default::default()
        };
        config.normalize();
        assert_eq!(config.accounts.len(), 3);
        assert_eq!(config.accounts[0].token, "tok-a");
        let ids: std::collections::HashSet<_> =
            config.accounts.iter().map(|a| a.id.clone()).collect();
        assert_eq!(ids.len(), 3);
        assert!(
            !ids.contains(PRIMARY_ACCOUNT_ID)
                || config
                    .accounts
                    .iter()
                    .filter(|a| a.id == PRIMARY_ACCOUNT_ID)
                    .count()
                    == 0
        );
        assert!(config.accounts.iter().all(|a| !a.label.is_empty()));
        assert_eq!(config.listeners.len(), 2);
        assert_eq!(config.listeners[0].account.as_deref(), Some("a"));
        assert_eq!(config.listeners[1].account, None);
        assert_eq!(config.failover_statuses, vec![401, 429]);
        assert_eq!(config.failover_cooldown_secs, 1);
    }

    #[test]
    fn auto_switch_is_on_unless_turned_off() {
        let config: AppConfig = serde_json::from_str(r#"{}"#).unwrap();
        assert!(config.auto_switch);
        let config: AppConfig = serde_json::from_str(r#"{"auto_switch": false}"#).unwrap();
        assert!(!config.auto_switch);
    }

    #[test]
    fn old_configs_without_pool_fields_still_load() {
        let config: AppConfig = serde_json::from_str(r#"{"port": 9000}"#).unwrap();
        assert!(config.accounts.is_empty());
        assert!(config.listeners.is_empty());
        assert_eq!(config.failover_statuses, vec![401, 429]);
        assert_eq!(
            config.failover_cooldown_secs,
            DEFAULT_FAILOVER_COOLDOWN_SECS
        );
    }

    #[test]
    fn account_ids_are_safe_in_urls() {
        let mut config = AppConfig {
            accounts: vec![
                AccountConfig {
                    id: "my work/acc".into(),
                    token: "a".into(),
                    ..Default::default()
                },
                AccountConfig {
                    id: "ok-1_x".into(),
                    token: "b".into(),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        config.normalize();
        assert_eq!(config.accounts[1].id, "ok-1_x");
        assert!(
            config.accounts[0]
                .id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-')
        );
        assert_ne!(config.accounts[0].id, "my work/acc");
    }
}
