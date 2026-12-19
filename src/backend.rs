//! Runtime services shared by the GPUI window and the local HTTP router.
//!
//! GPUI's executor is not Tokio, so all networking, the HTTP server, ad
//! refresh timers and sign-in polling live on one dedicated Tokio thread. The
//! window only sends commands and re-reads a cheap snapshot.

use crate::{
    ads::{self, AdNext},
    auth::{self, ConnectStartError, PollFailure, ResolvedToken, TokenPoll, TokenSource},
    config::{self, APP_VERSION, AppConfig, PRIMARY_ACCOUNT_ID},
    pool::{AccountCtx, AccountHealth, AccountStatus, CooldownKind, ListenerStatus, Pool, Scope},
    proxy,
};
use async_channel::{Receiver, Sender};
use chrono::{DateTime, Local};
use serde_json::Value;
use std::{
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex as StdMutex, RwLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::{
    net::TcpListener,
    sync::{Mutex as AsyncMutex, Notify, watch},
};

pub const FALLBACK_CLIENT_VERSION: &str = "0.6.28";
pub const AD_REFRESH_PRESETS: &[u64] = &[60, 300, 600, 1800, 3600];
const DUPLICATE_ACCOUNT: &str = "That account is already in the pool; skipped.";
const META_TTL: Duration = Duration::from_secs(60);
const META_REFRESH_SECS: u64 = 300;
const ME_REFRESH_SECS: u64 = 60;
/// Like freepi-bridge, do not fetch/report a fresh ad for every 403 in a burst.
/// A successful impression is reused for request-triggered recovery for this long.
const REQUEST_AD_REUSE: Duration = Duration::from_secs(10);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LogLevel {
    Info,
    Ad,
    Warn,
    Error,
}

impl LogLevel {
    pub fn label(self) -> &'static str {
        match self {
            Self::Info => "info",
            Self::Ad => "ad",
            Self::Warn => "warn",
            Self::Error => "error",
        }
    }
}

#[derive(Clone, Debug)]
pub struct LogEntry {
    pub time: String,
    pub level: LogLevel,
    pub message: String,
}

#[derive(Clone, Debug, Default)]
pub struct ModelInfo {
    pub id: String,
    pub name: String,
    pub access: Option<String>,
    pub free: bool,
    pub unavailable: bool,
    pub tier: Option<String>,
}

impl ModelInfo {
    /// Sort key for lists: unlimited, free (daily), premium, other, unavailable.
    pub fn access_rank(&self) -> u8 {
        if self.unavailable {
            return 4;
        }
        match self.access.as_deref() {
            Some("free_unlimited") => 0,
            Some("free") => 1,
            Some("premium_only") => 2,
            _ if self.free || self.tier.as_deref() == Some("regular") => 1,
            _ if self.tier.as_deref() == Some("premium") => 2,
            _ => 3,
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct AccountInfo {
    pub handle: String,
    pub tier: String,
    pub guest: bool,
    pub remaining_usd: f64,
    pub cap_usd: f64,
    pub credit_usd: f64,
    pub remaining_credits: Option<u64>,
    pub allowance_credits: Option<u64>,
    pub notice: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LoginMethod {
    WebConnect,
    GitHubDevice,
}

#[derive(Clone, Debug)]
pub struct LoginState {
    pub method: LoginMethod,
    pub user_code: String,
    pub browser_url: String,
    pub expires_in: Option<u64>,
    pub waiting: bool,
    pub error: Option<String>,
}

impl LoginState {
    pub fn starting(method: LoginMethod) -> Self {
        Self {
            method,
            user_code: String::new(),
            browser_url: String::new(),
            expires_in: None,
            waiting: true,
            error: None,
        }
    }

    pub fn failed(method: LoginMethod, error: impl Into<String>) -> Self {
        Self {
            method,
            user_code: String::new(),
            browser_url: String::new(),
            expires_in: None,
            waiting: false,
            error: Some(error.into()),
        }
    }
}

#[derive(Clone, Debug)]
pub enum ServerStatus {
    Starting,
    Running(u16),
    Error(String),
}

#[derive(Clone, Debug, Default)]
pub struct AdState {
    pub current: Option<AdNext>,
    pub icon: Option<Arc<gpui::Image>>,
    pub last_updated: Option<DateTime<Local>>,
    pub last_impression: Option<DateTime<Local>>,
    pub last_error: Option<String>,
    pub last_impression_error: Option<String>,
    pub refreshing: bool,
    pub refresh_count: u64,
    pub impression_count: u64,
    pub last_trigger: Option<String>,
}

/// The sponsor of one account. Every account shows its own ad.
#[derive(Clone, Debug, Default)]
pub struct AccountAd {
    pub id: String,
    pub label: String,
    pub ad: AdState,
}

#[derive(Clone, Debug, Default)]
pub struct ProxyStats {
    pub total: u64,
    pub openai: u64,
    pub anthropic: u64,
    pub errors: u64,
    pub ad_refreshes: u64,
}

#[derive(Clone, Debug)]
pub struct CreditPauseState {
    pub reason: String,
}

#[derive(Clone, Debug)]
struct CreditBaseline {
    account: String,
    remaining_credits: Option<u64>,
    remaining_usd: f64,
    credit_usd: f64,
}

#[derive(Clone, Debug)]
pub struct Snapshot {
    pub version: String,
    pub port: u16,
    pub api_key: String,
    pub auto_ad: bool,
    pub ad_refresh_secs: u64,
    pub base_url: String,
    pub config_path: String,
    pub token_source: TokenSource,
    pub signed_out: bool,
    pub pause_on_credit_drop: bool,
    pub discord_webhook_url: String,
    pub credit_pause: Option<CreditPauseState>,
    pub account: Option<AccountInfo>,
    pub account_error: Option<String>,
    pub login: Option<LoginState>,
    pub models: Vec<ModelInfo>,
    pub models_error: Option<String>,
    pub ad: AdState,
    pub server: ServerStatus,
    pub stats: ProxyStats,
    pub accounts: Vec<AccountStatus>,
    pub listeners: Vec<ListenerStatus>,
    pub ads: Vec<AccountAd>,
    /// Last result of adding an account (for example "already in the pool").
    pub pool_notice: Option<String>,
    /// Account the pool tries first.
    /// Set once an account was chosen with Make primary; `None` keeps the
    /// account that last worked (switching less is gentler on the accounts).
    pub preferred_account: Option<String>,
    pub auto_switch: bool,
    /// Account details (credits, plan) by account id.
    pub infos: Vec<(String, AccountInfo)>,
    pub logs: Vec<LogEntry>,
}

impl Snapshot {
    fn initial(config: &AppConfig, config_path: &Path) -> Self {
        let source =
            auth::resolve_token(config).map_or(TokenSource::None, |resolved| resolved.source);
        Self {
            version: APP_VERSION.to_string(),
            port: config.port,
            api_key: config.api_key.clone(),
            auto_ad: config.auto_ad,
            ad_refresh_secs: config.ad_refresh_secs,
            base_url: config.base_url.clone(),
            config_path: config_path.display().to_string(),
            token_source: source,
            signed_out: config.signed_out,
            pause_on_credit_drop: config.pause_on_credit_drop,
            discord_webhook_url: config.discord_webhook_url.clone(),
            credit_pause: None,
            account: None,
            account_error: None,
            login: None,
            models: Vec::new(),
            models_error: None,
            ad: AdState::default(),
            server: ServerStatus::Starting,
            stats: ProxyStats::default(),
            accounts: Vec::new(),
            listeners: Vec::new(),
            ads: Vec::new(),
            pool_notice: None,
            preferred_account: None,
            auto_switch: config.auto_switch,
            infos: Vec::new(),
            logs: Vec::new(),
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub enum RequestKind {
    OpenAi,
    Anthropic,
}

#[derive(Clone, Debug)]
pub enum Command {
    RefreshAd,
    AddAccount {
        label: String,
        token: String,
    },
    RemoveAccount(String),
    ToggleAccount(String),
    ToggleAutoSwitch,
    /// The pool tries this account first whenever it is not resting.
    MakePrimary(String),
    /// Switch the pool to this account now. It stays on it until it fails.
    UseAccount(String),
    RefreshAccount,
    RefreshModels,
    BeginLogin,
    BeginDeviceLogin,
    /// Browser sign-in that adds the signed-in account to the pool instead of
    /// replacing the primary sign-in.
    BeginAddAccountLogin,
    CancelLogin,
    SignOut,
    ToggleAutoAd,
    CycleAdRefresh,
    RegenerateApiKey,
    SetPort(u16),
    SetBaseUrl(String),
    TogglePauseOnCreditDrop,
    SetDiscordWebhook(String),
    TestDiscordWebhook,
    ResumeCreditGuard,
    SetVisible(bool),
}

pub struct Backend {
    commands: Sender<Command>,
    events: StdMutex<Option<Receiver<()>>>,
    snapshot: Arc<RwLock<Snapshot>>,
}

impl Backend {
    pub fn start() -> Self {
        let (config, config_path, warning) = match config::load_or_create() {
            Ok((config, path, warning)) => (config, path, warning),
            Err(error) => {
                let path = config::config_path();
                (
                    AppConfig::default(),
                    path,
                    Some(format!(
                        "Could not load the saved config ({error}); using defaults for this run. Changes will overwrite it."
                    )),
                )
            }
        };
        let snapshot = Arc::new(RwLock::new(Snapshot::initial(&config, &config_path)));
        let (commands, command_rx) = async_channel::unbounded::<Command>();
        let (notify, event_rx) = async_channel::bounded::<()>(8);
        let runtime_snapshot = snapshot.clone();

        let spawned = std::thread::Builder::new()
            .name("freepi-router-backend".to_string())
            .spawn(move || {
                let tokio = tokio::runtime::Builder::new_multi_thread()
                    .enable_all()
                    .worker_threads(2)
                    .thread_name("freepi-router-io")
                    .build()
                    .expect("build Tokio runtime");
                tokio.block_on(async move {
                    let runtime = Arc::new(Runtime::new(
                        config,
                        config_path,
                        runtime_snapshot,
                        notify,
                    ));
                    if let Some(warning) = warning {
                        runtime.log(LogLevel::Warn, warning);
                    }
                    runtime.log(
                        LogLevel::Info,
                        format!("Freepi Router {} starting.", APP_VERSION),
                    );
                    let source = runtime
                        .token()
                        .map(|resolved| resolved.source)
                        .unwrap_or(TokenSource::None);
                    match source {
                        TokenSource::None if runtime.config_snapshot().signed_out => runtime.log(
                            LogLevel::Info,
                            "Signed out of FreePi in this app. Sign in from Account to continue.",
                        ),
                        TokenSource::None => runtime.log(
                            LogLevel::Warn,
                            "No FreePi account signed in. Sign in from Account or set FREEPI_TOKEN.",
                        ),
                        source => runtime.log(
                            LogLevel::Info,
                            format!("FreePi account: {}.", source.label()),
                        ),
                    }

                    if let Some(port_rx) = runtime.take_port_rx() {
                        tokio::spawn(server_supervisor(runtime.clone(), port_rx));
                    }
                    runtime.sync_pool_state();
                    tokio::spawn(listener_supervisor(runtime.clone()));
                    tokio::spawn(tick_loop(runtime.clone()));
                    tokio::spawn({
                        let runtime = runtime.clone();
                        async move { runtime.initial_refresh().await }
                    });

                    while let Ok(command) = command_rx.recv().await {
                        runtime.handle_command(command);
                    }
                });
            });
        if let Err(error) = spawned {
            eprintln!("freepi-router: could not start the backend thread: {error}");
        }

        Self {
            commands,
            events: StdMutex::new(Some(event_rx)),
            snapshot,
        }
    }

    pub fn snapshot(&self) -> Snapshot {
        self.snapshot.read().unwrap().clone()
    }

    pub fn subscribe(&self) -> Option<Receiver<()>> {
        self.events.lock().unwrap().take()
    }

    pub fn send(&self, command: Command) {
        let _ = self.commands.try_send(command);
    }
}

// ---------------------------------------------------------------------------
// Runtime
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct Meta {
    fetched: Instant,
    version: String,
    default_model: Option<String>,
    models: Vec<ModelInfo>,
    models_json: Vec<Value>,
}

impl Meta {
    fn fallback() -> Self {
        Self {
            fetched: Instant::now(),
            version: FALLBACK_CLIENT_VERSION.to_string(),
            default_model: None,
            models: Vec::new(),
            models_json: Vec::new(),
        }
    }
}

pub struct Runtime {
    http: reqwest::Client,
    /// A no-redirect client for Gravity's pixel and the revocation call, so a
    /// 3xx response cannot forward a request/token to another host.
    no_redirect_http: reqwest::Client,
    config: RwLock<AppConfig>,
    config_path: PathBuf,
    snapshot: Arc<RwLock<Snapshot>>,
    notify: Sender<()>,
    session_id: StdMutex<String>,
    session_account: StdMutex<Option<String>>,
    meta: AsyncMutex<Option<Meta>>,
    meta_refresh_lock: AsyncMutex<()>,
    me_lock: AsyncMutex<()>,
    ad_lock: AsyncMutex<()>,
    last_ad_attempt: StdMutex<Option<Instant>>,
    last_impression: StdMutex<Option<(String, Instant)>>,
    last_me_attempt: StdMutex<Option<Instant>>,
    last_meta_attempt: StdMutex<Option<Instant>>,
    ad_wakeup: Notify,
    /// Supervisor receives a new value when the user applies a port change.
    port_tx: watch::Sender<u16>,
    port_rx: StdMutex<Option<watch::Receiver<u16>>>,
    visible: AtomicBool,
    login_generation: AtomicU64,
    login_active: AtomicBool,
    /// Serializes "commit a polled token" against cancel/sign-out.
    login_commit: StdMutex<()>,
    login_adds_account: AtomicBool,
    turn_id: StdMutex<String>,
    rendered_ad_token: StdMutex<Option<String>>,
    credit_baseline: StdMutex<Option<CreditBaseline>>,
    credit_pause: StdMutex<Option<CreditPauseState>>,
    last_completion: StdMutex<Option<String>>,
    credit_check_queued: AtomicBool,
    credit_check_running: AtomicBool,
    pool: Pool,
    pool_cooling: AtomicBool,
    /// Modification time of the config file as last written or read by us.
    config_stamp: StdMutex<Option<SystemTime>>,
    listeners_changed: Notify,
    listener_errors: StdMutex<std::collections::HashMap<u16, String>>,
    suppress_browser_open: bool,
    #[cfg(test)]
    opened_urls: StdMutex<Vec<String>>,
}

impl Runtime {
    fn new(
        config: AppConfig,
        config_path: PathBuf,
        snapshot: Arc<RwLock<Snapshot>>,
        notify: Sender<()>,
    ) -> Self {
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(15))
            // Drop idle connections before the server does, so a request never
            // lands on a connection that was closed under it.
            .pool_idle_timeout(Duration::from_secs(20))
            .user_agent(format!("freepi-router/{}", APP_VERSION))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        let no_redirect_http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        let config_path_for_stamp = config_path.clone();
        let initial_port = config.port;
        let initial_account =
            auth::resolve_token(&config).map(|resolved| auth::account_identity(&resolved.token));
        let (port_tx, port_rx) = watch::channel(initial_port);
        Self {
            http,
            no_redirect_http,
            config: RwLock::new(config),
            config_path,
            snapshot,
            notify,
            session_id: StdMutex::new(format!("fpr-{}", uuid::Uuid::new_v4())),
            session_account: StdMutex::new(initial_account),
            meta: AsyncMutex::new(None),
            meta_refresh_lock: AsyncMutex::new(()),
            me_lock: AsyncMutex::new(()),
            ad_lock: AsyncMutex::new(()),
            last_ad_attempt: StdMutex::new(None),
            last_impression: StdMutex::new(None),
            last_me_attempt: StdMutex::new(None),
            last_meta_attempt: StdMutex::new(None),
            ad_wakeup: Notify::new(),
            port_tx,
            port_rx: StdMutex::new(Some(port_rx)),
            // Stay false until the GPUI window has actually been created. The
            // window sends SetVisible(true) as soon as it opens.
            visible: AtomicBool::new(false),
            login_generation: AtomicU64::new(0),
            login_active: AtomicBool::new(false),
            login_commit: StdMutex::new(()),
            login_adds_account: AtomicBool::new(false),
            turn_id: StdMutex::new(uuid::Uuid::new_v4().to_string()),
            rendered_ad_token: StdMutex::new(None),
            credit_baseline: StdMutex::new(None),
            credit_pause: StdMutex::new(None),
            last_completion: StdMutex::new(None),
            credit_check_queued: AtomicBool::new(false),
            credit_check_running: AtomicBool::new(false),
            pool: Pool::default(),
            pool_cooling: AtomicBool::new(false),
            config_stamp: StdMutex::new(file_stamp(&config_path_for_stamp)),
            listeners_changed: Notify::new(),
            listener_errors: StdMutex::new(std::collections::HashMap::new()),
            suppress_browser_open: cfg!(test),
            #[cfg(test)]
            opened_urls: StdMutex::new(Vec::new()),
        }
    }

    // --- shared accessors used by the HTTP handlers -------------------------

    pub fn http(&self) -> &reqwest::Client {
        &self.http
    }

    pub fn base_url(&self) -> String {
        self.config.read().unwrap().base_url.clone()
    }

    pub fn api_key(&self) -> String {
        self.config.read().unwrap().api_key.clone()
    }

    pub fn auto_ad(&self) -> bool {
        self.config.read().unwrap().auto_ad
    }

    pub fn auto_switch(&self) -> bool {
        self.config.read().unwrap().auto_switch
    }

    pub fn failover_statuses(&self) -> Vec<u16> {
        self.config.read().unwrap().failover_statuses.clone()
    }

    pub fn pause_on_credit_drop(&self) -> bool {
        self.config.read().unwrap().pause_on_credit_drop
    }

    pub fn credit_pause_reason(&self) -> Option<String> {
        self.credit_pause
            .lock()
            .unwrap()
            .as_ref()
            .map(|state| state.reason.clone())
    }

    pub fn note_completion_activity(&self, summary: &str) {
        *self.last_completion.lock().unwrap() = Some(summary.to_string());
    }

    pub fn schedule_credit_check(self: &Arc<Self>) {
        if !self.pause_on_credit_drop() || self.credit_pause_reason().is_some() {
            return;
        }
        self.credit_check_queued.store(true, Ordering::SeqCst);
        if self
            .credit_check_running
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return;
        }
        let runtime = self.clone();
        tokio::spawn(async move {
            while runtime.credit_check_queued.swap(false, Ordering::SeqCst) {
                runtime.refresh_me().await;
                if runtime.credit_pause_reason().is_some() {
                    break;
                }
            }
            runtime.credit_check_running.store(false, Ordering::SeqCst);
        });
    }

    pub fn session_id(&self) -> String {
        self.session_id.lock().unwrap().clone()
    }

    fn reset_session_state(&self, next_account: Option<String>) {
        *self.session_id.lock().unwrap() = format!("fpr-{}", uuid::Uuid::new_v4());
        *self.session_account.lock().unwrap() = next_account;
        *self.rendered_ad_token.lock().unwrap() = None;
        *self.last_impression.lock().unwrap() = None;
        *self.credit_baseline.lock().unwrap() = None;
        *self.credit_pause.lock().unwrap() = None;
        self.publish(|snapshot| snapshot.credit_pause = None);
    }

    fn ensure_session_for_token(&self, token: &str) {
        let next = auth::account_identity(token);
        let mut guard = self.session_account.lock().unwrap();
        match guard.as_deref() {
            None => *guard = Some(next),
            Some(prev) if prev == next => {}
            Some(_) => {
                *guard = Some(next);
                drop(guard);
                *self.session_id.lock().unwrap() = format!("fpr-{}", uuid::Uuid::new_v4());
                *self.rendered_ad_token.lock().unwrap() = None;
                *self.last_impression.lock().unwrap() = None;
                self.log(
                    LogLevel::Info,
                    "FreePi account changed: started a fresh router session.",
                );
            }
        }
    }

    pub fn current_turn_id(&self) -> String {
        self.turn_id.lock().unwrap().clone()
    }

    fn start_turn(&self) -> String {
        let next = uuid::Uuid::new_v4().to_string();
        *self.turn_id.lock().unwrap() = next.clone();
        next
    }

    pub fn take_rendered_ad_token(&self) -> Option<String> {
        self.rendered_ad_token.lock().unwrap().take()
    }

    pub fn handle_unauthorized(&self, source: TokenSource, rejected_token: &str) {
        let message = "FreePi rejected this sign-in. Sign in again.".to_string();
        let previous_error = self.snapshot.read().unwrap().account_error.clone();
        if source == TokenSource::App {
            let rejected = rejected_token.trim().to_string();
            let should_clear = self.config.read().unwrap().token.trim() == rejected;
            if should_clear {
                let _ = self.update_config(|config| {
                    if config.token.trim() == rejected {
                        config.token.clear();
                        config.token_issuer = None;
                    }
                });
                self.reset_session_state(None);
            }
        }
        *self.rendered_ad_token.lock().unwrap() = None;
        *self.last_impression.lock().unwrap() = None;
        self.publish(|snapshot| {
            snapshot.account = None;
            snapshot.account_error = Some(message.clone());
            snapshot.ad.current = None;
            snapshot.ad.icon = None;
            snapshot.ad.refreshing = false;
        });
        if previous_error.as_deref() != Some(message.as_str()) {
            self.log(LogLevel::Error, message);
        }
    }

    pub fn token(&self) -> Option<ResolvedToken> {
        let config = self.config.read().unwrap().clone();
        let resolved = auth::resolve_token(&config)?;
        self.ensure_session_for_token(&resolved.token);
        Some(resolved)
    }

    // --- account pool -------------------------------------------------------

    pub fn primary_ctx(&self) -> Option<AccountCtx> {
        let resolved = self.token()?;
        let label = self
            .snapshot
            .read()
            .unwrap()
            .account
            .as_ref()
            .map(|account| account.handle.trim().trim_start_matches('@').to_string())
            .filter(|handle| !handle.is_empty())
            .map_or_else(|| "Primary".to_string(), |handle| format!("@{handle}"));
        Some(AccountCtx {
            id: PRIMARY_ACCOUNT_ID.to_string(),
            label,
            token: resolved.token,
            source: resolved.source,
        })
    }

    /// Enabled extra accounts whose token was issued by the configured server.
    fn extra_ctxs(&self) -> Vec<AccountCtx> {
        let config = self.config_snapshot();
        config
            .accounts
            .iter()
            .filter(|account| {
                account.enabled && auth::token_matches_origin(&account.token, &config.base_url)
            })
            .map(|account| AccountCtx {
                id: account.id.clone(),
                label: account.label.clone(),
                token: account.token.clone(),
                source: TokenSource::App,
            })
            .collect()
    }

    fn all_ctxs(&self) -> Vec<AccountCtx> {
        let mut all: Vec<AccountCtx> = if self.config_snapshot().primary_enabled {
            self.primary_ctx().into_iter().collect()
        } else {
            Vec::new()
        };
        all.extend(self.extra_ctxs());
        all
    }

    /// Accounts a request on a listener with `scope` may try, best first.
    /// The second value is how long until the first account is usable again
    /// when every account of a pool is resting.
    pub fn candidates(&self, scope: &Scope) -> (Vec<AccountCtx>, Option<Duration>) {
        let all = self.all_ctxs();
        match scope {
            Scope::Account(id) => {
                if !all.iter().any(|account| &account.id == id) {
                    return (Vec::new(), None);
                }
                if !self.auto_switch() {
                    return (
                        all.into_iter()
                            .filter(|account| &account.id == id)
                            .collect(),
                        None,
                    );
                }
                // The asked-for account first, the others only as fallbacks.
                let preferred = self.config_snapshot().preferred_account;
                let (mut ready, shortest) =
                    self.pool
                        .order(all, |account| account.id.as_str(), preferred.as_deref());
                if let Some(position) = ready.iter().position(|account| &account.id == id) {
                    let asked = ready.remove(position);
                    ready.insert(0, asked);
                }
                (ready, shortest)
            }
            Scope::Pool => {
                let preferred = self.config_snapshot().preferred_account;
                self.pool
                    .order(all, |account| account.id.as_str(), preferred.as_deref())
            }
        }
    }

    pub async fn acquire_slot(&self, id: &str) -> tokio::sync::OwnedSemaphorePermit {
        self.pool.acquire_slot(id).await
    }

    pub fn slot_busy(&self, id: &str) -> bool {
        self.pool.slot_busy(id)
    }

    pub fn pinned_account(&self, key: u64) -> Option<String> {
        self.pool.pinned_account(key)
    }

    pub fn pin_conversation(&self, key: u64, id: &str) {
        self.pool.pin_conversation(key, id);
    }

    /// Time left on an account's cooldown, if it is resting.
    pub fn cooldown_left(&self, id: &str) -> Option<Duration> {
        self.pool.cooldown_left(id).map(|(left, _)| left)
    }

    pub fn session_id_for(&self, ctx: &AccountCtx) -> String {
        if ctx.is_primary() {
            self.session_id()
        } else {
            self.pool
                .with_state(&ctx.id, |state| state.session_id.clone())
        }
    }

    pub fn turn_id_for(&self, ctx: &AccountCtx) -> String {
        if ctx.is_primary() {
            self.current_turn_id()
        } else {
            self.pool.with_state(&ctx.id, |state| state.turn_id.clone())
        }
    }

    fn start_turn_for(&self, ctx: &AccountCtx) -> String {
        if ctx.is_primary() {
            self.start_turn()
        } else {
            let next = uuid::Uuid::new_v4().to_string();
            self.pool
                .with_state(&ctx.id, |state| state.turn_id = next.clone());
            next
        }
    }

    pub fn take_ad_token_for(&self, ctx: &AccountCtx) -> Option<String> {
        if ctx.is_primary() {
            self.take_rendered_ad_token()
        } else {
            self.pool
                .with_state(&ctx.id, |state| state.rendered_ad_token.take())
        }
    }

    fn set_ad_token_for(&self, ctx: &AccountCtx, token: Option<String>) {
        if ctx.is_primary() {
            *self.rendered_ad_token.lock().unwrap() = token;
        } else {
            self.pool
                .with_state(&ctx.id, |state| state.rendered_ad_token = token);
        }
    }

    fn last_impression_for(&self, ctx: &AccountCtx) -> Option<(String, Instant)> {
        if ctx.is_primary() {
            self.last_impression.lock().unwrap().clone()
        } else {
            self.pool
                .with_state(&ctx.id, |state| state.last_impression.clone())
        }
    }

    fn set_last_impression_for(&self, ctx: &AccountCtx, value: Option<(String, Instant)>) {
        if ctx.is_primary() {
            *self.last_impression.lock().unwrap() = value;
        } else {
            self.pool
                .with_state(&ctx.id, |state| state.last_impression = value);
        }
    }

    pub fn note_account_request(&self, ctx: &AccountCtx) {
        self.pool.note_request(&ctx.id);
    }

    /// True when every usable account is resting because FreePi rejected it (401).
    pub fn pool_all_rejected(&self) -> bool {
        let accounts = self.all_ctxs();
        !accounts.is_empty()
            && accounts.iter().all(|account| {
                matches!(
                    self.pool.cooldown_left(&account.id),
                    Some((_, CooldownKind::Rejected))
                )
            })
    }

    /// A request on `ctx` succeeded: keep using it for the pool.
    pub fn note_account_ok(&self, ctx: &AccountCtx) {
        let had_cooldown = self.pool.cooldown_left(&ctx.id).is_some();
        if had_cooldown {
            self.pool.clear_cooldown(&ctx.id);
        }
        if self.pool.set_active(&ctx.id) || had_cooldown {
            self.publish_pool();
        }
    }

    /// FreePi answered `status` (a configured failover status) for `ctx`.
    pub fn note_account_failover(
        &self,
        ctx: &AccountCtx,
        status: u16,
        retry_after: Option<Duration>,
        next: Option<&AccountCtx>,
        probe: bool,
    ) {
        // Parallel requests hitting the same limit report it once: the
        // account is already resting, so neither restart nor repeat the log.
        if self.pool.cooldown_left(&ctx.id).is_some() {
            return;
        }
        let config = self.config_snapshot();
        let (duration, kind) = if status == 401 {
            (
                Duration::from_secs(config::REJECTED_COOLDOWN_SECS),
                CooldownKind::Rejected,
            )
        } else {
            let fallback = Duration::from_secs(if probe {
                config::PROBE_COOLDOWN_SECS
            } else {
                config.failover_cooldown_secs
            });
            (
                retry_after
                    .map(|wait| {
                        wait.clamp(
                            Duration::from_secs(1),
                            Duration::from_secs(config::MAX_FAILOVER_COOLDOWN_SECS),
                        )
                    })
                    .unwrap_or(fallback),
                CooldownKind::RateLimited,
            )
        };
        self.pool
            .start_cooldown(&ctx.id, duration, kind, &format!("HTTP {status}"));
        self.pool_cooling.store(true, Ordering::SeqCst);
        let rest = format_interval(duration.as_secs());
        let message = match next {
            Some(next) => format!(
                "Account {} answered HTTP {status}; resting {rest}. Switching to {}.",
                ctx.label, next.label
            ),
            None if probe => format!(
                "Every account answered HTTP {status} ({} was the last); resting {rest} before trying again.",
                ctx.label
            ),
            None => format!(
                "Account {} answered HTTP {status}; resting {rest}. No other account to switch to.",
                ctx.label
            ),
        };
        self.log(LogLevel::Warn, message);
        self.publish_pool();
    }

    /// 401 for `ctx`. The primary sign-in keeps its original handling; an extra
    /// account only rests, it is never deleted from the config.
    pub fn handle_unauthorized_for(&self, ctx: &AccountCtx) {
        if ctx.is_primary() {
            self.handle_unauthorized(ctx.source, &ctx.token);
        }
    }

    pub fn publish_pool(&self) -> bool {
        let config = self.config_snapshot();
        // "In use" is the account the next pool request would go to, whether
        // or not a request has succeeded on it yet.
        let active = self
            .candidates(&Scope::Pool)
            .0
            .first()
            .map(|account| account.id.clone());
        let primary = self.primary_ctx();
        let mut statuses = Vec::new();
        let mut any_cooling = false;
        let mut push = |ctx_id: &str,
                        label: &str,
                        detail: String,
                        usable: bool,
                        removable: bool,
                        enabled: bool| {
            let health = match self.pool.cooldown_left(ctx_id) {
                Some((left, CooldownKind::Rejected)) => {
                    any_cooling = true;
                    AccountHealth::Rejected(left)
                }
                Some((left, CooldownKind::RateLimited)) => {
                    any_cooling = true;
                    AccountHealth::Cooling(left)
                }
                None if !enabled => AccountHealth::Disabled,
                None if !usable => AccountHealth::Rejected(Duration::ZERO),
                None if active.as_deref() == Some(ctx_id) => AccountHealth::Active,
                None => AccountHealth::Ready,
            };
            let (requests, failovers, last_error) = self.pool.with_state(ctx_id, |state| {
                (state.requests, state.failovers, state.last_error.clone())
            });
            statuses.push(AccountStatus {
                id: ctx_id.to_string(),
                label: label.to_string(),
                detail,
                removable,
                enabled,
                health,
                requests,
                failovers,
                last_error,
            });
        };
        if let Some(primary) = &primary {
            let handle = self
                .snapshot
                .read()
                .unwrap()
                .account
                .as_ref()
                .map(|account| account.handle.trim().trim_start_matches('@').to_string())
                .filter(|handle| !handle.is_empty());
            let primary_label = handle.map_or_else(|| "Primary".to_string(), |h| format!("@{h}"));
            push(
                PRIMARY_ACCOUNT_ID,
                &primary_label,
                primary.source.label().to_string(),
                config.primary_enabled,
                false,
                config.primary_enabled,
            );
        }
        for account in &config.accounts {
            let right_server = auth::token_matches_origin(&account.token, &config.base_url);
            let detail = if !account.enabled {
                "Disabled".to_string()
            } else if !right_server {
                "Token is for another FreePi server".to_string()
            } else {
                "Extra account".to_string()
            };
            push(
                &account.id,
                &account.label,
                detail,
                account.enabled && right_server,
                true,
                account.enabled,
            );
        }
        let listener_errors = self.listener_errors.lock().unwrap().clone();
        let listeners = config
            .listeners
            .iter()
            .map(|listener| ListenerStatus {
                port: listener.port,
                account: listener.account.clone(),
                error: listener_errors.get(&listener.port).cloned(),
            })
            .collect::<Vec<_>>();
        // Only enabled accounts show an ad; a disabled one's card goes away.
        let known: Vec<(String, String)> = statuses
            .iter()
            .filter(|status| status.enabled)
            .map(|status| (status.id.clone(), status.label.clone()))
            .collect();
        let preferred = config
            .preferred_account
            .clone()
            .filter(|id| statuses.iter().any(|status| &status.id == id));
        self.publish(|snapshot| {
            snapshot.preferred_account = preferred;
            snapshot.accounts = statuses;
            snapshot.listeners = listeners;
            snapshot
                .ads
                .retain(|entry| known.iter().any(|(id, _)| *id == entry.id));
            for (id, label) in known {
                match snapshot.ads.iter_mut().find(|entry| entry.id == id) {
                    Some(entry) => entry.label = label,
                    None => snapshot.ads.push(AccountAd {
                        id,
                        label,
                        ad: AdState::default(),
                    }),
                }
            }
        });
        self.pool_cooling.store(any_cooling, Ordering::SeqCst);
        any_cooling
    }

    /// Pick up edits made to `accounts`, `listeners` and the failover settings
    /// in the config file while the app is running.
    fn reload_pool_config_if_changed(&self) {
        let current = file_stamp(&self.config_path);
        {
            let known = self.config_stamp.lock().unwrap();
            if *known == current {
                return;
            }
        }
        *self.config_stamp.lock().unwrap() = current;
        let raw = match std::fs::read_to_string(&self.config_path) {
            Ok(raw) => raw,
            Err(_) => return,
        };
        let mut incoming: AppConfig = match serde_json::from_str(&raw) {
            Ok(config) => config,
            Err(error) => {
                self.log(
                    LogLevel::Warn,
                    format!("Config file changed but is not valid JSON ({error}); keeping the current settings."),
                );
                return;
            }
        };
        incoming.normalize();
        let before = self.config_snapshot();
        if incoming.accounts == before.accounts
            && incoming.listeners == before.listeners
            && incoming.failover_statuses == before.failover_statuses
            && incoming.failover_cooldown_secs == before.failover_cooldown_secs
            && incoming.auto_switch == before.auto_switch
            && incoming.primary_enabled == before.primary_enabled
            && incoming.preferred_account == before.preferred_account
        {
            return;
        }
        let result = self.update_config(|config| {
            config.accounts = incoming.accounts.clone();
            config.listeners = incoming.listeners.clone();
            config.failover_statuses = incoming.failover_statuses.clone();
            config.failover_cooldown_secs = incoming.failover_cooldown_secs;
            config.auto_switch = incoming.auto_switch;
            config.primary_enabled = incoming.primary_enabled;
            config.preferred_account = incoming.preferred_account.clone();
        });
        match result {
            Ok(_) => self.log(
                LogLevel::Info,
                format!(
                    "Config reloaded: {} extra account(s), {} extra port(s).",
                    incoming.accounts.len(),
                    incoming.listeners.len()
                ),
            ),
            Err(error) => self.log(LogLevel::Error, error),
        }
    }

    fn sync_pool_state(&self) {
        let mut keep: Vec<String> = self
            .config_snapshot()
            .accounts
            .iter()
            .map(|account| account.id.clone())
            .collect();
        keep.push(PRIMARY_ACCOUNT_ID.to_string());
        self.pool.retain(&keep);
        self.publish_pool();
        self.listeners_changed.notify_one();
    }

    fn config_snapshot(&self) -> AppConfig {
        self.config.read().unwrap().clone()
    }

    fn refresh_secs(&self) -> u64 {
        self.config.read().unwrap().ad_refresh_secs
    }

    fn take_port_rx(&self) -> Option<watch::Receiver<u16>> {
        self.port_rx.lock().unwrap().take()
    }

    // --- snapshot plumbing --------------------------------------------------

    fn notify(&self) {
        let _ = self.notify.try_send(());
    }

    fn publish(&self, update: impl FnOnce(&mut Snapshot)) {
        {
            let mut snapshot = self.snapshot.write().unwrap();
            update(&mut snapshot);
        }
        self.notify();
    }

    pub fn log(&self, level: LogLevel, message: impl Into<String>) {
        append_log(&self.snapshot, &self.notify, level, message.into());
    }

    fn update_config(&self, update: impl FnOnce(&mut AppConfig)) -> Result<AppConfig, String> {
        let mut guard = self.config.write().unwrap();
        let before = guard.clone();
        update(&mut guard);
        guard.normalize();
        let next = guard.clone();
        if let Err(error) = config::save(&self.config_path, &next) {
            *guard = before;
            return Err(format!("Could not save the config: {error}"));
        }
        drop(guard);
        *self.config_stamp.lock().unwrap() = file_stamp(&self.config_path);
        self.publish(|snapshot| {
            snapshot.port = next.port;
            snapshot.api_key = next.api_key.clone();
            snapshot.auto_ad = next.auto_ad;
            snapshot.ad_refresh_secs = next.ad_refresh_secs;
            snapshot.base_url = next.base_url.clone();
            snapshot.signed_out = next.signed_out;
            snapshot.pause_on_credit_drop = next.pause_on_credit_drop;
            snapshot.auto_switch = next.auto_switch;
            snapshot.discord_webhook_url = next.discord_webhook_url.clone();
            snapshot.token_source =
                auth::resolve_token(&next).map_or(TokenSource::None, |resolved| resolved.source);
        });
        self.sync_pool_state();
        Ok(next)
    }

    // --- model catalog ------------------------------------------------------

    async fn update_meta(&self, force: bool) {
        let _refresh = self.meta_refresh_lock.lock().await;
        if !force {
            let guard = self.meta.lock().await;
            if let Some(meta) = guard.as_ref()
                && meta.fetched.elapsed() < META_TTL
            {
                return;
            }
        }
        *self.last_meta_attempt.lock().unwrap() = Some(Instant::now());
        let config = self.config_snapshot();
        let token = self.all_ctxs().into_iter().next().map(|ctx| ctx.token);
        match fetch_meta(&self.http, &config.base_url, token.as_deref()).await {
            Ok(meta) => {
                let previous_error = self.snapshot.read().unwrap().models_error.clone();
                let mut models = meta.models.clone();
                // Unlimited first, then free (daily), then premium. Stable, so
                // the catalog's own order is kept inside each group.
                models.sort_by_key(ModelInfo::access_rank);
                *self.meta.lock().await = Some(meta);
                self.publish(|snapshot| {
                    snapshot.models = models;
                    snapshot.models_error = None;
                });
                if previous_error.is_some() {
                    self.log(LogLevel::Info, "Model catalog is available again.");
                }
            }
            Err(error) => {
                let previous_error = self.snapshot.read().unwrap().models_error.clone();
                self.publish(|snapshot| snapshot.models_error = Some(error.clone()));
                if previous_error.as_deref() != Some(error.as_str()) {
                    self.log(
                        LogLevel::Warn,
                        format!("Could not load the model catalog: {error}"),
                    );
                }
            }
        }
    }

    pub async fn refresh_meta(&self) {
        self.update_meta(true).await;
    }

    async fn meta(&self) -> Meta {
        {
            let guard = self.meta.lock().await;
            if let Some(meta) = guard.as_ref()
                && meta.fetched.elapsed() < META_TTL
            {
                return meta.clone();
            }
        }
        self.update_meta(false).await;
        let guard = self.meta.lock().await;
        guard.clone().unwrap_or_else(Meta::fallback)
    }

    pub async fn version(&self) -> String {
        self.meta().await.version
    }

    pub async fn default_model(&self) -> Option<String> {
        self.meta().await.default_model
    }

    pub async fn models_json(&self) -> Vec<Value> {
        self.meta().await.models_json
    }

    // --- account ------------------------------------------------------------

    async fn refresh_me(&self) {
        let _guard = self.me_lock.lock().await;
        *self.last_me_attempt.lock().unwrap() = Some(Instant::now());
        let previous_error = self.snapshot.read().unwrap().account_error.clone();
        let Some(resolved) = self.token() else {
            self.publish(|snapshot| {
                snapshot.token_source = TokenSource::None;
                snapshot.account = None;
                snapshot.account_error = None;
            });
            return;
        };
        let config = self.config_snapshot();
        let response = self
            .http
            .get(format!("{}/me", config.base_url))
            .bearer_auth(&resolved.token)
            .timeout(Duration::from_secs(12))
            .send()
            .await;
        match response {
            Ok(response) if response.status().is_success() => {
                let value = response.json::<Value>().await;
                match value {
                    Ok(value) => {
                        let account = parse_account(&value, resolved.source);
                        let source = resolved.source;
                        self.evaluate_credit_guard(&resolved.token, &account);
                        self.publish(|snapshot| {
                            snapshot.token_source = source;
                            set_info(snapshot, PRIMARY_ACCOUNT_ID, Some(account.clone()));
                            snapshot.account = Some(account);
                            snapshot.account_error = None;
                        });
                        self.publish_pool();
                        if previous_error.is_some() {
                            self.log(LogLevel::Info, "Account is loading normally again.");
                        }
                    }
                    Err(error) => {
                        let message = format!("FreePi returned an invalid account reply: {error}");
                        self.publish(|snapshot| {
                            snapshot.token_source = resolved.source;
                            snapshot.account_error = Some(message.clone());
                        });
                        if previous_error.as_deref() != Some(message.as_str()) {
                            self.log(LogLevel::Warn, message);
                        }
                    }
                }
            }
            Ok(response) if response.status() == reqwest::StatusCode::UNAUTHORIZED => {
                self.handle_unauthorized(resolved.source, &resolved.token);
            }
            Ok(response) => {
                let status = response.status();
                let body = response.text().await.unwrap_or_default();
                let detail = serde_json::from_str::<Value>(&body)
                    .ok()
                    .and_then(|value| {
                        value
                            .get("message")
                            .or_else(|| value.get("error").and_then(|error| error.get("message")))
                            .and_then(Value::as_str)
                            .map(str::to_string)
                    })
                    .filter(|value| !value.trim().is_empty());
                let message = match detail {
                    Some(detail) => format!("Could not load the account (HTTP {status}): {detail}"),
                    None => format!("Could not load the account (HTTP {status})."),
                };
                self.publish(|snapshot| {
                    snapshot.token_source = resolved.source;
                    snapshot.account_error = Some(message.clone());
                });
                if previous_error.as_deref() != Some(message.as_str()) {
                    self.log(LogLevel::Warn, message);
                }
            }
            Err(error) => {
                let message = format!("Could not reach FreePi for account info: {error}");
                self.publish(|snapshot| {
                    snapshot.token_source = resolved.source;
                    snapshot.account_error = Some(message.clone());
                });
                if previous_error.as_deref() != Some(message.as_str()) {
                    self.log(LogLevel::Warn, message);
                }
            }
        }
    }

    // --- ads ----------------------------------------------------------------

    pub async fn refresh_ad(&self, trigger: &str) -> bool {
        // Timer, manual and post-login refreshes can overlap. The first one
        // owns the fetch; the rest are no-ops so one creative cannot produce
        // duplicate refreshes/impressions. Request-triggered recovery uses
        // refresh_ad_for_request() and deliberately waits for this lock.
        let Ok(_guard) = self.ad_lock.try_lock() else {
            return false;
        };
        if !self.visible.load(Ordering::SeqCst) {
            return false;
        }
        let accounts = self.all_ctxs();
        if accounts.is_empty() {
            self.publish(|snapshot| {
                snapshot.ad.refreshing = false;
                snapshot.ad.last_error = Some("Sign in to load FreePi ads.".to_string());
            });
            self.log(
                LogLevel::Warn,
                "Refresh ad skipped: no FreePi account is signed in.",
            );
            return false;
        }
        // Each account's ad is shown in its own card, so each impression is
        // for an ad that is on screen.
        let mut any = false;
        for ctx in accounts {
            // A rejected account cannot load an ad; skip it until it is retried.
            if matches!(
                self.pool.cooldown_left(&ctx.id),
                Some((_, CooldownKind::Rejected))
            ) {
                continue;
            }
            any |= self.refresh_ad_inner(trigger, ctx).await;
        }
        any
    }

    /// Run the ad refresh for one account. `snapshot.ad` is the working copy
    /// of that account's ad state while it runs; the result is stored in
    /// `snapshot.ads` and `snapshot.ad` goes back to the main account's ad.
    async fn refresh_ad_inner(&self, trigger: &str, ctx: AccountCtx) -> bool {
        self.publish(|snapshot| {
            snapshot.ad = snapshot
                .ads
                .iter()
                .find(|entry| entry.id == ctx.id)
                .map(|entry| entry.ad.clone())
                .unwrap_or_default();
        });
        let ok = self.refresh_ad_core(trigger, ctx.clone()).await;
        self.publish(|snapshot| {
            let ad = std::mem::take(&mut snapshot.ad);
            match snapshot.ads.iter_mut().find(|entry| entry.id == ctx.id) {
                Some(entry) => {
                    entry.label = ctx.label.clone();
                    entry.ad = ad;
                }
                None => snapshot.ads.push(AccountAd {
                    id: ctx.id.clone(),
                    label: ctx.label.clone(),
                    ad,
                }),
            }
            snapshot.ad = snapshot
                .ads
                .iter()
                .find(|entry| entry.id == PRIMARY_ACCOUNT_ID)
                .or_else(|| snapshot.ads.first())
                .map(|entry| entry.ad.clone())
                .unwrap_or_default();
        });
        ok
    }

    async fn refresh_ad_core(&self, trigger: &str, resolved: AccountCtx) -> bool {
        if !self.visible.load(Ordering::SeqCst) {
            return false;
        }
        let ctx = resolved.clone();

        *self.last_ad_attempt.lock().unwrap() = Some(Instant::now());
        let config = self.config_snapshot();
        let version = self.version().await;

        // The catalog lookup is another await. If the user hid the window in
        // the meantime, do not load a creative we cannot show (and therefore
        // cannot honestly report). Clearing the attempt timestamp lets the
        // next visible tick retry immediately.
        if !self.visible.load(Ordering::SeqCst) {
            *self.last_ad_attempt.lock().unwrap() = None;
            self.publish(|snapshot| snapshot.ad.refreshing = false);
            return false;
        }

        let timezone = iana_time_zone::get_timezone().unwrap_or_else(|_| "UTC".to_string());
        let (_, raw_locale) = auth::device_report();
        let locale = ads::normalize_locale(raw_locale.as_deref());
        let turn_id = self.start_turn_for(&ctx);
        self.publish(|snapshot| {
            snapshot.ad.refreshing = true;
            snapshot.ad.last_trigger = Some(trigger.to_string());
        });

        let session_id = self.session_id_for(&ctx);
        let fetched = ads::fetch_next(
            &self.http,
            &config.base_url,
            &resolved.token,
            &version,
            trigger,
            &timezone,
            &locale,
            &session_id,
            &turn_id,
        )
        .await;

        match fetched {
            Ok(Some(ad)) => {
                // The window may have been hidden/occluded while /ads/next was
                // in flight. Never publish an ad we cannot show and report: drop
                // it and make the next visible tick fetch again immediately.
                if !self.visible.load(Ordering::SeqCst) {
                    *self.last_ad_attempt.lock().unwrap() = None;
                    self.publish(|snapshot| snapshot.ad.refreshing = false);
                    return false;
                }
                let source_label = ad.source_label().to_string();
                let headline = ad.headline().to_string();
                self.set_ad_token_for(&ctx, Some(ad.click_token.clone()));
                self.publish(|snapshot| {
                    snapshot.ad.current = Some(ad.clone());
                    snapshot.ad.icon = None;
                    snapshot.ad.last_updated = Some(Local::now());
                    snapshot.ad.last_impression_error = None;
                    snapshot.ad.last_error = None;
                    snapshot.ad.refreshing = false;
                    snapshot.ad.refresh_count += 1;
                    snapshot.stats.ad_refreshes += 1;
                });
                if let Some(icon_url) = ad.icon_url().map(str::to_string) {
                    let client = self.no_redirect_http.clone();
                    let snapshot_lock = self.snapshot.clone();
                    let notify = self.notify.clone();
                    let expected_token = ad.click_token.clone();
                    tokio::spawn(async move {
                        if let Some((format, bytes)) = ads::fetch_icon(&client, &icon_url).await {
                            let image = Arc::new(gpui::Image::from_bytes(format, bytes));
                            let mut changed = false;
                            {
                                let mut snapshot = snapshot_lock.write().unwrap();
                                let matches = |ad: &AdState| {
                                    ad.current
                                        .as_ref()
                                        .is_some_and(|cur| cur.click_token == expected_token)
                                };
                                if matches(&snapshot.ad) {
                                    snapshot.ad.icon = Some(image.clone());
                                    changed = true;
                                }
                                for entry in snapshot.ads.iter_mut() {
                                    if matches(&entry.ad) {
                                        entry.ad.icon = Some(image.clone());
                                        changed = true;
                                    }
                                }
                            }
                            if changed {
                                let _ = notify.try_send(());
                            }
                        }
                    });
                }
                self.log(
                    LogLevel::Ad,
                    format!("Loaded {source_label} ad: {headline}"),
                );

                // The window's persistent ad strip is now showing this creative.
                // Record the impression only after the app is visible and the ad
                // has been placed in the snapshot rendered by the window.
                match ads::report_impression(
                    &self.http,
                    &self.no_redirect_http,
                    &config.base_url,
                    &resolved.token,
                    &session_id,
                    &ad,
                )
                .await
                {
                    Ok(result) => {
                        self.publish(|snapshot| {
                            snapshot.ad.last_impression = Some(Local::now());
                            snapshot.ad.last_impression_error = None;
                            snapshot.ad.impression_count += 1;
                        });
                        self.set_last_impression_for(
                            &ctx,
                            Some((ad.ad_id.clone(), Instant::now())),
                        );
                        self.log(
                            LogLevel::Ad,
                            if result.fired_pixel {
                                "Ad impression recorded (Gravity pixel fired)."
                            } else {
                                "Ad impression recorded."
                            },
                        );
                        true
                    }
                    Err(error) => {
                        self.publish(|snapshot| {
                            snapshot.ad.last_impression_error = Some(error.clone());
                            snapshot.ad.refreshing = false;
                        });
                        self.log(
                            LogLevel::Warn,
                            format!("Ad shown, but the impression failed: {error}"),
                        );
                        false
                    }
                }
            }
            Ok(None) => {
                self.set_ad_token_for(&ctx, None);
                self.publish(|snapshot| {
                    snapshot.ad.current = None;
                    snapshot.ad.icon = None;
                    snapshot.ad.last_updated = Some(Local::now());
                    snapshot.ad.last_error = None;
                    snapshot.ad.refreshing = false;
                });
                self.log(LogLevel::Ad, "FreePi has no ad available right now.");
                false
            }
            Err(error) => {
                if error.is_unauthorized() {
                    self.handle_unauthorized_for(&ctx);
                    return false;
                }
                self.publish(|snapshot| {
                    snapshot.ad.refreshing = false;
                    snapshot.ad.last_error = Some(error.message.clone());
                });
                self.log(
                    LogLevel::Error,
                    format!("Ad refresh failed: {}", error.message),
                );
                false
            }
        }
    }

    pub async fn refresh_ad_for_request(&self, ctx: &AccountCtx) -> bool {
        if !self.auto_ad() || !self.visible.load(Ordering::SeqCst) {
            return false;
        }
        let _guard = self.ad_lock.lock().await;
        // A burst of concurrent 403 ads_required responses must not turn into a
        // burst of ad impressions. Reuse a very recent impression for the same
        // current creative, just like freepi-bridge's report_ad_throttled.
        let current = self
            .snapshot
            .read()
            .unwrap()
            .ads
            .iter()
            .find(|entry| entry.id == ctx.id)
            .and_then(|entry| entry.ad.current.as_ref().map(|ad| ad.ad_id.clone()));
        if let (Some(current), Some((reported_ad, reported_at))) =
            (current, self.last_impression_for(ctx))
            && current == reported_ad
            && reported_at.elapsed() < REQUEST_AD_REUSE
        {
            return true;
        }
        self.refresh_ad_inner("user_message", ctx.clone()).await
    }

    pub async fn reset_session(&self, resolved: &AccountCtx) -> bool {
        match self
            .http
            .post(format!("{}/session/reset", self.base_url()))
            .bearer_auth(&resolved.token)
            .timeout(Duration::from_secs(6))
            .send()
            .await
        {
            Ok(response) => response.status().is_success(),
            Err(_) => false,
        }
    }

    // --- request stats ------------------------------------------------------

    pub fn record_request(&self, kind: RequestKind) {
        self.publish(|snapshot| {
            snapshot.stats.total += 1;
            match kind {
                RequestKind::OpenAi => snapshot.stats.openai += 1,
                RequestKind::Anthropic => snapshot.stats.anthropic += 1,
            }
        });
    }

    pub fn record_error(&self) {
        self.publish(|snapshot| snapshot.stats.errors += 1);
    }

    // --- refresh loops ------------------------------------------------------

    async fn initial_refresh(&self) {
        self.refresh_meta().await;
        if self.token().is_some() {
            self.refresh_me().await;
            self.refresh_extra_infos().await;
            if self.auto_ad() && self.visible.load(Ordering::SeqCst) {
                self.refresh_ad("launch").await;
            }
        }
    }

    async fn tick(&self) {
        let now = Instant::now();

        self.reload_pool_config_if_changed();
        if self.pool_cooling.load(Ordering::SeqCst) {
            self.publish_pool();
        }

        let meta_due =
            self.last_meta_attempt.lock().unwrap().is_none_or(|last| {
                now.duration_since(last) >= Duration::from_secs(META_REFRESH_SECS)
            });
        if meta_due {
            self.refresh_meta().await;
        }

        if self.all_ctxs().is_empty() {
            return;
        }

        let me_due =
            self.last_me_attempt.lock().unwrap().is_none_or(|last| {
                now.duration_since(last) >= Duration::from_secs(ME_REFRESH_SECS)
            });
        if me_due {
            self.refresh_me().await;
            self.refresh_extra_infos().await;
        }

        if self.auto_ad() && self.visible.load(Ordering::SeqCst) {
            let ad_due = self.last_ad_attempt.lock().unwrap().is_none_or(|last| {
                now.duration_since(last) >= Duration::from_secs(self.refresh_secs())
            });
            if ad_due {
                self.refresh_ad("turn_end").await;
            }
        }
    }

    fn wake_ad_loop(&self) {
        self.ad_wakeup.notify_one();
    }

    // --- sign-out -----------------------------------------------------------

    /// Clear this app's FreePi sign-in and suppress ambient credentials. Returns
    /// the token that was active (if any) so the caller can revoke it globally
    /// with `/auth/logout-all`. If saving the config fails, nothing is revoked
    /// and `None` is returned.
    fn begin_sign_out(&self) -> Option<ResolvedToken> {
        let active = self.token();
        let result = {
            let _commit = self.login_commit.lock().unwrap();
            self.login_generation.fetch_add(1, Ordering::SeqCst);
            self.login_active.store(false, Ordering::SeqCst);
            self.update_config(|config| {
                config.token.clear();
                config.token_issuer = None;
                config.signed_out = true;
            })
        };
        match result {
            Ok(_) => {
                self.reset_session_state(None);
                self.publish(|snapshot| {
                    snapshot.login = None;
                    snapshot.account = None;
                    snapshot.account_error = None;
                    snapshot.ad.current = None;
                    snapshot.ad.icon = None;
                    snapshot.ad.refreshing = false;
                    snapshot.ad.last_error = None;
                    snapshot.ad.last_impression = None;
                    snapshot.ad.last_impression_error = None;
                });
                *self.rendered_ad_token.lock().unwrap() = None;
                *self.last_impression.lock().unwrap() = None;
                *self.last_me_attempt.lock().unwrap() = None;
                *self.last_ad_attempt.lock().unwrap() = None;
                self.log(
                    LogLevel::Info,
                    "Signed out of FreePi locally; ending other sessions…",
                );
                active
            }
            Err(error) => {
                self.log(LogLevel::Error, error);
                None
            }
        }
    }

    /// Best-effort `POST /auth/logout-all` for the sign-in that existed when
    /// sign-out started. The local logout has already completed.
    async fn finish_sign_out(self: Arc<Self>, active: Option<ResolvedToken>) {
        let Some(active) = active else {
            return;
        };
        if active.guest {
            self.log(
                LogLevel::Info,
                "Guest session signed out locally; FreePi does not revoke guest tokens server-side.",
            );
            return;
        }
        let base = self.base_url();
        let base_origin = auth::origin(&base);
        if active.issuer.as_deref() != base_origin.as_deref() {
            self.log(
                LogLevel::Warn,
                "Signed out locally, but the token issuer could not be verified for this server; no global revocation was attempted. Other copies may remain valid until they expire.",
            );
            return;
        }
        match auth::revoke_all_session(&self.no_redirect_http, &base, &active.token).await {
            Ok(()) => self.log(
                LogLevel::Info,
                "FreePi confirmed the global sign-out; other sessions were revoked.",
            ),
            Err(error) => self.log(
                LogLevel::Warn,
                format!(
                    "Signed out locally, but FreePi did not confirm the global sign-out: {error} Other copies may remain valid until they expire."
                ),
            ),
        }
    }

    // --- commands -----------------------------------------------------------

    fn handle_command(self: &Arc<Self>, command: Command) {
        match command {
            Command::RefreshAd => {
                let runtime = self.clone();
                tokio::spawn(async move {
                    runtime.refresh_ad("user_message").await;
                });
            }
            Command::AddAccount { label, token } => self.add_account(label, token),
            Command::RemoveAccount(id) => {
                let result = self.update_config(|config| config.accounts.retain(|a| a.id != id));
                match result {
                    Ok(_) => self.log(LogLevel::Info, "Account removed from the pool."),
                    Err(error) => self.log(LogLevel::Error, error),
                }
            }
            Command::ToggleAutoSwitch => {
                let on = !self.auto_switch();
                match self.update_config(|config| config.auto_switch = on) {
                    Ok(_) => self.log(
                        LogLevel::Info,
                        if on {
                            "Auto switch on: a 429/401 moves the request to the next account."
                        } else {
                            "Auto switch off: 429/401 answers go straight to the client."
                        },
                    ),
                    Err(error) => self.log(LogLevel::Error, error),
                }
            }
            Command::UseAccount(id) => {
                let known = self.all_ctxs().into_iter().find(|ctx| ctx.id == id);
                let Some(ctx) = known else {
                    return;
                };
                // A fixed primary would win over a manual switch, so it follows.
                if self.config_snapshot().preferred_account.is_some() {
                    let _ =
                        self.update_config(|config| config.preferred_account = Some(id.clone()));
                }
                self.pool.set_active(&id);
                self.publish_pool();
                self.log(
                    LogLevel::Info,
                    format!(
                        "Switched to {}: the pool uses it until it fails.",
                        ctx.label
                    ),
                );
            }
            Command::MakePrimary(id) => {
                let result = self.update_config(|config| {
                    config.preferred_account = Some(id.clone());
                });
                match result {
                    Ok(_) => self.log(
                        LogLevel::Info,
                        "Primary account changed: the pool tries it first.",
                    ),
                    Err(error) => self.log(LogLevel::Error, error),
                }
            }
            Command::ToggleAccount(id) => {
                let result = self.update_config(|config| {
                    if id == PRIMARY_ACCOUNT_ID {
                        config.primary_enabled = !config.primary_enabled;
                    } else if let Some(account) = config.accounts.iter_mut().find(|a| a.id == id) {
                        account.enabled = !account.enabled;
                    }
                });
                if let Err(error) = result {
                    self.log(LogLevel::Error, error);
                } else if self.auto_ad() {
                    // A re-enabled account gets its sponsor right away.
                    let runtime = self.clone();
                    tokio::spawn(async move {
                        runtime.refresh_ad("launch").await;
                    });
                }
            }
            Command::RefreshAccount => {
                let runtime = self.clone();
                tokio::spawn(async move {
                    runtime.refresh_me().await;
                });
            }
            Command::RefreshModels => {
                let runtime = self.clone();
                tokio::spawn(async move {
                    runtime.refresh_meta().await;
                });
            }
            Command::BeginLogin => {
                self.begin_login_flow(LoginMethod::WebConnect, true, false);
            }
            Command::BeginAddAccountLogin => {
                if self.login_active.load(Ordering::SeqCst) {
                    return;
                }
                self.set_pool_notice(None);
                self.login_adds_account.store(true, Ordering::SeqCst);
                self.begin_login_flow(LoginMethod::WebConnect, true, false);
            }
            Command::BeginDeviceLogin => {
                self.begin_login_flow(LoginMethod::GitHubDevice, false, true);
            }
            Command::CancelLogin => {
                {
                    let _commit = self.login_commit.lock().unwrap();
                    self.login_generation.fetch_add(1, Ordering::SeqCst);
                    self.login_active.store(false, Ordering::SeqCst);
                }
                self.login_adds_account.store(false, Ordering::SeqCst);
                self.publish(|snapshot| snapshot.login = None);
                self.log(LogLevel::Info, "Sign-in cancelled.");
            }
            Command::SignOut => {
                // Clear local state synchronously so the UI reflects the logout
                // immediately and a double-click cannot revoke twice. The
                // server-wide revocation then runs in the background with a
                // copy of the token captured before it was cleared.
                let active = self.begin_sign_out();
                if active.is_some() {
                    let runtime = self.clone();
                    tokio::spawn(async move {
                        runtime.finish_sign_out(active).await;
                    });
                }
            }
            Command::ToggleAutoAd => {
                let currently_on = self.auto_ad();
                match self.update_config(|config| config.auto_ad = !currently_on) {
                    Ok(config) => {
                        self.log(
                            LogLevel::Info,
                            if config.auto_ad {
                                "Automatic ad refresh enabled."
                            } else {
                                "Automatic ad refresh disabled."
                            },
                        );
                        if config.auto_ad {
                            let runtime = self.clone();
                            tokio::spawn(async move {
                                runtime.refresh_ad("user_message").await;
                            });
                        }
                    }
                    Err(error) => self.log(LogLevel::Error, error),
                }
            }
            Command::CycleAdRefresh => {
                let current = self.refresh_secs();
                let next = AD_REFRESH_PRESETS
                    .iter()
                    .copied()
                    .find(|seconds| *seconds > current)
                    .unwrap_or(AD_REFRESH_PRESETS[0]);
                match self.update_config(|config| config.ad_refresh_secs = next) {
                    Ok(config) => self.log(
                        LogLevel::Info,
                        format!(
                            "Ad refresh interval set to {}.",
                            format_interval(config.ad_refresh_secs)
                        ),
                    ),
                    Err(error) => self.log(LogLevel::Error, error),
                }
            }
            Command::RegenerateApiKey => {
                match self.update_config(|config| config.api_key = config::generate_api_key()) {
                    Ok(_) => self.log(
                        LogLevel::Warn,
                        "Router API key regenerated. Clients must use the new key.",
                    ),
                    Err(error) => self.log(LogLevel::Error, error),
                }
            }
            Command::SetPort(port) => {
                if !(1024..=65535).contains(&port) {
                    self.log(
                        LogLevel::Error,
                        format!("Port {port} is not allowed; choose 1024–65535."),
                    );
                    return;
                }
                match self.update_config(|config| config.port = port) {
                    Ok(config) => {
                        // send_replace notifies even when the number is
                        // unchanged: applying again retries a failed bind.
                        self.port_tx.send_replace(config.port);
                    }
                    Err(error) => self.log(LogLevel::Error, error),
                }
            }
            Command::SetBaseUrl(url) => {
                let url = url.trim().trim_end_matches('/').to_string();
                let valid = reqwest::Url::parse(&url).ok().is_some_and(|parsed| {
                    matches!(parsed.scheme(), "http" | "https") && parsed.host_str().is_some()
                });
                if !valid {
                    self.log(
                        LogLevel::Error,
                        format!("{url:?} is not a valid http(s) FreePi server URL."),
                    );
                    return;
                }
                // A login started against the old server must not finish and
                // bind its token to the old issuer after this switch.
                {
                    let _commit = self.login_commit.lock().unwrap();
                    self.login_generation.fetch_add(1, Ordering::SeqCst);
                    self.login_active.store(false, Ordering::SeqCst);
                }
                match self.update_config(|config| config.base_url = url.clone()) {
                    Ok(_) => {
                        self.publish(|snapshot| {
                            snapshot.login = None;
                            snapshot.account = None;
                            snapshot.account_error = None;
                            snapshot.models.clear();
                            snapshot.models_error = None;
                            snapshot.ad.current = None;
                            snapshot.ad.icon = None;
                            snapshot.ad.refreshing = false;
                            snapshot.ad.last_updated = None;
                            snapshot.ad.last_impression = None;
                            snapshot.ad.last_error = None;
                            snapshot.ad.last_impression_error = None;
                        });
                        *self.rendered_ad_token.lock().unwrap() = None;
                        *self.last_impression.lock().unwrap() = None;
                        self.reset_session_state(None);
                        *self.last_me_attempt.lock().unwrap() = None;
                        *self.last_meta_attempt.lock().unwrap() = None;
                        *self.last_ad_attempt.lock().unwrap() = None;
                        self.log(
                            LogLevel::Info,
                            format!("FreePi server set to {url}. Refreshing account and catalog…"),
                        );
                        let runtime = self.clone();
                        tokio::spawn(async move {
                            runtime.refresh_meta().await;
                            runtime.refresh_me().await;
                            if runtime.auto_ad() && runtime.token().is_some() {
                                runtime.refresh_ad("launch").await;
                            }
                            runtime.wake_ad_loop();
                        });
                    }
                    Err(error) => self.log(LogLevel::Error, error),
                }
            }
            Command::TogglePauseOnCreditDrop => {
                let next_on = !self.pause_on_credit_drop();
                match self.update_config(|config| config.pause_on_credit_drop = next_on) {
                    Ok(config) => {
                        if !config.pause_on_credit_drop {
                            *self.credit_pause.lock().unwrap() = None;
                            self.publish(|snapshot| snapshot.credit_pause = None);
                        } else if let (Some(resolved), Some(account)) =
                            (self.token(), self.snapshot.read().unwrap().account.clone())
                        {
                            *self.credit_baseline.lock().unwrap() = Some(CreditBaseline {
                                account: auth::account_identity(&resolved.token),
                                remaining_credits: account.remaining_credits,
                                remaining_usd: account.remaining_usd,
                                credit_usd: account.credit_usd,
                            });
                        }
                        self.log(
                            LogLevel::Info,
                            if config.pause_on_credit_drop {
                                "Credit guard enabled: router pauses if credits drop."
                            } else {
                                "Credit guard disabled."
                            },
                        );
                    }
                    Err(error) => self.log(LogLevel::Error, error),
                }
            }
            Command::SetDiscordWebhook(raw) => {
                let validated = match config::validate_discord_webhook(&raw) {
                    Ok(url) => url,
                    Err(error) => {
                        self.log(LogLevel::Error, error);
                        return;
                    }
                };
                match self.update_config(|config| config.discord_webhook_url = validated.clone()) {
                    Ok(_) => {
                        self.log(
                            LogLevel::Info,
                            if validated.is_empty() {
                                "Discord webhook cleared."
                            } else {
                                "Discord webhook saved."
                            },
                        );
                    }
                    Err(error) => self.log(LogLevel::Error, error),
                }
            }
            Command::TestDiscordWebhook => {
                let webhook = self.config_snapshot().discord_webhook_url;
                if webhook.trim().is_empty() {
                    self.log(LogLevel::Warn, "Set and save a Discord webhook URL first.");
                    return;
                }
                let client = self.no_redirect_http.clone();
                let snapshot = self.snapshot.clone();
                let notify = self.notify.clone();
                let handle = self
                    .snapshot
                    .read()
                    .unwrap()
                    .account
                    .as_ref()
                    .map(|a| a.handle.clone())
                    .unwrap_or_else(|| "not signed in".to_string());
                tokio::spawn(async move {
                    let payload = serde_json::json!({
                        "username": "Freepi Router",
                        "embeds": [{
                            "title": "Freepi Router webhook test",
                            "color": 6402031,
                            "description": format!("Discord notifications are connected for account `@{handle}`."),
                        }]
                    });
                    match send_discord_webhook(&client, &webhook, payload).await {
                        Ok(()) => append_log(
                            &snapshot,
                            &notify,
                            LogLevel::Info,
                            "Discord test message sent.".to_string(),
                        ),
                        Err(error) => append_log(
                            &snapshot,
                            &notify,
                            LogLevel::Warn,
                            format!("Discord test failed: {error}"),
                        ),
                    }
                });
            }
            Command::ResumeCreditGuard => {
                *self.credit_pause.lock().unwrap() = None;
                self.publish(|snapshot| snapshot.credit_pause = None);
                self.log(LogLevel::Info, "Credit guard resumed.");
                let runtime = self.clone();
                tokio::spawn(async move {
                    runtime.refresh_me().await;
                });
            }
            Command::SetVisible(visible) => {
                let previous = self.visible.swap(visible, Ordering::SeqCst);
                if previous != visible {
                    if visible {
                        self.log(LogLevel::Info, "Window visible: ad refresh resumed.");
                        self.wake_ad_loop();
                    } else {
                        self.log(LogLevel::Info, "Window hidden: ad refresh paused.");
                    }
                }
            }
        }
    }

    // --- FreePi web connect & GitHub device sign-in -----------------------

    /// Validate `token` and put it in the pool. Returns the new account id.
    fn add_account_checked(&self, label: &str, token: &str) -> Result<String, String> {
        let token = token.trim().to_string();
        let label = label.trim().to_string();
        let config = self.config_snapshot();
        if token.is_empty() {
            return Err("Paste a FreePi token to add an account.".to_string());
        }
        if !auth::token_matches_origin(&token, &config.base_url) {
            return Err(
                "That token was issued by another FreePi server than the one in Settings; not added."
                    .to_string(),
            );
        }
        let identity = auth::account_identity(&token);
        let duplicate = config
            .accounts
            .iter()
            .any(|a| a.token == token || auth::account_identity(&a.token) == identity)
            || self
                .primary_ctx()
                .is_some_and(|p| auth::account_identity(&p.token) == identity);
        if duplicate {
            return Err(DUPLICATE_ACCOUNT.to_string());
        }
        let updated = self.update_config(|config| {
            config.accounts.push(config::AccountConfig {
                label,
                token: token.clone(),
                ..Default::default()
            });
            config.auto_switch = true;
        })?;
        Ok(updated
            .accounts
            .iter()
            .find(|a| a.token == token)
            .map(|a| a.id.clone())
            .unwrap_or_default())
    }

    fn set_pool_notice(&self, notice: Option<String>) {
        self.publish(|snapshot| snapshot.pool_notice = notice);
    }

    fn add_account(self: &Arc<Self>, label: String, token: String) {
        self.set_pool_notice(None);
        match self.add_account_checked(&label, &token) {
            Ok(_) => {
                self.log(LogLevel::Info, "Account added to the pool.");
                let runtime = self.clone();
                tokio::spawn(async move {
                    runtime.label_unnamed_accounts().await;
                    if runtime.auto_ad() {
                        runtime.refresh_ad("launch").await;
                    }
                });
            }
            Err(error) => {
                self.set_pool_notice(Some(error.clone()));
                self.log(LogLevel::Warn, error);
            }
        }
    }

    /// Credits and plan of every extra account, for the account views.
    async fn refresh_extra_infos(&self) {
        let base_url = self.base_url();
        for ctx in self.extra_ctxs() {
            let response = self
                .http
                .get(format!("{base_url}/me"))
                .bearer_auth(&ctx.token)
                .timeout(Duration::from_secs(12))
                .send()
                .await;
            let Ok(response) = response else { continue };
            if response.status() == reqwest::StatusCode::UNAUTHORIZED {
                self.pool.start_cooldown(
                    &ctx.id,
                    Duration::from_secs(config::REJECTED_COOLDOWN_SECS),
                    CooldownKind::Rejected,
                    "HTTP 401",
                );
                self.pool_cooling.store(true, Ordering::SeqCst);
                self.publish_pool();
                continue;
            }
            if !response.status().is_success() {
                continue;
            }
            let Ok(value) = response.json::<Value>().await else {
                continue;
            };
            let info = parse_account(&value, ctx.source);
            self.publish(|snapshot| set_info(snapshot, &ctx.id, Some(info)));
        }
        let ids: Vec<String> = self.extra_ctxs().into_iter().map(|c| c.id).collect();
        self.publish(|snapshot| {
            snapshot
                .infos
                .retain(|(id, _)| id == PRIMARY_ACCOUNT_ID || ids.contains(id));
        });
    }

    /// Accounts added without a label are named after their FreePi handle.
    async fn label_unnamed_accounts(&self) {
        let config = self.config_snapshot();
        for account in config.accounts.iter().filter(|a| a.label == a.id) {
            let Ok(response) = self
                .http
                .get(format!("{}/me", config.base_url))
                .bearer_auth(&account.token)
                .timeout(Duration::from_secs(12))
                .send()
                .await
            else {
                continue;
            };
            let Ok(value) = response.json::<Value>().await else {
                continue;
            };
            let handle = parse_account(&value, TokenSource::App).handle;
            let handle = handle.trim().trim_start_matches('@').to_string();
            if handle.is_empty() {
                continue;
            }
            let (id, token) = (account.id.clone(), account.token.clone());
            let wanted = format!("@{handle}");
            let primary_handle = self
                .snapshot
                .read()
                .unwrap()
                .account
                .as_ref()
                .map(|a| format!("@{}", a.handle.trim().trim_start_matches('@')));
            let same_user = primary_handle.as_deref() == Some(wanted.as_str())
                || config
                    .accounts
                    .iter()
                    .any(|other| other.id != id && other.label == wanted);
            if same_user {
                let _ = self.update_config(|config| config.accounts.retain(|a| a.id != id));
                let message = format!("{wanted} is already in the pool; skipped.");
                self.set_pool_notice(Some(message.clone()));
                self.log(LogLevel::Warn, message);
                continue;
            }
            let _ = self.update_config(|config| {
                if let Some(entry) = config
                    .accounts
                    .iter_mut()
                    .find(|a| a.id == id && a.token == token)
                {
                    entry.label = format!("@{handle}");
                }
            });
        }
    }

    fn begin_login_flow(
        self: &Arc<Self>,
        method: LoginMethod,
        auto_fallback: bool,
        replace_active: bool,
    ) {
        let generation = {
            let _commit = self.login_commit.lock().unwrap();
            if !replace_active
                && self
                    .login_active
                    .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
                    .is_err()
            {
                return;
            }
            self.login_active.store(true, Ordering::SeqCst);
            self.login_generation.fetch_add(1, Ordering::SeqCst) + 1
        };
        self.publish(|snapshot| snapshot.login = Some(LoginState::starting(method)));
        let runtime = self.clone();
        tokio::spawn(async move {
            runtime.run_login(generation, method, auto_fallback).await;
        });
    }

    async fn run_login(self: Arc<Self>, generation: u64, method: LoginMethod, auto_fallback: bool) {
        let result = self.login_inner(generation, method, auto_fallback).await;
        if self.login_generation.load(Ordering::SeqCst) != generation {
            return;
        }
        self.login_active.store(false, Ordering::SeqCst);
        match result {
            Ok(()) => {
                let added = self.login_adds_account.swap(false, Ordering::SeqCst);
                self.publish(|snapshot| snapshot.login = None);
                if added {
                    let before = self.config_snapshot().accounts.len();
                    self.label_unnamed_accounts().await;
                    if self.config_snapshot().accounts.len() >= before
                        && self.snapshot.read().unwrap().pool_notice.is_none()
                    {
                        self.log(LogLevel::Info, "Account added to the pool.");
                    }
                } else {
                    self.log(LogLevel::Info, "Signed in to FreePi.");
                }
                *self.last_me_attempt.lock().unwrap() = None;
                *self.last_ad_attempt.lock().unwrap() = None;
                let runtime = self.clone();
                tokio::spawn(async move {
                    runtime.refresh_me().await;
                    runtime.refresh_meta().await;
                    if runtime.auto_ad() {
                        runtime.refresh_ad("launch").await;
                    }
                    runtime.wake_ad_loop();
                });
            }
            Err(error) => {
                self.publish(|snapshot| match snapshot.login.as_mut() {
                    Some(login) => {
                        login.waiting = false;
                        login.error = Some(error.clone());
                    }
                    None => snapshot.login = Some(LoginState::failed(method, error.clone())),
                });
                self.log(LogLevel::Error, format!("Sign-in failed: {error}"));
            }
        }
    }

    async fn login_inner(
        &self,
        generation: u64,
        method: LoginMethod,
        auto_fallback: bool,
    ) -> Result<(), String> {
        match method {
            LoginMethod::WebConnect => {
                let config = self.config_snapshot();
                let base = config.base_url.clone();
                let client = self.http.clone();
                match auth::start_connect(&client, &base).await {
                    Ok(connect) => self.connect_login_inner(generation, &base, connect).await,
                    Err(ConnectStartError::Terminal(err)) => Err(err),
                    Err(ConnectStartError::Fallback(reason)) if auto_fallback => {
                        self.log(
                            LogLevel::Info,
                            format!(
                                "Browser sign-in unavailable ({reason}); using GitHub device code."
                            ),
                        );
                        self.publish(|snapshot| {
                            snapshot.login = Some(LoginState::starting(LoginMethod::GitHubDevice));
                        });
                        self.device_login_inner(generation).await
                    }
                    Err(ConnectStartError::Fallback(err)) => Err(err),
                }
            }
            LoginMethod::GitHubDevice => self.device_login_inner(generation).await,
        }
    }

    fn open_login_browser(&self, url: &str) {
        if auth::safe_browser_url(url).is_none() {
            return;
        }
        #[cfg(test)]
        self.opened_urls.lock().unwrap().push(url.to_string());
        if !self.suppress_browser_open
            && let Err(error) = open::that_detached(url)
        {
            self.log(
                LogLevel::Warn,
                format!(
                    "Could not open a browser automatically: {error}. Use the link in the app."
                ),
            );
        }
    }

    async fn connect_login_inner(
        &self,
        generation: u64,
        base: &str,
        connect: auth::ConnectStart,
    ) -> Result<(), String> {
        if self.login_generation.load(Ordering::SeqCst) != generation {
            return Ok(());
        }
        let expires = connect.expires_in.max(60);
        self.publish(|snapshot| {
            snapshot.login = Some(LoginState {
                method: LoginMethod::WebConnect,
                user_code: connect.confirm_code.clone(),
                browser_url: connect.connect_url.clone(),
                expires_in: Some(expires),
                waiting: true,
                error: None,
            });
        });
        self.log(
            LogLevel::Info,
            format!(
                "FreePi sign-in code {} · check the browser page matches and click Connect.",
                connect.confirm_code
            ),
        );
        self.open_login_browser(&connect.connect_url);

        self.poll_login_loop(
            generation,
            base,
            expires,
            connect.interval,
            Some(Duration::from_secs(10 * 60)),
            || {
                let client = self.http.clone();
                let base = base.to_string();
                let session_id = connect.session_id.clone();
                let poll_secret = connect.poll_secret.clone();
                async move { auth::poll_connect(&client, &base, &session_id, &poll_secret).await }
            },
        )
        .await
    }

    async fn device_login_inner(&self, generation: u64) -> Result<(), String> {
        let config = self.config_snapshot();
        let base = config.base_url.clone();
        let client = self.http.clone();

        let device = auth::start_device(&client, &base).await?;
        if self.login_generation.load(Ordering::SeqCst) != generation {
            return Ok(());
        }
        let browser_url = device.browser_url();
        let expires = device.expires_in.unwrap_or(900).max(60);
        self.publish(|snapshot| {
            snapshot.login = Some(LoginState {
                method: LoginMethod::GitHubDevice,
                user_code: device.user_code.clone(),
                browser_url: browser_url.clone(),
                expires_in: Some(expires),
                waiting: true,
                error: None,
            });
        });
        self.log(
            LogLevel::Info,
            format!(
                "GitHub sign-in code {} · open {}. The code expires in about {} minutes.",
                device.user_code,
                device.verification_uri,
                expires.div_ceil(60)
            ),
        );
        self.open_login_browser(&browser_url);

        if self.login_generation.load(Ordering::SeqCst) != generation {
            return Ok(());
        }
        auth::submit_consent(&client, &base, &device.session_id).await?;

        self.poll_login_loop(generation, &base, expires, device.interval, None, || {
            let client = self.http.clone();
            let base = base.clone();
            let session_id = device.session_id.clone();
            let poll_secret = device.poll_secret.clone();
            async move { auth::poll_token(&client, &base, &session_id, poll_secret.as_deref()).await }
        })
        .await
    }

    async fn poll_login_loop<F, Fut>(
        &self,
        generation: u64,
        base: &str,
        expires: u64,
        initial_interval: u64,
        slow_after: Option<Duration>,
        mut poll_once: F,
    ) -> Result<(), String>
    where
        F: FnMut() -> Fut,
        Fut: std::future::Future<Output = Result<TokenPoll, PollFailure>>,
    {
        let started_at = Instant::now();
        let deadline = started_at + Duration::from_secs(expires);
        let mut interval = initial_interval.clamp(1, 30);
        let mut transient_failures = 0u32;
        loop {
            if self.login_generation.load(Ordering::SeqCst) != generation {
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err("The sign-in code expired. Start sign-in again.".to_string());
            }
            if let Some(threshold) = slow_after
                && started_at.elapsed() >= threshold
            {
                interval = interval.max(10);
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            let wait = Duration::from_secs(interval).min(remaining);
            tokio::time::sleep(wait).await;
            if self.login_generation.load(Ordering::SeqCst) != generation {
                return Ok(());
            }
            match poll_once().await {
                Ok(TokenPoll::Pending { retry_after }) => {
                    transient_failures = 0;
                    if let Some(seconds) = retry_after {
                        interval = interval.max(seconds.clamp(1, 60));
                    }
                }
                Ok(TokenPoll::Token(token)) => {
                    let _commit = self.login_commit.lock().unwrap();
                    if self.login_generation.load(Ordering::SeqCst) != generation {
                        return Ok(());
                    }
                    if self.login_adds_account.load(Ordering::SeqCst) {
                        return match self.add_account_checked("", &token) {
                            Err(error) if error == DUPLICATE_ACCOUNT => {
                                self.set_pool_notice(Some(error.clone()));
                                self.log(LogLevel::Warn, error);
                                Ok(())
                            }
                            other => other.map(|_| ()),
                        };
                    }
                    let issuer = auth::origin(base);
                    self.update_config(|config| {
                        config.token = token.clone();
                        config.token_issuer = issuer;
                        config.signed_out = false;
                    })?;
                    self.ensure_session_for_token(&token);
                    return Ok(());
                }
                Err(PollFailure::Transient(error)) => {
                    transient_failures += 1;
                    if transient_failures >= 5 {
                        return Err(error);
                    }
                    interval = interval.max(5);
                }
                Err(PollFailure::Terminal(error)) => {
                    return Err(error);
                }
            }
        }
    }

    fn evaluate_credit_guard(&self, token: &str, account: &AccountInfo) {
        let identity = auth::account_identity(token);
        let pause_enabled = self.pause_on_credit_drop();
        let mut baseline_guard = self.credit_baseline.lock().unwrap();

        let drop_detail = match baseline_guard.as_ref() {
            Some(prev) if prev.account == identity => detect_credit_drop(prev, account),
            _ => None,
        };

        let next_baseline = CreditBaseline {
            account: identity,
            remaining_credits: account.remaining_credits,
            remaining_usd: account.remaining_usd,
            credit_usd: account.credit_usd,
        };

        if let Some(detail) = drop_detail
            && pause_enabled
            && self.credit_pause.lock().unwrap().is_none()
        {
            let handle = account.handle.trim().trim_start_matches('@');
            let reason = format!("@{handle}: {detail}");
            *baseline_guard = Some(next_baseline);
            drop(baseline_guard);

            let pause = CreditPauseState {
                reason: reason.clone(),
            };
            *self.credit_pause.lock().unwrap() = Some(pause.clone());
            self.publish(|snapshot| snapshot.credit_pause = Some(pause));
            self.log(
                LogLevel::Warn,
                format!("Credit guard paused router: {reason}."),
            );

            let webhook = self.config_snapshot().discord_webhook_url;
            if !webhook.trim().is_empty() {
                let client = self.no_redirect_http.clone();
                let snapshot = self.snapshot.clone();
                let notify = self.notify.clone();
                let last_req = self
                    .last_completion
                    .lock()
                    .unwrap()
                    .clone()
                    .unwrap_or_else(|| "Unknown / external".to_string());
                let remaining_line = match (account.remaining_credits, account.allowance_credits) {
                    (Some(left), Some(cap)) => {
                        format!("{left} / {cap} (${:.2})", account.remaining_usd)
                    }
                    (Some(left), None) => format!("{left} (${:.2})", account.remaining_usd),
                    (None, _) => format!("${:.2}", account.remaining_usd),
                };
                let wallet_line = format!("${:.2}", account.credit_usd);
                let payload = serde_json::json!({
                    "username": "Freepi Router",
                    "embeds": [{
                        "title": "FreePi credits dropped — Router paused",
                        "color": 15158332,
                        "description": format!("{reason}\nRouter forwarding is paused until you resume in Freepi Router."),
                        "fields": [
                            { "name": "Remaining today", "value": remaining_line, "inline": true },
                            { "name": "Credit wallet", "value": wallet_line, "inline": true },
                            { "name": "Last request", "value": last_req, "inline": false },
                        ]
                    }]
                });
                tokio::spawn(async move {
                    match send_discord_webhook(&client, &webhook, payload).await {
                        Ok(()) => append_log(
                            &snapshot,
                            &notify,
                            LogLevel::Info,
                            "Sent Discord credit-drop alert.".to_string(),
                        ),
                        Err(error) => append_log(
                            &snapshot,
                            &notify,
                            LogLevel::Warn,
                            format!("Discord alert failed: {error}"),
                        ),
                    }
                });
            }
            return;
        }

        if self.credit_pause.lock().unwrap().is_none() {
            *baseline_guard = Some(next_baseline);
        }
    }
}

fn detect_credit_drop(prev: &CreditBaseline, cur: &AccountInfo) -> Option<String> {
    if let (Some(before), Some(after)) = (prev.remaining_credits, cur.remaining_credits) {
        if after < before {
            return Some(format!(
                "Daily credits dropped from {before} to {after} (-{})",
                before - after
            ));
        }
    } else if cur.remaining_usd + 1e-6 < prev.remaining_usd {
        return Some(format!(
            "Daily balance dropped from ${:.4} to ${:.4} (-${:.4})",
            prev.remaining_usd,
            cur.remaining_usd,
            prev.remaining_usd - cur.remaining_usd
        ));
    }
    if cur.credit_usd + 1e-6 < prev.credit_usd {
        return Some(format!(
            "Credit wallet dropped from ${:.4} to ${:.4} (-${:.4})",
            prev.credit_usd,
            cur.credit_usd,
            prev.credit_usd - cur.credit_usd
        ));
    }
    None
}

fn append_log(
    snapshot_lock: &RwLock<Snapshot>,
    notify: &Sender<()>,
    level: LogLevel,
    message: String,
) {
    let entry = LogEntry {
        time: Local::now().format("%H:%M:%S").to_string(),
        level,
        message,
    };
    {
        let mut snapshot = snapshot_lock.write().unwrap();
        snapshot.logs.push(entry);
        if snapshot.logs.len() > 300 {
            let excess = snapshot.logs.len() - 300;
            snapshot.logs.drain(0..excess);
        }
    }
    let _ = notify.try_send(());
}

async fn send_discord_webhook(
    client: &reqwest::Client,
    webhook_url: &str,
    payload: Value,
) -> Result<(), String> {
    let response = client
        .post(webhook_url)
        .timeout(Duration::from_secs(10))
        .json(&payload)
        .send()
        .await
        .map_err(|error| format!("Could not reach Discord: {error}"))?;
    if !response.status().is_success() {
        return Err(format!("HTTP {}", response.status()));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Background tasks and helpers
// ---------------------------------------------------------------------------

async fn tick_loop(runtime: Arc<Runtime>) {
    loop {
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_secs(2)) => {}
            _ = runtime.ad_wakeup.notified() => {}
        }
        runtime.tick().await;
    }
}

fn set_info(snapshot: &mut Snapshot, id: &str, info: Option<AccountInfo>) {
    snapshot.infos.retain(|(known, _)| known != id);
    if let Some(info) = info {
        snapshot.infos.push((id.to_string(), info));
    }
}

fn file_stamp(path: &Path) -> Option<SystemTime> {
    std::fs::metadata(path).ok()?.modified().ok()
}

/// Keeps the extra listeners from `config.listeners` bound. A port that cannot
/// be bound is retried every few seconds and reported in the snapshot.
async fn listener_supervisor(runtime: Arc<Runtime>) {
    use std::collections::HashMap;
    let mut running: HashMap<u16, (Option<String>, tokio::task::JoinHandle<()>)> = HashMap::new();
    loop {
        let desired = runtime.config_snapshot().listeners;

        let stale: Vec<u16> = running
            .iter()
            .filter(|(port, (account, handle))| {
                handle.is_finished()
                    || !desired
                        .iter()
                        .any(|want| want.port == **port && &want.account == account)
            })
            .map(|(port, _)| *port)
            .collect();
        for port in stale {
            if let Some((_, handle)) = running.remove(&port) {
                handle.abort();
                let _ = handle.await;
            }
        }

        let mut changed = false;
        for want in &desired {
            if running.contains_key(&want.port) {
                if runtime
                    .listener_errors
                    .lock()
                    .unwrap()
                    .remove(&want.port)
                    .is_some()
                {
                    changed = true;
                }
                continue;
            }
            let address = SocketAddr::from(([127, 0, 0, 1], want.port));
            match TcpListener::bind(address).await {
                Ok(listener) => {
                    let scope = match &want.account {
                        Some(id) => Scope::Account(id.clone()),
                        None => Scope::Pool,
                    };
                    let label = match &want.account {
                        Some(id) => format!("pinned to {id}"),
                        None => "pool".to_string(),
                    };
                    let app = proxy::router(runtime.clone(), scope);
                    let task_runtime = runtime.clone();
                    let port = want.port;
                    let handle = tokio::spawn(async move {
                        if let Err(error) = axum::serve(listener, app).await {
                            task_runtime
                                .log(LogLevel::Error, format!("Port {port} stopped: {error}"));
                        }
                    });
                    running.insert(want.port, (want.account.clone(), handle));
                    runtime.listener_errors.lock().unwrap().remove(&want.port);
                    runtime.log(
                        LogLevel::Info,
                        format!("Also listening on http://127.0.0.1:{} ({label})", want.port),
                    );
                    changed = true;
                }
                Err(error) => {
                    let message = format!("127.0.0.1:{}: {error}", want.port);
                    let previous = runtime
                        .listener_errors
                        .lock()
                        .unwrap()
                        .insert(want.port, message.clone());
                    if previous.as_deref() != Some(message.as_str()) {
                        runtime.log(LogLevel::Error, format!("Could not listen on {message}"));
                        changed = true;
                    }
                }
            }
        }
        if changed {
            runtime.publish_pool();
        }

        tokio::select! {
            _ = runtime.listeners_changed.notified() => {}
            _ = tokio::time::sleep(Duration::from_secs(10)) => {}
        }
    }
}

async fn server_supervisor(runtime: Arc<Runtime>, mut port_rx: watch::Receiver<u16>) {
    let mut port = *port_rx.borrow_and_update();
    loop {
        let address = SocketAddr::from(([127, 0, 0, 1], port));
        match TcpListener::bind(address).await {
            Ok(listener) => {
                runtime.publish(|snapshot| snapshot.server = ServerStatus::Running(port));
                runtime.log(
                    LogLevel::Info,
                    format!("Router listening on http://127.0.0.1:{port}"),
                );
                let app = proxy::router(runtime.clone(), Scope::Pool);
                tokio::select! {
                    result = axum::serve(listener, app) => {
                        if let Err(error) = result {
                            let message = error.to_string();
                            runtime.publish(|snapshot| snapshot.server = ServerStatus::Error(message.clone()));
                            runtime.log(LogLevel::Error, format!("Router stopped: {error}"));
                        }
                        // If the server ended unexpectedly, wait for a port
                        // change; the port field's Apply control also acts as
                        // the retry path for the same port.
                        if port_rx.changed().await.is_err() {
                            break;
                        }
                        port = *port_rx.borrow_and_update();
                    }
                    changed = port_rx.changed() => {
                        if changed.is_err() {
                            break;
                        }
                        port = *port_rx.borrow_and_update();
                        runtime.publish(|snapshot| snapshot.server = ServerStatus::Starting);
                        runtime.log(
                            LogLevel::Info,
                            format!("Applying router port {port}; restarting the local listener…"),
                        );
                    }
                }
            }
            Err(error) => {
                let message = format!("127.0.0.1:{port}: {error}");
                runtime.publish(|snapshot| snapshot.server = ServerStatus::Error(message));
                runtime.log(
                    LogLevel::Error,
                    format!("Could not listen on 127.0.0.1:{port}: {error}"),
                );
                if port_rx.changed().await.is_err() {
                    break;
                }
                port = *port_rx.borrow_and_update();
                runtime.publish(|snapshot| snapshot.server = ServerStatus::Starting);
            }
        }
    }
}

async fn fetch_meta(
    client: &reqwest::Client,
    base_url: &str,
    token: Option<&str>,
) -> Result<Meta, String> {
    let url = format!("{}/client-version", base_url.trim_end_matches('/'));
    let mut request = client.get(url).timeout(Duration::from_secs(10));
    if let Some(token) = token {
        request = request.bearer_auth(token);
    }
    let response = request
        .send()
        .await
        .map_err(|error| format!("Could not reach FreePi: {error}"))?;
    let status = response.status();
    if !status.is_success() {
        return Err(format!("FreePi /client-version returned HTTP {status}."));
    }
    let payload: Value = response
        .json()
        .await
        .map_err(|error| format!("FreePi returned an unexpected catalog: {error}"))?;

    let version = payload
        .get("latest")
        .and_then(Value::as_str)
        .or_else(|| payload.get("min").and_then(Value::as_str))
        .filter(|value| !value.is_empty())
        .unwrap_or(FALLBACK_CLIENT_VERSION)
        .to_string();
    let created = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0);
    let default_model = payload
        .get("default_model")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_string);

    let mut models = Vec::new();
    let mut models_json = Vec::new();
    if let Some(entries) = payload.get("models").and_then(Value::as_array) {
        for entry in entries {
            let Some(id) = entry
                .get("id")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
            else {
                continue;
            };
            let name = entry
                .get("display_name")
                .and_then(Value::as_str)
                .or_else(|| entry.get("name").and_then(Value::as_str))
                .unwrap_or(id)
                .to_string();
            models.push(ModelInfo {
                id: id.to_string(),
                name,
                access: entry
                    .get("access")
                    .and_then(Value::as_str)
                    .map(str::to_string),
                free: entry.get("free").and_then(Value::as_bool).unwrap_or(false),
                unavailable: entry
                    .get("unavailable")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                tier: entry
                    .get("tier")
                    .and_then(Value::as_str)
                    .map(str::to_string),
            });
            models_json.push(serde_json::json!({
                "id": id,
                "object": "model",
                "created": created,
                "owned_by": "freepi",
            }));
        }
    }

    let default_model = default_model.or_else(|| models.first().map(|model| model.id.clone()));

    // Older servers may expose only `model`/`default_model` without a catalog.
    if models.is_empty()
        && let Some(id) = default_model.clone()
    {
        let name = payload
            .get("model")
            .and_then(Value::as_str)
            .unwrap_or(&id)
            .to_string();
        models.push(ModelInfo {
            id: id.clone(),
            name,
            access: None,
            free: false,
            unavailable: false,
            tier: None,
        });
        models_json.push(serde_json::json!({
            "id": id,
            "object": "model",
            "created": created,
            "owned_by": "freepi",
        }));
    }

    Ok(Meta {
        fetched: Instant::now(),
        version,
        default_model,
        models,
        models_json,
    })
}

fn parse_account(value: &Value, source: TokenSource) -> AccountInfo {
    let _ = source;
    let text = |key: &str| {
        value
            .get(key)
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_default()
    };
    let number = |key: &str| value.get(key).and_then(Value::as_f64).unwrap_or(0.0);
    let optional_number = |key: &str| value.get(key).and_then(Value::as_u64);
    let handle = text("handle");
    AccountInfo {
        handle: if handle.is_empty() {
            "FreePi account".to_string()
        } else {
            handle
        },
        tier: text("tier"),
        guest: value.get("guest").and_then(Value::as_bool).unwrap_or(false),
        remaining_usd: number("remaining_usd_today"),
        cap_usd: number("cap_usd_today"),
        credit_usd: number("credit_usd"),
        remaining_credits: optional_number("remaining_credits_today"),
        allowance_credits: optional_number("allowance_credits"),
        notice: value
            .get("notice")
            .and_then(Value::as_str)
            .map(str::to_string),
    }
}

pub fn format_interval(seconds: u64) -> String {
    if seconds >= 3600 && seconds.is_multiple_of(3600) {
        format!("{}h", seconds / 3600)
    } else if seconds >= 60 && seconds.is_multiple_of(60) {
        format!("{}m", seconds / 60)
    } else {
        format!("{seconds}s")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        Router,
        body::Body,
        extract::State,
        http::{HeaderMap, StatusCode},
        response::{IntoResponse, Response},
        routing::{get, post},
    };
    use std::sync::atomic::{AtomicBool, AtomicUsize};
    use tempfile::TempDir;

    #[derive(Clone, Debug)]
    struct SeenRequest {
        authorization: String,
        ad_context: String,
        session: String,
        version: String,
        turn_id: String,
        ad_token: String,
    }

    type LimitedTokens = std::collections::HashMap<String, (StatusCode, Option<String>)>;

    #[derive(Clone)]
    struct Fake {
        seen: Arc<StdMutex<Vec<SeenRequest>>>,
        require_ad: Arc<AtomicBool>,
        ad_requests: Arc<AtomicUsize>,
        ad_turn_id: Arc<StdMutex<Option<String>>>,
        impressions: Arc<AtomicUsize>,
        me_unauthorized: Arc<AtomicBool>,
        remaining_credits: Arc<AtomicU64>,
        discord_payloads: Arc<StdMutex<Vec<Value>>>,
        connect_starts: Arc<AtomicUsize>,
        connect_polls: Arc<AtomicUsize>,
        connect_start_status: StatusCode,
        connect_poll_denied: Arc<AtomicBool>,
        connect_consent_version: Arc<StdMutex<Option<String>>>,
        connect_poll_secret: Arc<StdMutex<Option<String>>>,
        device_starts: Arc<AtomicUsize>,
        token_polls: Arc<AtomicUsize>,
        consent_version: Arc<StdMutex<Option<String>>>,
        truncate_stream: Arc<AtomicBool>,
        forbid_image_input: Arc<AtomicBool>,
        chat_error: Arc<StdMutex<Option<(StatusCode, Value)>>>,
        logout_calls: Arc<AtomicUsize>,
        logout_auth: Arc<StdMutex<Option<String>>>,
        /// Bearer token -> (status, Retry-After) answered before anything else.
        limited: Arc<StdMutex<LimitedTokens>>,
    }

    impl Fake {
        fn new() -> Self {
            Self {
                seen: Arc::new(StdMutex::new(Vec::new())),
                require_ad: Arc::new(AtomicBool::new(false)),
                ad_requests: Arc::new(AtomicUsize::new(0)),
                ad_turn_id: Arc::new(StdMutex::new(None)),
                impressions: Arc::new(AtomicUsize::new(0)),
                me_unauthorized: Arc::new(AtomicBool::new(false)),
                remaining_credits: Arc::new(AtomicU64::new(4000)),
                discord_payloads: Arc::new(StdMutex::new(Vec::new())),
                connect_starts: Arc::new(AtomicUsize::new(0)),
                connect_polls: Arc::new(AtomicUsize::new(0)),
                connect_start_status: StatusCode::OK,
                connect_poll_denied: Arc::new(AtomicBool::new(false)),
                connect_consent_version: Arc::new(StdMutex::new(None)),
                connect_poll_secret: Arc::new(StdMutex::new(None)),
                device_starts: Arc::new(AtomicUsize::new(0)),
                token_polls: Arc::new(AtomicUsize::new(0)),
                consent_version: Arc::new(StdMutex::new(None)),
                truncate_stream: Arc::new(AtomicBool::new(false)),
                forbid_image_input: Arc::new(AtomicBool::new(false)),
                chat_error: Arc::new(StdMutex::new(None)),
                logout_calls: Arc::new(AtomicUsize::new(0)),
                logout_auth: Arc::new(StdMutex::new(None)),
                limited: Arc::new(StdMutex::new(std::collections::HashMap::new())),
            }
        }
    }

    fn fake_server(state: Fake) -> Router {
        Router::new()
            .route("/client-version", get(fake_client_version))
            .route("/me", get(fake_me))
            .route("/v1/chat/completions", post(fake_chat))
            .route("/ads/next", get(fake_ads_next))
            .route("/ads/impression", post(fake_impression))
            .route("/session/reset", post(fake_session_reset))
            .route("/auth/connect/start", post(fake_connect_start))
            .route("/auth/connect/poll", post(fake_connect_poll))
            .route("/auth/github/device", post(fake_device_start))
            .route("/auth/consent", post(fake_consent))
            .route("/auth/token", post(fake_token))
            .route("/auth/logout-all", post(fake_logout_all))
            .route("/discord-webhook", post(fake_discord_webhook))
            .with_state(state)
    }

    async fn fake_discord_webhook(
        State(state): State<Fake>,
        axum::Json(body): axum::Json<Value>,
    ) -> StatusCode {
        state.discord_payloads.lock().unwrap().push(body);
        StatusCode::NO_CONTENT
    }

    async fn fake_connect_start(
        State(state): State<Fake>,
        axum::Json(body): axum::Json<Value>,
    ) -> Response {
        state.connect_starts.fetch_add(1, Ordering::SeqCst);
        *state.connect_consent_version.lock().unwrap() = body
            .get("consent_version")
            .and_then(Value::as_str)
            .map(str::to_string);
        if state.connect_start_status != StatusCode::OK {
            return (state.connect_start_status, "not supported").into_response();
        }
        axum::Json(serde_json::json!({
            "session_id": "11111111-1111-4111-8111-111111111111",
            "poll_secret": "fake-connect-secret",
            "token": "T".repeat(43),
            "confirm_code": "K7QM-2XPD",
            "connect_url": "https://freepi.ai/connect#t=test",
            "expires_in": 600,
            "interval": 1
        }))
        .into_response()
    }

    async fn fake_connect_poll(
        State(state): State<Fake>,
        axum::Json(body): axum::Json<Value>,
    ) -> Response {
        let polls = state.connect_polls.fetch_add(1, Ordering::SeqCst);
        *state.connect_poll_secret.lock().unwrap() = body
            .get("poll_secret")
            .and_then(Value::as_str)
            .map(str::to_string);
        if state.connect_poll_denied.load(Ordering::SeqCst) {
            return (
                StatusCode::FORBIDDEN,
                axum::Json(serde_json::json!({ "code": "denied", "message": "cancelled" })),
            )
                .into_response();
        }
        if polls == 0 {
            axum::Json(serde_json::json!({ "status": "pending" })).into_response()
        } else {
            axum::Json(serde_json::json!({ "token": "connect-jwt" })).into_response()
        }
    }

    async fn fake_logout_all(
        State(state): State<Fake>,
        headers: HeaderMap,
    ) -> axum::response::Response {
        state.logout_calls.fetch_add(1, Ordering::SeqCst);
        *state.logout_auth.lock().unwrap() = headers
            .get("authorization")
            .and_then(|value| value.to_str().ok())
            .map(str::to_string);
        StatusCode::NO_CONTENT.into_response()
    }

    async fn fake_device_start(State(state): State<Fake>) -> axum::Json<Value> {
        state.device_starts.fetch_add(1, Ordering::SeqCst);
        axum::Json(serde_json::json!({
            "session_id": "00000000-0000-4000-8000-000000000001",
            "user_code": "FAKE-CODE",
            "verification_uri": "manual",
            "interval": 1,
            "expires_in": 60,
            "poll_secret": "fake-poll-secret"
        }))
    }

    async fn fake_consent(
        State(state): State<Fake>,
        axum::Json(body): axum::Json<Value>,
    ) -> axum::Json<Value> {
        *state.consent_version.lock().unwrap() = body
            .get("consent_version")
            .and_then(Value::as_str)
            .map(str::to_string);
        axum::Json(serde_json::json!({ "ok": true }))
    }

    async fn fake_token(State(state): State<Fake>) -> axum::Json<Value> {
        let polls = state.token_polls.fetch_add(1, Ordering::SeqCst);
        if polls == 0 {
            axum::Json(serde_json::json!({ "status": "pending" }))
        } else {
            axum::Json(serde_json::json!({ "token": "device-jwt" }))
        }
    }

    async fn fake_client_version() -> axum::Json<Value> {
        axum::Json(serde_json::json!({
            "min": "0.6.28",
            "latest": "0.6.28",
            "default_model": "particle",
            "models": [
                { "id": "particle", "name": "Particle", "access": "free" },
                { "id": "deepseek-v4", "name": "DeepSeek V4", "access": "free_unlimited" }
            ]
        }))
    }

    async fn fake_me(State(state): State<Fake>) -> Response {
        if state.me_unauthorized.load(Ordering::SeqCst) {
            return (
                StatusCode::UNAUTHORIZED,
                axum::Json(serde_json::json!({ "code": "unauthorized", "message": "expired" })),
            )
                .into_response();
        }
        let credits = state.remaining_credits.load(Ordering::SeqCst);
        axum::Json(serde_json::json!({
            "handle": "tester",
            "tier": "established",
            "remaining_usd_today": 2.5,
            "cap_usd_today": 5.0,
            "credit_usd": 0.0,
            "remaining_credits_today": credits,
            "allowance_credits": 4000
        }))
        .into_response()
    }

    async fn fake_chat(
        State(state): State<Fake>,
        headers: HeaderMap,
        axum::Json(body): axum::Json<Value>,
    ) -> Response {
        let header = |name: &str| {
            headers
                .get(name)
                .and_then(|value| value.to_str().ok())
                .unwrap_or("")
                .to_string()
        };
        state.seen.lock().unwrap().push(SeenRequest {
            authorization: header("authorization"),
            ad_context: header("x-ad-context"),
            session: header("x-session-id"),
            version: header("x-client-version"),
            turn_id: header("x-turn-id"),
            ad_token: header("x-freepi-ad-token"),
        });

        let bearer = header("authorization")
            .strip_prefix("Bearer ")
            .unwrap_or("")
            .to_string();
        if let Some((status, retry_after)) = state.limited.lock().unwrap().get(&bearer).cloned() {
            let mut response = (
                status,
                axum::Json(serde_json::json!({
                    "error": { "message": "limited", "type": "free_pi_error" }
                })),
            )
                .into_response();
            if let Some(retry_after) = retry_after {
                response
                    .headers_mut()
                    .insert("retry-after", retry_after.parse().unwrap());
            }
            return response;
        }

        if state.require_ad.load(Ordering::SeqCst) && state.impressions.load(Ordering::SeqCst) == 0
        {
            return (
                StatusCode::FORBIDDEN,
                axum::Json(serde_json::json!({
                    "error": { "message": "ads_required", "type": "free_pi_error" }
                })),
            )
                .into_response();
        }
        if let Some((status, error_body)) = state.chat_error.lock().unwrap().clone() {
            return (status, axum::Json(error_body)).into_response();
        }
        if state.forbid_image_input.load(Ordering::SeqCst)
            && body
                .get("messages")
                .and_then(Value::as_array)
                .is_some_and(|msgs| {
                    msgs.iter().any(|m| match m.get("content") {
                        Some(Value::String(s)) => s.to_ascii_lowercase().contains("data:image/"),
                        Some(Value::Array(parts)) => parts.iter().any(|p| {
                            p.get("type").and_then(Value::as_str) == Some("image_url")
                                || p.get("text")
                                    .and_then(Value::as_str)
                                    .is_some_and(|t| t.to_ascii_lowercase().contains("data:image/"))
                        }),
                        _ => false,
                    })
                })
        {
            return (
                StatusCode::FORBIDDEN,
                axum::Json(serde_json::json!({
                    "error": {
                        "message": "image input is not available for this account",
                        "type": "free_pi_error",
                        "param": "image_input_not_allowed"
                    }
                })),
            )
                .into_response();
        }

        if body.get("stream").and_then(Value::as_bool).unwrap_or(false) {
            if state.truncate_stream.load(Ordering::SeqCst) {
                let truncated = "data: {\"id\":\"chatcmpl-1\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"half\"},\"finish_reason\":null}]}\n\n";
                return Response::builder()
                    .status(StatusCode::OK)
                    .header("content-type", "text/event-stream")
                    .body(Body::from(truncated))
                    .unwrap();
            }
            let sse = concat!(
                "data: {\"id\":\"chatcmpl-1\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"Hel\"},\"finish_reason\":null}]}\n\n",
                "data: {\"id\":\"chatcmpl-1\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"lo\"},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":5,\"completion_tokens\":2}}\n\n",
                "data: [DONE]\n\n"
            );
            return Response::builder()
                .status(StatusCode::OK)
                .header("content-type", "text/event-stream")
                .body(Body::from(sse))
                .unwrap();
        }

        axum::Json(serde_json::json!({
            "id": "chatcmpl-1",
            "object": "chat.completion",
            "model": "particle",
            "choices": [{
                "index": 0,
                "message": { "role": "assistant", "content": "Hello from fake FreePi" },
                "finish_reason": "stop"
            }],
            "usage": { "prompt_tokens": 5, "completion_tokens": 4, "total_tokens": 9 }
        }))
        .into_response()
    }

    async fn fake_ads_next(State(state): State<Fake>, headers: HeaderMap) -> axum::Json<Value> {
        state.ad_requests.fetch_add(1, Ordering::SeqCst);
        *state.ad_turn_id.lock().unwrap() = headers
            .get("x-turn-id")
            .and_then(|value| value.to_str().ok())
            .map(str::to_string);
        axum::Json(serde_json::json!({
            "ad_id": "ad-1",
            "click_token": "click-1",
            "creative": {
                "headline": "Test ad",
                "body": "A sponsor body",
                "cta": "Open",
                "accent": "#4ADE9E"
            },
            "click_url": "https://example.test/offer",
            "source": "own"
        }))
    }

    async fn fake_impression(State(state): State<Fake>) -> axum::Json<Value> {
        state.impressions.fetch_add(1, Ordering::SeqCst);
        axum::Json(serde_json::json!({ "ok": true }))
    }

    async fn fake_session_reset() -> axum::Json<Value> {
        axum::Json(serde_json::json!({ "released": false }))
    }

    async fn spawn_fake(state: Fake) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let app = fake_server(state);
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        format!("http://{address}")
    }

    struct Proxy {
        base: String,
        runtime: Arc<Runtime>,
        _config_dir: TempDir,
        _events: Receiver<()>,
    }

    async fn spawn_proxy(fake_url: &str) -> Proxy {
        spawn_proxy_with(fake_url, |_| {}).await
    }

    async fn spawn_proxy_with(fake_url: &str, tweak: impl FnOnce(&mut AppConfig)) -> Proxy {
        let config_dir = tempfile::tempdir().unwrap();
        let path = config_dir.path().join("config.json");
        let mut config = AppConfig {
            base_url: fake_url.to_string(),
            api_key: "router-key".to_string(),
            token: "test-jwt".to_string(),
            token_issuer: auth::origin(fake_url),
            auto_ad: true,
            ..Default::default()
        };
        tweak(&mut config);
        config.normalize();
        let snapshot = Arc::new(RwLock::new(Snapshot::initial(&config, &path)));
        let (notify, events) = async_channel::bounded(64);
        let runtime = Arc::new(Runtime::new(config, path, snapshot, notify));
        runtime.visible.store(true, Ordering::SeqCst);

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let app = proxy::router(runtime.clone(), Scope::Pool);
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        Proxy {
            base: format!("http://{address}"),
            runtime,
            _config_dir: config_dir,
            _events: events,
        }
    }

    async fn free_port() -> u16 {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        port
    }

    async fn wait_health(port: u16) -> bool {
        let client = reqwest::Client::new();
        for _ in 0..60 {
            if let Ok(response) = client
                .get(format!("http://127.0.0.1:{port}/health"))
                .send()
                .await
                && response.status().is_success()
            {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        false
    }

    async fn spawn_supervised_proxy(fake_url: &str, port: u16) -> Proxy {
        let config_dir = tempfile::tempdir().unwrap();
        let path = config_dir.path().join("config.json");
        let config = AppConfig {
            port,
            base_url: fake_url.to_string(),
            api_key: "router-key".to_string(),
            token: "test-jwt".to_string(),
            token_issuer: auth::origin(fake_url),
            auto_ad: true,
            ..Default::default()
        };
        let snapshot = Arc::new(RwLock::new(Snapshot::initial(&config, &path)));
        let (notify, events) = async_channel::bounded(64);
        let runtime = Arc::new(Runtime::new(config, path, snapshot, notify));
        runtime.visible.store(true, Ordering::SeqCst);
        let port_rx = runtime.take_port_rx().expect("port receiver");
        tokio::spawn(server_supervisor(runtime.clone(), port_rx));
        Proxy {
            base: format!("http://127.0.0.1:{port}"),
            runtime,
            _config_dir: config_dir,
            _events: events,
        }
    }

    #[tokio::test]
    async fn applying_a_new_port_restarts_the_router() {
        let fake = Fake::new();
        let fake_base = spawn_fake(fake).await;
        let first = free_port().await;
        let mut second = free_port().await;
        while second == first {
            second = free_port().await;
        }
        let proxy = spawn_supervised_proxy(&fake_base, first).await;
        assert!(
            wait_health(first).await,
            "router did not start on first port"
        );

        proxy.runtime.handle_command(Command::SetPort(second));
        assert!(
            wait_health(second).await,
            "router did not move to second port"
        );
        assert_eq!(proxy.runtime.snapshot.read().unwrap().port, second);
    }

    #[tokio::test]
    async fn base_url_can_be_changed_in_app_and_old_state_is_cleared() {
        let fake = Fake::new();
        let fake_base = spawn_fake(fake).await;
        let proxy = spawn_proxy(&fake_base).await;

        proxy
            .runtime
            .handle_command(Command::SetBaseUrl("file:///etc/passwd".into()));
        assert_eq!(proxy.runtime.base_url(), fake_base);

        let next = "http://127.0.0.1:9";
        proxy
            .runtime
            .handle_command(Command::SetBaseUrl(next.into()));
        assert_eq!(proxy.runtime.base_url(), next);
        let snapshot = proxy.runtime.snapshot.read().unwrap();
        assert_eq!(snapshot.base_url, next);
        assert!(snapshot.models.is_empty());
        assert!(snapshot.account.is_none());
    }

    fn chat_body(stream: bool) -> Value {
        serde_json::json!({
            "model": "particle",
            "stream": stream,
            "messages": [{ "role": "user", "content": "hi" }]
        })
    }

    #[tokio::test]
    async fn openai_passthrough_injects_account_token_and_router_key() {
        let fake = Fake::new();
        let base = spawn_fake(fake.clone()).await;
        let proxy = spawn_proxy(&base).await;
        let client = reqwest::Client::new();

        let response = client
            .post(format!("{}/v1/chat/completions", proxy.base))
            .bearer_auth("router-key")
            .json(&chat_body(false))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        let body: Value = response.json().await.unwrap();
        assert_eq!(
            body["choices"][0]["message"]["content"],
            "Hello from fake FreePi"
        );

        {
            let seen = fake.seen.lock().unwrap();
            assert_eq!(seen.len(), 1);
            assert_eq!(seen[0].authorization, "Bearer test-jwt");
            assert_eq!(seen[0].ad_context, "none");
            assert_eq!(seen[0].version, "0.6.28");
            assert!(seen[0].session.starts_with("fpr-"));
        }

        // The client's API key is local-only. A wrong one is rejected.
        let denied = client
            .post(format!("{}/v1/chat/completions", proxy.base))
            .bearer_auth("wrong-key")
            .json(&chat_body(false))
            .send()
            .await
            .unwrap();
        assert_eq!(denied.status(), 401);

        let models = client
            .get(format!("{}/v1/models", proxy.base))
            .bearer_auth("router-key")
            .send()
            .await
            .unwrap();
        assert_eq!(models.status(), 200);
        let models: Value = models.json().await.unwrap();
        assert_eq!(models["object"], "list");
        assert_eq!(models["data"].as_array().unwrap().len(), 2);
        assert_eq!(models["data"][0]["id"], "particle");

        let anthropic_models = client
            .get(format!("{}/v1/models", proxy.base))
            .header("x-api-key", "router-key")
            .header("anthropic-version", "2023-06-01")
            .send()
            .await
            .unwrap();
        assert_eq!(anthropic_models.status(), 200);
        let anthropic_models: Value = anthropic_models.json().await.unwrap();
        assert_eq!(anthropic_models["data"][0]["type"], "model");
        assert_eq!(anthropic_models["data"][0]["id"], "particle");
        assert_eq!(anthropic_models["has_more"], false);
        assert_eq!(anthropic_models["first_id"], "particle");
    }

    #[tokio::test]
    async fn openai_streaming_is_passed_through() {
        let fake = Fake::new();
        let base = spawn_fake(fake.clone()).await;
        let proxy = spawn_proxy(&base).await;
        let client = reqwest::Client::new();
        let response = client
            .post(format!("{}/v1/chat/completions", proxy.base))
            .bearer_auth("router-key")
            .json(&chat_body(true))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        assert!(
            response
                .headers()
                .get("content-type")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .contains("text/event-stream")
        );
        let text = response.text().await.unwrap();
        assert!(text.contains("data: [DONE]"));
        assert!(text.contains("\"content\":\"Hel\""));
    }

    #[tokio::test]
    async fn request_ad_recovery_reuses_a_recent_impression() {
        let fake = Fake::new();
        let base = spawn_fake(fake.clone()).await;
        let proxy = spawn_proxy(&base).await;
        let ctx = proxy.runtime.primary_ctx().unwrap();
        assert!(proxy.runtime.refresh_ad_for_request(&ctx).await);
        assert!(proxy.runtime.refresh_ad_for_request(&ctx).await);
        assert_eq!(fake.ad_requests.load(Ordering::SeqCst), 1);
        assert_eq!(fake.impressions.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn ads_required_refreshes_ad_and_retries_once() {
        let fake = Fake::new();
        fake.require_ad.store(true, Ordering::SeqCst);
        let base = spawn_fake(fake.clone()).await;
        let proxy = spawn_proxy(&base).await;
        let client = reqwest::Client::new();
        let response = client
            .post(format!("{}/v1/chat/completions", proxy.base))
            .bearer_auth("router-key")
            .json(&chat_body(false))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        assert_eq!(fake.seen.lock().unwrap().len(), 2);
        assert_eq!(fake.ad_requests.load(Ordering::SeqCst), 1);
        assert_eq!(fake.impressions.load(Ordering::SeqCst), 1);
        let snapshot = proxy.runtime.snapshot.read().unwrap();
        assert_eq!(snapshot.ad.current.as_ref().unwrap().ad_id, "ad-1");
        assert!(snapshot.ad.last_impression.is_some());
        assert!(snapshot.ad.last_error.is_none());
    }

    #[tokio::test]
    async fn anthropic_messages_translate_json() {
        let fake = Fake::new();
        let base = spawn_fake(fake.clone()).await;
        let proxy = spawn_proxy(&base).await;
        let client = reqwest::Client::new();
        let response = client
            .post(format!("{}/v1/messages", proxy.base))
            .header("x-api-key", "router-key")
            .header("anthropic-version", "2023-06-01")
            .json(&serde_json::json!({
                "model": "particle",
                "max_tokens": 100,
                "system": "Be terse.",
                "messages": [{ "role": "user", "content": "hi" }]
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        let body: Value = response.json().await.unwrap();
        assert_eq!(body["type"], "message");
        assert_eq!(body["role"], "assistant");
        assert_eq!(body["content"][0]["type"], "text");
        assert_eq!(body["content"][0]["text"], "Hello from fake FreePi");
        assert_eq!(body["stop_reason"], "end_turn");
        assert_eq!(body["usage"]["input_tokens"], 5);
        assert_eq!(body["usage"]["output_tokens"], 4);
        assert!(body["id"].as_str().unwrap().starts_with("msg_"));

        let count = client
            .post(format!("{}/v1/messages/count_tokens", proxy.base))
            .header("x-api-key", "router-key")
            .json(&serde_json::json!({
                "model": "particle",
                "messages": [{ "role": "user", "content": "hi" }]
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(count.status(), 200);
        let count: Value = count.json().await.unwrap();
        assert!(count["input_tokens"].as_u64().unwrap() > 0);
    }

    #[tokio::test]
    async fn anthropic_streaming_translates_sse() {
        let fake = Fake::new();
        let base = spawn_fake(fake.clone()).await;
        let proxy = spawn_proxy(&base).await;
        let client = reqwest::Client::new();
        let response = client
            .post(format!("{}/v1/messages", proxy.base))
            .header("x-api-key", "router-key")
            .json(&serde_json::json!({
                "model": "particle",
                "max_tokens": 100,
                "stream": true,
                "messages": [{ "role": "user", "content": "hi" }]
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        assert!(
            response
                .headers()
                .get("content-type")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .contains("text/event-stream")
        );
        let text = response.text().await.unwrap();
        for expected in [
            "event: message_start",
            "event: content_block_start",
            "event: content_block_delta",
            "\"text\":\"Hel\"",
            "\"text\":\"lo\"",
            "event: content_block_stop",
            "event: message_delta",
            "\"stop_reason\":\"end_turn\"",
            "event: message_stop",
        ] {
            assert!(text.contains(expected), "missing {expected} in:\n{text}");
        }
        assert!(!text.contains("[DONE]"));
    }

    #[tokio::test]
    async fn truncated_anthropic_stream_reports_an_error_instead_of_message_stop() {
        let fake = Fake::new();
        fake.truncate_stream.store(true, Ordering::SeqCst);
        let base = spawn_fake(fake.clone()).await;
        let proxy = spawn_proxy(&base).await;
        let client = reqwest::Client::new();
        let response = client
            .post(format!("{}/v1/messages", proxy.base))
            .header("x-api-key", "router-key")
            .json(&serde_json::json!({
                "model": "particle",
                "max_tokens": 100,
                "stream": true,
                "messages": [{ "role": "user", "content": "hi" }]
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        let text = response.text().await.unwrap();
        assert!(text.contains("half"), "missing upstream content: {text}");
        assert!(text.contains("event: error"), "missing error event: {text}");
        assert!(
            !text.contains("event: message_stop"),
            "must not finish cleanly: {text}"
        );
    }

    #[tokio::test]
    async fn web_connect_login_saves_token_without_separate_consent() {
        let fake = Fake::new();
        let base = spawn_fake(fake.clone()).await;
        let proxy = spawn_proxy(&base).await;
        let generation = proxy
            .runtime
            .login_generation
            .fetch_add(1, Ordering::SeqCst)
            + 1;
        proxy.runtime.login_active.store(true, Ordering::SeqCst);
        proxy
            .runtime
            .clone()
            .run_login(generation, LoginMethod::WebConnect, true)
            .await;

        let resolved = proxy.runtime.token().expect("connect token saved");
        assert_eq!(resolved.source, TokenSource::App);
        assert_eq!(resolved.token, "connect-jwt");
        assert_eq!(fake.connect_starts.load(Ordering::SeqCst), 1);
        assert_eq!(fake.connect_polls.load(Ordering::SeqCst), 2);
        assert_eq!(fake.device_starts.load(Ordering::SeqCst), 0);
        assert_eq!(
            fake.connect_consent_version.lock().unwrap().as_deref(),
            Some(config::CONSENT_VERSION)
        );
        assert_eq!(
            fake.connect_poll_secret.lock().unwrap().as_deref(),
            Some("fake-connect-secret")
        );
        assert!(fake.consent_version.lock().unwrap().is_none());
        assert_eq!(
            *proxy.runtime.opened_urls.lock().unwrap(),
            vec!["https://freepi.ai/connect#t=test".to_string()]
        );
        assert!(!proxy.runtime.login_active.load(Ordering::SeqCst));
        let snapshot = proxy.runtime.snapshot.read().unwrap();
        assert!(snapshot.login.is_none());
        assert_eq!(snapshot.token_source, TokenSource::App);
        assert!(!snapshot.signed_out);
    }

    #[tokio::test]
    async fn web_connect_falls_back_to_device_when_connect_endpoint_is_missing() {
        let mut fake = Fake::new();
        fake.connect_start_status = StatusCode::NOT_FOUND;
        let base = spawn_fake(fake.clone()).await;
        let proxy = spawn_proxy(&base).await;
        let generation = proxy
            .runtime
            .login_generation
            .fetch_add(1, Ordering::SeqCst)
            + 1;
        proxy.runtime.login_active.store(true, Ordering::SeqCst);
        proxy
            .runtime
            .clone()
            .run_login(generation, LoginMethod::WebConnect, true)
            .await;

        let resolved = proxy.runtime.token().expect("fallback device token saved");
        assert_eq!(resolved.token, "device-jwt");
        assert_eq!(fake.connect_starts.load(Ordering::SeqCst), 1);
        assert_eq!(fake.device_starts.load(Ordering::SeqCst), 1);
        assert_eq!(fake.token_polls.load(Ordering::SeqCst), 2);
        assert_eq!(
            fake.consent_version.lock().unwrap().as_deref(),
            Some(config::CONSENT_VERSION)
        );
    }

    #[tokio::test]
    async fn web_connect_denied_does_not_fall_back_to_device() {
        let fake = Fake::new();
        fake.connect_poll_denied.store(true, Ordering::SeqCst);
        let base = spawn_fake(fake.clone()).await;
        let proxy = spawn_proxy(&base).await;
        proxy
            .runtime
            .update_config(|c| {
                c.token.clear();
                c.token_issuer = None;
            })
            .unwrap();
        let generation = proxy
            .runtime
            .login_generation
            .fetch_add(1, Ordering::SeqCst)
            + 1;
        proxy.runtime.login_active.store(true, Ordering::SeqCst);
        proxy
            .runtime
            .clone()
            .run_login(generation, LoginMethod::WebConnect, true)
            .await;

        assert!(proxy.runtime.token().is_none());
        assert_eq!(fake.connect_starts.load(Ordering::SeqCst), 1);
        assert_eq!(fake.connect_polls.load(Ordering::SeqCst), 1);
        assert_eq!(fake.device_starts.load(Ordering::SeqCst), 0);
        let snapshot = proxy.runtime.snapshot.read().unwrap();
        let login = snapshot.login.as_ref().expect("failed login state kept");
        assert!(!login.waiting);
        assert!(login.error.as_deref().unwrap_or("").contains("cancelled"));
    }

    #[tokio::test]
    async fn device_login_records_consent_and_saves_token() {
        let fake = Fake::new();
        let base = spawn_fake(fake.clone()).await;
        let proxy = spawn_proxy(&base).await;
        let generation = proxy
            .runtime
            .login_generation
            .fetch_add(1, Ordering::SeqCst)
            + 1;
        proxy.runtime.login_active.store(true, Ordering::SeqCst);
        proxy
            .runtime
            .clone()
            .run_login(generation, LoginMethod::GitHubDevice, false)
            .await;

        let resolved = proxy.runtime.token().expect("device token saved");
        assert_eq!(resolved.source, TokenSource::App);
        assert_eq!(resolved.token, "device-jwt");
        assert_eq!(fake.device_starts.load(Ordering::SeqCst), 1);
        assert_eq!(fake.token_polls.load(Ordering::SeqCst), 2);
        assert_eq!(
            fake.consent_version.lock().unwrap().as_deref(),
            Some(config::CONSENT_VERSION)
        );
        assert!(!proxy.runtime.login_active.load(Ordering::SeqCst));
        let snapshot = proxy.runtime.snapshot.read().unwrap();
        assert!(snapshot.login.is_none());
        assert_eq!(snapshot.token_source, TokenSource::App);
        assert!(!snapshot.signed_out);
    }

    #[tokio::test]
    async fn sign_out_revokes_globally_and_suppresses_ambient_tokens() {
        let fake = Fake::new();
        let base = spawn_fake(fake.clone()).await;
        let proxy = spawn_proxy(&base).await;

        let active = proxy.runtime.begin_sign_out();
        assert!(active.is_some());
        assert!(proxy.runtime.token().is_none());
        {
            let snapshot = proxy.runtime.snapshot.read().unwrap();
            assert!(snapshot.signed_out);
            assert!(snapshot.account.is_none());
            assert!(snapshot.ad.current.is_none());
        }
        proxy.runtime.clone().finish_sign_out(active).await;

        assert_eq!(fake.logout_calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            fake.logout_auth.lock().unwrap().as_deref(),
            Some("Bearer test-jwt")
        );
    }

    #[tokio::test]
    async fn refresh_me_loads_account_from_fake_upstream() {
        let fake = Fake::new();
        let base = spawn_fake(fake.clone()).await;
        let proxy = spawn_proxy(&base).await;
        proxy.runtime.refresh_me().await;
        let snapshot = proxy.runtime.snapshot.read().unwrap();
        let account = snapshot.account.as_ref().expect("account loaded");
        assert_eq!(account.handle, "tester");
        assert_eq!(account.tier, "established");
        assert_eq!(account.remaining_usd, 2.5);
        assert_eq!(snapshot.token_source, TokenSource::App);
        assert!(snapshot.account_error.is_none());
    }

    #[tokio::test]
    async fn ad_token_and_turn_id_are_forwarded_once_to_completion() {
        let fake = Fake::new();
        let base = spawn_fake(fake.clone()).await;
        let proxy = spawn_proxy(&base).await;
        assert!(proxy.runtime.refresh_ad("launch").await);
        let ad_turn_id = fake.ad_turn_id.lock().unwrap().clone().expect("turn id");

        let client = reqwest::Client::new();
        for _ in 0..2 {
            let response = client
                .post(format!("{}/v1/chat/completions", proxy.base))
                .bearer_auth("router-key")
                .json(&serde_json::json!({
                    "model": "particle",
                    "messages": [{ "role": "user", "content": "hi" }]
                }))
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), 200);
        }

        let seen = fake.seen.lock().unwrap();
        assert_eq!(seen.len(), 2);
        assert_eq!(seen[0].turn_id, ad_turn_id);
        assert_eq!(seen[0].ad_token, "click-1");
        assert_eq!(seen[1].turn_id, ad_turn_id);
        assert_eq!(seen[1].ad_token, "");
    }

    #[tokio::test]
    async fn unauthorized_me_clears_rejected_app_token_and_sets_account_error() {
        let fake = Fake::new();
        fake.me_unauthorized.store(true, Ordering::SeqCst);
        let base = spawn_fake(fake).await;
        let proxy = spawn_proxy(&base).await;
        proxy.runtime.refresh_me().await;

        assert!(proxy.runtime.token().is_none());
        let snapshot = proxy.runtime.snapshot.read().unwrap();
        assert_eq!(snapshot.token_source, TokenSource::None);
        assert!(snapshot.account.is_none());
        assert!(
            snapshot
                .account_error
                .as_deref()
                .unwrap_or("")
                .contains("Sign in again")
        );
    }

    #[tokio::test]
    async fn openai_activity_and_errors_appear_in_log() {
        let fake = Fake::new();
        let base = spawn_fake(fake.clone()).await;
        let proxy = spawn_proxy(&base).await;
        let client = reqwest::Client::new();

        let ok = client
            .post(format!("{}/v1/chat/completions", proxy.base))
            .bearer_auth("router-key")
            .json(&serde_json::json!({
                "model": "particle",
                "messages": [{ "role": "user", "content": "hi" }]
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(ok.status(), 200);

        *fake.chat_error.lock().unwrap() = Some((
            StatusCode::FORBIDDEN,
            serde_json::json!({
                "error": {
                    "message": "image input is not available for this account",
                    "type": "free_pi_error",
                    "param": "image_input_not_allowed"
                }
            }),
        ));
        let err = client
            .post(format!("{}/v1/chat/completions", proxy.base))
            .bearer_auth("router-key")
            .json(&serde_json::json!({
                "model": "particle",
                "messages": [{ "role": "user", "content": "see image" }]
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(err.status(), 403);
        let body: Value = err.json().await.unwrap();
        assert_eq!(body["error"]["param"], "image_input_not_allowed");

        let snapshot = proxy.runtime.snapshot.read().unwrap();
        let messages: Vec<&str> = snapshot
            .logs
            .iter()
            .map(|entry| entry.message.as_str())
            .collect();
        assert!(
            messages
                .iter()
                .any(|m| m.contains("OpenAI · particle · HTTP 200")),
            "missing success activity in log: {messages:?}"
        );
        assert!(
            messages.iter().any(|m| {
                m.contains("OpenAI · particle failed (HTTP 403")
                    && m.contains("image input is not available for this account")
            }),
            "missing 403 error in log: {messages:?}"
        );
    }

    #[tokio::test]
    async fn image_input_not_allowed_omits_images_and_retries_once() {
        let fake = Fake::new();
        fake.forbid_image_input.store(true, Ordering::SeqCst);
        let base = spawn_fake(fake.clone()).await;
        let proxy = spawn_proxy(&base).await;
        let client = reqwest::Client::new();

        let response = client
            .post(format!("{}/v1/chat/completions", proxy.base))
            .bearer_auth("router-key")
            .json(&serde_json::json!({
                "model": "particle",
                "messages": [{
                    "role": "user",
                    "content": [
                        { "type": "text", "text": "describe this" },
                        { "type": "image_url", "image_url": { "url": "data:image/png;base64,AAAA" } }
                    ]
                }]
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        assert_eq!(fake.seen.lock().unwrap().len(), 2);

        let snapshot = proxy.runtime.snapshot.read().unwrap();
        assert!(
            snapshot
                .logs
                .iter()
                .any(|entry| entry.message.contains("1 image(s) omitted"))
        );
    }

    #[tokio::test]
    async fn image_input_not_allowed_redacts_inline_data_image_uris_in_text() {
        let fake = Fake::new();
        fake.forbid_image_input.store(true, Ordering::SeqCst);
        let base = spawn_fake(fake.clone()).await;
        let proxy = spawn_proxy(&base).await;
        let client = reqwest::Client::new();

        let response = client
            .post(format!("{}/v1/chat/completions", proxy.base))
            .bearer_auth("router-key")
            .json(&serde_json::json!({
                "model": "particle",
                "messages": [{
                    "role": "tool",
                    "tool_call_id": "call_1",
                    "content": "<img src=\"data:image/png;base64,iVBORw0KGgoAAA==\"><div>ok</div>"
                }]
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        assert_eq!(fake.seen.lock().unwrap().len(), 2);

        let snapshot = proxy.runtime.snapshot.read().unwrap();
        assert!(
            snapshot
                .logs
                .iter()
                .any(|entry| entry.message.contains("1 image(s) omitted"))
        );
    }

    #[tokio::test]
    async fn switching_account_rotates_session_id() {
        let fake = Fake::new();
        let base = spawn_fake(fake).await;
        let proxy = spawn_proxy(&base).await;
        let initial_session = proxy.runtime.session_id();

        let _ = proxy.runtime.begin_sign_out();
        let after_signout = proxy.runtime.session_id();
        assert_ne!(after_signout, initial_session);

        // Switching directly to another token identity also rotates x-session-id.
        proxy
            .runtime
            .update_config(|c| {
                c.token = "other-account-jwt".to_string();
                c.token_issuer = auth::origin(&base);
                c.signed_out = false;
            })
            .unwrap();
        let _ = proxy.runtime.token();
        let session_a = proxy.runtime.session_id();

        proxy
            .runtime
            .update_config(|c| {
                c.token = "third-account-jwt".to_string();
            })
            .unwrap();
        let _ = proxy.runtime.token();
        let session_b = proxy.runtime.session_id();
        assert_ne!(session_b, session_a);
    }

    #[tokio::test]
    async fn credit_guard_pauses_and_notifies_discord_when_credits_drop() {
        let fake = Fake::new();
        let base = spawn_fake(fake.clone()).await;
        let proxy = spawn_proxy(&base).await;
        proxy
            .runtime
            .update_config(|c| {
                c.pause_on_credit_drop = true;
                c.discord_webhook_url = format!("{base}/discord-webhook");
            })
            .unwrap();

        // Initial /me establishes baseline (4000) without pausing.
        proxy.runtime.refresh_me().await;
        assert!(proxy.runtime.credit_pause_reason().is_none());

        // Simulate upstream billing after first completion.
        fake.remaining_credits.store(3900, Ordering::SeqCst);
        let client = reqwest::Client::new();
        let first = client
            .post(format!("{}/v1/chat/completions", proxy.base))
            .bearer_auth("router-key")
            .json(&serde_json::json!({
                "model": "particle",
                "messages": [{ "role": "user", "content": "hi" }]
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(first.status(), 200);
        let _ = first.bytes().await.unwrap();

        // Post-response credit check trips the guard and sends the Discord webhook.
        for _ in 0..40 {
            if proxy.runtime.credit_pause_reason().is_some()
                && !fake.discord_payloads.lock().unwrap().is_empty()
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        let reason = proxy
            .runtime
            .credit_pause_reason()
            .expect("credit guard paused");
        assert!(reason.contains("4000 to 3900"));
        assert!(reason.contains("-100"));

        {
            let webhooks = fake.discord_payloads.lock().unwrap();
            assert_eq!(webhooks.len(), 1);
            let text = webhooks[0].to_string();
            assert!(text.contains("FreePi credits dropped"));
            assert!(text.contains("OpenAI · particle"));
        }

        // Next completion must be blocked locally without reaching fake_chat.
        let blocked = client
            .post(format!("{}/v1/chat/completions", proxy.base))
            .bearer_auth("router-key")
            .json(&serde_json::json!({
                "model": "particle",
                "messages": [{ "role": "user", "content": "second" }]
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(blocked.status(), 429);
        assert_eq!(fake.seen.lock().unwrap().len(), 1);

        // Resuming unblocks forwarding.
        proxy
            .runtime
            .clone()
            .handle_command(Command::ResumeCreditGuard);
        assert!(proxy.runtime.credit_pause_reason().is_none());
        let resumed = client
            .post(format!("{}/v1/chat/completions", proxy.base))
            .bearer_auth("router-key")
            .json(&serde_json::json!({
                "model": "particle",
                "messages": [{ "role": "user", "content": "third" }]
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(resumed.status(), 200);
    }

    // --- multi-account pool -------------------------------------------------

    fn jwt(issuer: &str, sub: &str) -> String {
        use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
        let payload = serde_json::json!({ "iss": issuer, "sub": sub }).to_string();
        format!("h.{}.s", URL_SAFE_NO_PAD.encode(payload))
    }

    fn extra_account(id: &str, token: &str) -> config::AccountConfig {
        config::AccountConfig {
            id: id.to_string(),
            label: id.to_string(),
            token: token.to_string(),
            enabled: true,
        }
    }

    async fn post_chat(base: &str) -> reqwest::Response {
        reqwest::Client::new()
            .post(format!("{base}/v1/chat/completions"))
            .bearer_auth("router-key")
            .json(&chat_body(false))
            .send()
            .await
            .unwrap()
    }

    fn seen_tokens(fake: &Fake) -> Vec<String> {
        fake.seen
            .lock()
            .unwrap()
            .iter()
            .map(|seen| seen.authorization.clone())
            .collect()
    }

    #[tokio::test]
    async fn pool_switches_account_on_429_and_stays_on_the_working_one() {
        let fake = Fake::new();
        let base = spawn_fake(fake.clone()).await;
        let token_b = jwt(&base, "b");
        let proxy = {
            let token_b = token_b.clone();
            spawn_proxy_with(&base, move |config| {
                config.accounts = vec![extra_account("b", &token_b)];
            })
            .await
        };
        fake.limited.lock().unwrap().insert(
            "test-jwt".to_string(),
            (StatusCode::TOO_MANY_REQUESTS, Some("30".to_string())),
        );

        let response = post_chat(&proxy.base).await;
        assert_eq!(response.status(), 200);
        assert_eq!(
            seen_tokens(&fake),
            vec!["Bearer test-jwt".to_string(), format!("Bearer {token_b}")]
        );

        // The next request goes straight to the account that works.
        assert_eq!(post_chat(&proxy.base).await.status(), 200);
        assert_eq!(seen_tokens(&fake).len(), 3);
        assert_eq!(seen_tokens(&fake)[2], format!("Bearer {token_b}"));

        let accounts = proxy.runtime.snapshot.read().unwrap().accounts.clone();
        let primary = accounts.iter().find(|a| a.id == "primary").unwrap();
        assert!(matches!(primary.health, AccountHealth::Cooling(_)));
        assert_eq!(primary.failovers, 1);
        let extra = accounts.iter().find(|a| a.id == "b").unwrap();
        assert_eq!(extra.health, AccountHealth::Active);
    }

    #[tokio::test]
    async fn pool_switches_account_on_401() {
        let fake = Fake::new();
        let base = spawn_fake(fake.clone()).await;
        let token_b = jwt(&base, "b");
        let proxy = {
            let token_b = token_b.clone();
            spawn_proxy_with(&base, move |config| {
                config.accounts = vec![extra_account("b", &token_b)];
            })
            .await
        };
        fake.limited
            .lock()
            .unwrap()
            .insert("test-jwt".to_string(), (StatusCode::UNAUTHORIZED, None));

        assert_eq!(post_chat(&proxy.base).await.status(), 200);
        assert_eq!(
            seen_tokens(&fake).last().unwrap(),
            &format!("Bearer {token_b}")
        );
    }

    #[tokio::test]
    async fn rejected_extra_account_is_skipped_but_kept_in_config() {
        let fake = Fake::new();
        let base = spawn_fake(fake.clone()).await;
        let token_b = jwt(&base, "b");
        let proxy = {
            let token_b = token_b.clone();
            spawn_proxy_with(&base, move |config| {
                // Primary is rate limited, b is rejected, c works.
                config.accounts = vec![
                    extra_account("b", &token_b),
                    extra_account("c", &jwt(&config.base_url, "c")),
                ];
            })
            .await
        };
        let token_c = proxy.runtime.config_snapshot().accounts[1].token.clone();
        {
            let mut limited = fake.limited.lock().unwrap();
            limited.insert(
                "test-jwt".to_string(),
                (StatusCode::TOO_MANY_REQUESTS, None),
            );
            limited.insert(token_b.clone(), (StatusCode::UNAUTHORIZED, None));
        }
        assert_eq!(post_chat(&proxy.base).await.status(), 200);
        assert_eq!(seen_tokens(&fake).len(), 3);
        assert_eq!(seen_tokens(&fake)[2], format!("Bearer {token_c}"));
        assert_eq!(proxy.runtime.config_snapshot().accounts.len(), 2);
        let accounts = proxy.runtime.snapshot.read().unwrap().accounts.clone();
        let b = accounts.iter().find(|a| a.id == "b").unwrap();
        assert!(matches!(b.health, AccountHealth::Rejected(_)));
    }

    #[tokio::test]
    async fn when_every_account_rests_the_client_gets_429() {
        let fake = Fake::new();
        let base = spawn_fake(fake.clone()).await;
        let token_b = jwt(&base, "b");
        let proxy = {
            let token_b = token_b.clone();
            spawn_proxy_with(&base, move |config| {
                config.accounts = vec![extra_account("b", &token_b)];
            })
            .await
        };
        {
            let mut limited = fake.limited.lock().unwrap();
            limited.insert(
                "test-jwt".to_string(),
                (StatusCode::TOO_MANY_REQUESTS, None),
            );
            limited.insert(token_b.clone(), (StatusCode::TOO_MANY_REQUESTS, None));
        }
        // Both answer 429: the last upstream answer is passed through.
        assert_eq!(post_chat(&proxy.base).await.status(), 429);
        assert_eq!(seen_tokens(&fake).len(), 2);
        // Now both rest, so the router answers without calling FreePi.
        let response = post_chat(&proxy.base).await;
        assert_eq!(response.status(), 429);
        let body: Value = response.json().await.unwrap();
        assert!(
            body["error"]["message"]
                .as_str()
                .unwrap()
                .contains("resting")
        );
        assert_eq!(seen_tokens(&fake).len(), 2);
    }

    #[tokio::test]
    async fn pinned_port_never_switches_account() {
        let fake = Fake::new();
        let base = spawn_fake(fake.clone()).await;
        let token_b = jwt(&base, "b");
        let proxy = {
            let token_b = token_b.clone();
            spawn_proxy_with(&base, move |config| {
                config.accounts = vec![extra_account("b", &token_b)];
                config.auto_switch = false;
            })
            .await
        };
        fake.limited.lock().unwrap().insert(
            "test-jwt".to_string(),
            (StatusCode::TOO_MANY_REQUESTS, None),
        );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let app = proxy::router(proxy.runtime.clone(), Scope::Account("primary".into()));
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let pinned = format!("http://{address}");
        assert_eq!(post_chat(&pinned).await.status(), 429);
        assert_eq!(seen_tokens(&fake), vec!["Bearer test-jwt".to_string()]);

        // A port pinned to the other account keeps working at the same time.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let app = proxy::router(proxy.runtime.clone(), Scope::Account("b".into()));
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        assert_eq!(post_chat(&format!("http://{address}")).await.status(), 200);
        assert_eq!(
            seen_tokens(&fake).last().unwrap(),
            &format!("Bearer {token_b}")
        );
    }

    #[tokio::test]
    async fn extra_account_gets_its_own_session_and_ad() {
        let fake = Fake::new();
        fake.require_ad.store(true, Ordering::SeqCst);
        let base = spawn_fake(fake.clone()).await;
        let token_b = jwt(&base, "b");
        let proxy = {
            let token_b = token_b.clone();
            spawn_proxy_with(&base, move |config| {
                config.accounts = vec![extra_account("b", &token_b)];
            })
            .await
        };
        let primary = proxy.runtime.primary_ctx().unwrap();
        let (candidates, _) = proxy.runtime.candidates(&Scope::Account("b".into()));
        let extra = candidates.into_iter().next().unwrap();
        assert_ne!(
            proxy.runtime.session_id_for(&primary),
            proxy.runtime.session_id_for(&extra)
        );
        assert!(proxy.runtime.refresh_ad_for_request(&extra).await);
        // The ad token belongs to the extra account only.
        assert!(proxy.runtime.take_ad_token_for(&primary).is_none());
        assert!(proxy.runtime.take_ad_token_for(&extra).is_some());
    }

    #[tokio::test]
    async fn extra_account_from_another_server_is_never_used() {
        let fake = Fake::new();
        let base = spawn_fake(fake.clone()).await;
        let proxy = spawn_proxy_with(&base, |config| {
            config.accounts = vec![extra_account("evil", &jwt("https://other.example", "x"))];
        })
        .await;
        let (candidates, _) = proxy.runtime.candidates(&Scope::Pool);
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].id, "primary");
    }

    #[tokio::test]
    async fn config_edits_reload_accounts_and_open_extra_ports() {
        let fake = Fake::new();
        let base = spawn_fake(fake.clone()).await;
        let proxy = spawn_proxy(&base).await;
        let extra_port = free_port().await;
        tokio::spawn(listener_supervisor(proxy.runtime.clone()));

        let mut edited = proxy.runtime.config_snapshot();
        edited.accounts = vec![extra_account("b", &jwt(&base, "b"))];
        edited.listeners = vec![config::ListenerConfig {
            port: extra_port,
            account: Some("b".to_string()),
        }];
        // Write the file the way a user's editor would.
        tokio::time::sleep(Duration::from_millis(20)).await;
        std::fs::write(
            &proxy.runtime.config_path,
            serde_json::to_vec_pretty(&edited).unwrap(),
        )
        .unwrap();
        proxy.runtime.reload_pool_config_if_changed();

        assert_eq!(proxy.runtime.config_snapshot().accounts.len(), 1);
        assert!(wait_health(extra_port).await);
        assert_eq!(
            post_chat(&format!("http://127.0.0.1:{extra_port}"))
                .await
                .status(),
            200
        );
        assert_eq!(
            seen_tokens(&fake).last().unwrap(),
            &format!("Bearer {}", edited.accounts[0].token)
        );

        // Removing the listener closes the port.
        let mut edited = proxy.runtime.config_snapshot();
        edited.listeners.clear();
        tokio::time::sleep(Duration::from_millis(20)).await;
        std::fs::write(
            &proxy.runtime.config_path,
            serde_json::to_vec_pretty(&edited).unwrap(),
        )
        .unwrap();
        proxy.runtime.reload_pool_config_if_changed();
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(!wait_health(extra_port).await);
    }

    #[tokio::test]
    async fn add_toggle_and_remove_account_commands_update_the_pool() {
        let fake = Fake::new();
        let base = spawn_fake(fake.clone()).await;
        let proxy = spawn_proxy(&base).await;

        // A token from another server is refused.
        proxy
            .runtime
            .add_account("x".into(), jwt("https://other.example", "x"));
        assert!(proxy.runtime.config_snapshot().accounts.is_empty());

        let token = jwt(&base, "b");
        proxy.runtime.add_account("Spare".into(), token.clone());
        proxy.runtime.add_account("Again".into(), token);
        let accounts = proxy.runtime.config_snapshot().accounts;
        assert_eq!(accounts.len(), 1);
        assert_eq!(accounts[0].label, "Spare");
        let id = accounts[0].id.clone();

        let status = proxy.runtime.snapshot.read().unwrap().accounts.clone();
        assert_eq!(status.len(), 2);
        assert!(status.iter().any(|a| a.id == id && a.removable));

        proxy
            .runtime
            .handle_command(Command::ToggleAccount(id.clone()));
        assert!(!proxy.runtime.config_snapshot().accounts[0].enabled);
        let (candidates, _) = proxy.runtime.candidates(&Scope::Pool);
        assert_eq!(candidates.len(), 1);

        proxy.runtime.handle_command(Command::RemoveAccount(id));
        assert!(proxy.runtime.config_snapshot().accounts.is_empty());
        assert_eq!(proxy.runtime.snapshot.read().unwrap().ads.len(), 1);
    }

    #[tokio::test]
    async fn each_account_shows_its_own_ad() {
        let fake = Fake::new();
        let base = spawn_fake(fake.clone()).await;
        let token_b = jwt(&base, "b");
        let proxy = spawn_proxy_with(&base, move |config| {
            config.accounts = vec![extra_account("b", &token_b)];
        })
        .await;
        proxy.runtime.publish_pool();
        assert!(proxy.runtime.refresh_ad("launch").await);
        let ads = proxy.runtime.snapshot.read().unwrap().ads.clone();
        assert_eq!(ads.len(), 2);
        assert!(ads.iter().all(|entry| entry.ad.current.is_some()));
        assert_eq!(fake.impressions.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn account_path_pins_the_account_without_a_dedicated_port() {
        let fake = Fake::new();
        let base = spawn_fake(fake.clone()).await;
        let token_b = jwt(&base, "b");
        let proxy = {
            let token_b = token_b.clone();
            spawn_proxy_with(&base, move |config| {
                config.accounts = vec![extra_account("b", &token_b)];
                config.auto_switch = false;
            })
            .await
        };
        let client = reqwest::Client::new();
        let post = |path: &str| {
            client
                .post(format!("{}{path}", proxy.base))
                .bearer_auth("router-key")
                .json(&chat_body(false))
                .send()
        };
        assert_eq!(
            post("/a/b/v1/chat/completions").await.unwrap().status(),
            200
        );
        assert_eq!(
            seen_tokens(&fake).last().unwrap(),
            &format!("Bearer {token_b}")
        );
        assert_eq!(
            post("/a/primary/v1/chat/completions")
                .await
                .unwrap()
                .status(),
            200
        );
        assert_eq!(seen_tokens(&fake).last().unwrap(), "Bearer test-jwt");

        // With Auto switch off a pinned account never fails over; unknown accounts are refused.
        fake.limited
            .lock()
            .unwrap()
            .insert(token_b.clone(), (StatusCode::TOO_MANY_REQUESTS, None));
        assert_eq!(
            post("/a/b/v1/chat/completions").await.unwrap().status(),
            429
        );
        assert_eq!(
            post("/a/nobody/v1/chat/completions")
                .await
                .unwrap()
                .status(),
            401
        );

        // Anthropic style base URL: <root>/a/<id> + /v1/messages.
        let anthropic = client
            .post(format!("{}/a/primary/v1/messages", proxy.base))
            .header("x-api-key", "router-key")
            .json(&serde_json::json!({
                "model": "particle", "max_tokens": 16,
                "messages": [{ "role": "user", "content": "hi" }]
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(anthropic.status(), 200);
    }

    #[tokio::test]
    async fn make_primary_and_disable_change_who_serves_the_pool() {
        let fake = Fake::new();
        let base = spawn_fake(fake.clone()).await;
        let token_b = jwt(&base, "b");
        let proxy = {
            let token_b = token_b.clone();
            spawn_proxy_with(&base, move |config| {
                config.accounts = vec![extra_account("b", &token_b)];
            })
            .await
        };
        // Default: the sign-in account first.
        assert_eq!(post_chat(&proxy.base).await.status(), 200);
        assert_eq!(seen_tokens(&fake).last().unwrap(), "Bearer test-jwt");

        // Making b primary sends the next requests to b, even though
        // test-jwt was the one that last worked.
        proxy
            .runtime
            .handle_command(Command::MakePrimary("b".into()));
        assert_eq!(
            proxy
                .runtime
                .snapshot
                .read()
                .unwrap()
                .preferred_account
                .as_deref(),
            Some("b")
        );
        assert_eq!(post_chat(&proxy.base).await.status(), 200);
        assert_eq!(
            seen_tokens(&fake).last().unwrap(),
            &format!("Bearer {token_b}")
        );

        // If b rests, the pool falls back, then returns to b afterwards.
        fake.limited.lock().unwrap().insert(
            token_b.clone(),
            (StatusCode::TOO_MANY_REQUESTS, Some("30".into())),
        );
        assert_eq!(post_chat(&proxy.base).await.status(), 200);
        assert_eq!(seen_tokens(&fake).last().unwrap(), "Bearer test-jwt");

        // Disabling the sign-in account takes it out of the pool.
        proxy
            .runtime
            .handle_command(Command::ToggleAccount("primary".into()));
        let status = proxy.runtime.snapshot.read().unwrap().accounts.clone();
        let primary = status.iter().find(|a| a.id == "primary").unwrap();
        assert_eq!(primary.health, AccountHealth::Disabled);
        assert!(!primary.enabled);
        let (candidates, _) = proxy.runtime.candidates(&Scope::Pool);
        assert!(candidates.iter().all(|c| c.id != "primary"));
        proxy
            .runtime
            .handle_command(Command::ToggleAccount("primary".into()));
        assert!(proxy.runtime.config_snapshot().primary_enabled);
    }

    #[tokio::test]
    async fn disabling_an_account_hides_its_ad() {
        let fake = Fake::new();
        let base = spawn_fake(fake.clone()).await;
        let token_b = jwt(&base, "b");
        let proxy = spawn_proxy_with(&base, move |config| {
            config.accounts = vec![extra_account("b", &token_b)];
        })
        .await;
        proxy.runtime.publish_pool();
        assert!(proxy.runtime.refresh_ad("launch").await);
        assert_eq!(proxy.runtime.snapshot.read().unwrap().ads.len(), 2);

        proxy
            .runtime
            .handle_command(Command::ToggleAccount("b".into()));
        let ads = proxy.runtime.snapshot.read().unwrap().ads.clone();
        assert_eq!(ads.len(), 1);
        assert_eq!(ads[0].id, "primary");
        // No new impression is reported for the disabled account.
        let before = fake.impressions.load(Ordering::SeqCst);
        assert!(proxy.runtime.refresh_ad("turn_end").await);
        assert_eq!(fake.impressions.load(Ordering::SeqCst), before + 1);
    }

    #[test]
    fn models_sort_unlimited_then_free_then_premium() {
        let model = |id: &str, access: Option<&str>, unavailable: bool| ModelInfo {
            id: id.to_string(),
            name: id.to_string(),
            access: access.map(str::to_string),
            free: false,
            unavailable,
            tier: None,
        };
        let mut models = [
            model("gone", Some("free_unlimited"), true),
            model("pro", Some("premium_only"), false),
            model("daily-a", Some("free"), false),
            model("unlimited-a", Some("free_unlimited"), false),
            model("other", None, false),
            model("daily-b", Some("free"), false),
            model("unlimited-b", Some("free_unlimited"), false),
        ];
        models.sort_by_key(ModelInfo::access_rank);
        let ids: Vec<_> = models.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(
            ids,
            [
                "unlimited-a",
                "unlimited-b",
                "daily-a",
                "daily-b",
                "pro",
                "other",
                "gone"
            ]
        );
    }

    #[tokio::test]
    async fn auto_switch_off_returns_the_error_and_adding_an_account_turns_it_on() {
        let fake = Fake::new();
        let base = spawn_fake(fake.clone()).await;
        let token_b = jwt(&base, "b");
        let proxy = {
            let token_b = token_b.clone();
            spawn_proxy_with(&base, move |config| {
                config.accounts = vec![extra_account("b", &token_b)];
                config.auto_switch = false;
            })
            .await
        };
        fake.limited.lock().unwrap().insert(
            "test-jwt".to_string(),
            (StatusCode::TOO_MANY_REQUESTS, None),
        );
        assert_eq!(post_chat(&proxy.base).await.status(), 429);
        assert_eq!(seen_tokens(&fake).len(), 1);

        proxy.runtime.handle_command(Command::ToggleAutoSwitch);
        assert!(proxy.runtime.snapshot.read().unwrap().auto_switch);
        assert_eq!(post_chat(&proxy.base).await.status(), 200);
        assert_eq!(
            seen_tokens(&fake).last().unwrap(),
            &format!("Bearer {token_b}")
        );

        // Turned off by hand, then a new account arrives: back on.
        proxy.runtime.handle_command(Command::ToggleAutoSwitch);
        assert!(!proxy.runtime.auto_switch());
        proxy.runtime.add_account(String::new(), jwt(&base, "c"));
        assert!(proxy.runtime.auto_switch());
    }

    #[tokio::test]
    async fn asking_for_one_account_falls_back_to_the_others_with_auto_switch() {
        let fake = Fake::new();
        let base = spawn_fake(fake.clone()).await;
        let token_b = jwt(&base, "b");
        let proxy = {
            let token_b = token_b.clone();
            spawn_proxy_with(&base, move |config| {
                config.accounts = vec![extra_account("b", &token_b)];
            })
            .await
        };
        fake.limited.lock().unwrap().insert(
            token_b.clone(),
            (StatusCode::TOO_MANY_REQUESTS, Some("30".into())),
        );
        let client = reqwest::Client::new();
        let call = |path: &str| {
            client
                .post(format!("{}{path}", proxy.base))
                .bearer_auth("router-key")
                .json(&chat_body(false))
                .send()
        };
        // /a/b is limited, so the request is served by the sign-in account.
        assert_eq!(
            call("/a/b/v1/chat/completions").await.unwrap().status(),
            200
        );
        assert_eq!(
            seen_tokens(&fake),
            vec![format!("Bearer {token_b}"), "Bearer test-jwt".to_string()]
        );
        // While b rests it is skipped instead of asked again.
        assert_eq!(
            call("/a/b/v1/chat/completions").await.unwrap().status(),
            200
        );
        assert_eq!(seen_tokens(&fake).len(), 3);
        // Unknown accounts are still refused, not served by someone else.
        assert_eq!(
            call("/a/nobody/v1/chat/completions")
                .await
                .unwrap()
                .status(),
            401
        );
    }

    async fn two_account_proxy(base: &str) -> (Proxy, String) {
        let token_b = jwt(base, "b");
        let proxy = {
            let token_b = token_b.clone();
            spawn_proxy_with(base, move |config| {
                config.accounts = vec![extra_account("b", &token_b)];
            })
            .await
        };
        (proxy, token_b)
    }

    #[tokio::test]
    async fn mixed_429_and_401_is_reported_as_retryable() {
        let fake = Fake::new();
        let base = spawn_fake(fake.clone()).await;
        let (proxy, token_b) = two_account_proxy(&base).await;
        {
            let mut limited = fake.limited.lock().unwrap();
            limited.insert(
                "test-jwt".to_string(),
                (StatusCode::TOO_MANY_REQUESTS, Some("45".into())),
            );
            limited.insert(token_b.clone(), (StatusCode::UNAUTHORIZED, None));
        }
        // Primary answers 429, then b answers 401: the client still gets the 429.
        let response = post_chat(&proxy.base).await;
        assert_eq!(response.status(), 429);
        assert_eq!(response.headers().get("retry-after").unwrap(), "45");
        assert_eq!(seen_tokens(&fake).len(), 2);

        // Both rest now. FreePi is not called again, and it is not "sign in again".
        let again = post_chat(&proxy.base).await;
        assert_eq!(again.status(), 429);
        assert_eq!(seen_tokens(&fake).len(), 2);
    }

    #[tokio::test]
    async fn only_401s_end_as_a_sign_in_again_error() {
        let fake = Fake::new();
        let base = spawn_fake(fake.clone()).await;
        let (proxy, token_b) = two_account_proxy(&base).await;
        {
            let mut limited = fake.limited.lock().unwrap();
            limited.insert("test-jwt".to_string(), (StatusCode::UNAUTHORIZED, None));
            limited.insert(token_b.clone(), (StatusCode::UNAUTHORIZED, None));
        }
        assert_eq!(post_chat(&proxy.base).await.status(), 401);
        assert_eq!(seen_tokens(&fake).len(), 2);
        let again = post_chat(&proxy.base).await;
        assert_eq!(again.status(), 401);
        let body: Value = again.json().await.unwrap();
        assert!(
            body["error"]["message"]
                .as_str()
                .unwrap()
                .contains("Sign in again")
        );
        assert_eq!(seen_tokens(&fake).len(), 2);
    }

    #[tokio::test]
    async fn a_burst_of_429s_puts_the_account_to_rest_once() {
        let fake = Fake::new();
        let base = spawn_fake(fake.clone()).await;
        let (proxy, _token_b) = two_account_proxy(&base).await;
        fake.limited.lock().unwrap().insert(
            "test-jwt".to_string(),
            (StatusCode::TOO_MANY_REQUESTS, Some("30".into())),
        );
        let calls = (0..6).map(|_| post_chat(&proxy.base));
        let responses = futures_util::future::join_all(calls).await;
        assert!(responses.iter().all(|r| r.status() == 200));
        let accounts = proxy.runtime.snapshot.read().unwrap().accounts.clone();
        let primary = accounts.iter().find(|a| a.id == "primary").unwrap();
        assert_eq!(primary.failovers, 1);
    }

    #[tokio::test]
    async fn a_switched_off_account_cannot_be_called_directly() {
        let fake = Fake::new();
        let base = spawn_fake(fake.clone()).await;
        let (proxy, _token_b) = two_account_proxy(&base).await;
        proxy
            .runtime
            .handle_command(Command::ToggleAccount("b".into()));
        let response = reqwest::Client::new()
            .post(format!("{}/a/b/v1/chat/completions", proxy.base))
            .bearer_auth("router-key")
            .json(&chat_body(false))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 401);
        assert!(seen_tokens(&fake).is_empty());
    }

    #[tokio::test]
    async fn hand_edited_switches_in_the_config_file_are_picked_up() {
        let fake = Fake::new();
        let base = spawn_fake(fake.clone()).await;
        let (proxy, _token_b) = two_account_proxy(&base).await;
        let mut edited = proxy.runtime.config_snapshot();
        edited.auto_switch = false;
        edited.primary_enabled = false;
        edited.preferred_account = Some("b".into());
        tokio::time::sleep(Duration::from_millis(20)).await;
        std::fs::write(
            &proxy.runtime.config_path,
            serde_json::to_vec_pretty(&edited).unwrap(),
        )
        .unwrap();
        proxy.runtime.reload_pool_config_if_changed();
        let now = proxy.runtime.config_snapshot();
        assert!(!now.auto_switch);
        assert!(!now.primary_enabled);
        assert_eq!(now.preferred_account.as_deref(), Some("b"));
    }

    #[tokio::test]
    async fn a_rejected_account_gets_no_ad_requests() {
        let fake = Fake::new();
        let base = spawn_fake(fake.clone()).await;
        let (proxy, token_b) = two_account_proxy(&base).await;
        fake.limited
            .lock()
            .unwrap()
            .insert(token_b, (StatusCode::UNAUTHORIZED, None));
        assert_eq!(post_chat(&proxy.base).await.status(), 200); // primary first: ok
        proxy.runtime.pool.start_cooldown(
            "b",
            Duration::from_secs(60),
            CooldownKind::Rejected,
            "HTTP 401",
        );
        let before = fake.ad_requests.load(Ordering::SeqCst);
        assert!(proxy.runtime.refresh_ad("turn_end").await);
        assert_eq!(fake.ad_requests.load(Ordering::SeqCst), before + 1);
    }

    #[tokio::test]
    async fn a_request_every_account_refuses_does_not_bench_the_pool() {
        let fake = Fake::new();
        let base = spawn_fake(fake.clone()).await;
        let (proxy, token_b) = two_account_proxy(&base).await;
        {
            let mut limited = fake.limited.lock().unwrap();
            limited.insert(
                "test-jwt".to_string(),
                (StatusCode::TOO_MANY_REQUESTS, None),
            );
            limited.insert(token_b.clone(), (StatusCode::TOO_MANY_REQUESTS, None));
        }
        assert_eq!(post_chat(&proxy.base).await.status(), 429);
        // No Retry-After from anyone: only a short probe rest, not 60 s.
        let left = |id: &str| proxy.runtime.pool.cooldown_left(id).map(|(left, _)| left);
        assert!(left("primary").unwrap() <= Duration::from_secs(config::PROBE_COOLDOWN_SECS));
        assert!(left("b").unwrap() <= Duration::from_secs(config::PROBE_COOLDOWN_SECS));

        // The next request, with the limits gone, is served normally after the probe.
        fake.limited.lock().unwrap().clear();
        proxy.runtime.pool.clear_cooldown("primary");
        proxy.runtime.pool.clear_cooldown("b");
        assert_eq!(post_chat(&proxy.base).await.status(), 200);
    }

    #[tokio::test]
    async fn an_explicit_retry_after_is_honoured_even_when_all_accounts_fail() {
        let fake = Fake::new();
        let base = spawn_fake(fake.clone()).await;
        let (proxy, token_b) = two_account_proxy(&base).await;
        {
            let mut limited = fake.limited.lock().unwrap();
            limited.insert(
                "test-jwt".to_string(),
                (StatusCode::TOO_MANY_REQUESTS, Some("90".into())),
            );
            limited.insert(token_b.clone(), (StatusCode::TOO_MANY_REQUESTS, None));
        }
        assert_eq!(post_chat(&proxy.base).await.status(), 429);
        let left = |id: &str| proxy.runtime.pool.cooldown_left(id).map(|(left, _)| left);
        assert!(left("primary").unwrap() > Duration::from_secs(60));
        assert!(left("b").unwrap() <= Duration::from_secs(config::PROBE_COOLDOWN_SECS));
    }

    #[tokio::test]
    async fn an_account_that_lost_to_another_rests_the_full_time() {
        let fake = Fake::new();
        let base = spawn_fake(fake.clone()).await;
        let (proxy, _token_b) = two_account_proxy(&base).await;
        fake.limited.lock().unwrap().insert(
            "test-jwt".to_string(),
            (StatusCode::TOO_MANY_REQUESTS, None),
        );
        assert_eq!(post_chat(&proxy.base).await.status(), 200);
        let (left, _) = proxy.runtime.pool.cooldown_left("primary").unwrap();
        assert!(left > Duration::from_secs(30));
    }

    #[tokio::test]
    async fn the_current_account_is_shown_and_can_be_switched_by_hand() {
        let fake = Fake::new();
        let base = spawn_fake(fake.clone()).await;
        let (proxy, token_b) = two_account_proxy(&base).await;
        proxy.runtime.publish_pool();
        let current = |proxy: &Proxy| {
            proxy
                .runtime
                .snapshot
                .read()
                .unwrap()
                .accounts
                .iter()
                .filter(|a| a.health == AccountHealth::Active)
                .map(|a| a.id.clone())
                .collect::<Vec<_>>()
        };
        // Before any request, the account the next one would use is already marked.
        assert_eq!(current(&proxy), vec!["primary".to_string()]);

        // Failover moves the mark; "Use now" moves it back by hand.
        fake.limited.lock().unwrap().insert(
            "test-jwt".to_string(),
            (StatusCode::TOO_MANY_REQUESTS, Some("1".into())),
        );
        assert_eq!(post_chat(&proxy.base).await.status(), 200);
        assert_eq!(current(&proxy), vec!["b".to_string()]);
        fake.limited.lock().unwrap().clear();
        proxy.runtime.pool.clear_cooldown("primary");
        proxy
            .runtime
            .handle_command(Command::UseAccount("primary".into()));
        assert_eq!(current(&proxy), vec!["primary".to_string()]);
        assert_eq!(post_chat(&proxy.base).await.status(), 200);
        assert_eq!(seen_tokens(&fake).last().unwrap(), "Bearer test-jwt");

        // With a fixed primary, a manual switch moves the primary too.
        proxy
            .runtime
            .handle_command(Command::MakePrimary("primary".into()));
        proxy
            .runtime
            .handle_command(Command::UseAccount("b".into()));
        assert_eq!(
            proxy.runtime.config_snapshot().preferred_account.as_deref(),
            Some("b")
        );
        assert_eq!(post_chat(&proxy.base).await.status(), 200);
        assert_eq!(
            seen_tokens(&fake).last().unwrap(),
            &format!("Bearer {token_b}")
        );
    }
}
