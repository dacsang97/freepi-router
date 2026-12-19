//! The account pool: which FreePi account serves a request, and which accounts
//! are resting after a 429/401.
//!
//! The primary sign-in (app, `FREEPI_TOKEN` or FreePi CLI) keeps its state in
//! `Runtime` exactly as before. Extra accounts from `config.accounts` keep the
//! same per-account state here: their own router session, turn id, ad token and
//! cooldown.

use crate::auth::TokenSource;
use crate::config::PRIMARY_ACCOUNT_ID;
use std::{
    collections::HashMap,
    sync::Mutex,
    time::{Duration, Instant},
};

/// Which accounts a listener may use.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Scope {
    /// Every usable account, with failover.
    Pool,
    /// Exactly one account, no failover.
    Account(String),
}

/// One account chosen for a request.
#[derive(Clone, Debug)]
pub struct AccountCtx {
    pub id: String,
    pub label: String,
    pub token: String,
    pub source: TokenSource,
}

impl AccountCtx {
    pub fn is_primary(&self) -> bool {
        self.id == PRIMARY_ACCOUNT_ID
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CooldownKind {
    /// 429 or another configured failover status: retried after the cooldown.
    RateLimited,
    /// 401: the token is not accepted, so it rests for a long time.
    Rejected,
}

#[derive(Clone, Debug)]
pub struct AccountState {
    pub session_id: String,
    pub turn_id: String,
    pub rendered_ad_token: Option<String>,
    pub last_impression: Option<(String, Instant)>,
    pub cooldown: Option<(Instant, CooldownKind)>,
    pub last_error: Option<String>,
    pub requests: u64,
    pub failovers: u64,
}

impl AccountState {
    fn new() -> Self {
        Self {
            session_id: new_session_id(),
            turn_id: uuid::Uuid::new_v4().to_string(),
            rendered_ad_token: None,
            last_impression: None,
            cooldown: None,
            last_error: None,
            requests: 0,
            failovers: 0,
        }
    }
}

pub fn new_session_id() -> String {
    format!("fpr-{}", uuid::Uuid::new_v4())
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AccountHealth {
    Disabled,
    /// Used by the next pool request.
    Active,
    Ready,
    Cooling(Duration),
    Rejected(Duration),
}

#[derive(Clone, Debug)]
pub struct AccountStatus {
    pub id: String,
    pub label: String,
    pub detail: String,
    /// Extra accounts can be removed and switched off; the primary one cannot.
    pub removable: bool,
    pub enabled: bool,
    pub health: AccountHealth,
    pub requests: u64,
    pub failovers: u64,
    pub last_error: Option<String>,
}

#[derive(Clone, Debug)]
pub struct ListenerStatus {
    pub port: u16,
    /// `None` serves the pool.
    pub account: Option<String>,
    pub error: Option<String>,
}

#[derive(Default)]
pub struct Pool {
    states: Mutex<HashMap<String, AccountState>>,
    active: Mutex<Option<String>>,
    /// Conversation key -> (account, last used). FreePi refuses a conversation
    /// that moves between accounts, so a started conversation stays put.
    conversations: Mutex<HashMap<u64, (String, Instant)>>,
    /// One completion at a time per account.
    slots: Mutex<HashMap<String, std::sync::Arc<tokio::sync::Semaphore>>>,
}

/// How long an idle conversation stays pinned to its account.
const CONVERSATION_TTL: Duration = Duration::from_secs(6 * 60 * 60);
const CONVERSATION_MAX: usize = 10_000;

impl Pool {
    fn slot(&self, id: &str) -> std::sync::Arc<tokio::sync::Semaphore> {
        self.slots
            .lock()
            .unwrap()
            .entry(id.to_string())
            .or_insert_with(|| std::sync::Arc::new(tokio::sync::Semaphore::new(1)))
            .clone()
    }

    pub async fn acquire_slot(&self, id: &str) -> tokio::sync::OwnedSemaphorePermit {
        self.slot(id)
            .acquire_owned()
            .await
            .expect("slot semaphore is never closed")
    }

    pub fn slot_busy(&self, id: &str) -> bool {
        self.slot(id).available_permits() == 0
    }

    pub fn pinned_account(&self, key: u64) -> Option<String> {
        let mut map = self.conversations.lock().unwrap();
        match map.get_mut(&key) {
            Some((id, seen)) if seen.elapsed() < CONVERSATION_TTL => {
                *seen = Instant::now();
                Some(id.clone())
            }
            Some(_) => {
                map.remove(&key);
                None
            }
            None => None,
        }
    }

    pub fn pin_conversation(&self, key: u64, id: &str) {
        let mut map = self.conversations.lock().unwrap();
        if map.len() >= CONVERSATION_MAX {
            map.retain(|_, (_, seen)| seen.elapsed() < CONVERSATION_TTL);
            if map.len() >= CONVERSATION_MAX {
                map.clear();
            }
        }
        map.insert(key, (id.to_string(), Instant::now()));
    }

    pub fn with_state<R>(&self, id: &str, f: impl FnOnce(&mut AccountState) -> R) -> R {
        let mut states = self.states.lock().unwrap();
        f(states
            .entry(id.to_string())
            .or_insert_with(AccountState::new))
    }

    pub fn active(&self) -> Option<String> {
        self.active.lock().unwrap().clone()
    }

    pub fn set_active(&self, id: &str) -> bool {
        let mut active = self.active.lock().unwrap();
        if active.as_deref() == Some(id) {
            return false;
        }
        *active = Some(id.to_string());
        true
    }

    pub fn cooldown_left(&self, id: &str) -> Option<(Duration, CooldownKind)> {
        self.with_state(id, |state| match state.cooldown {
            Some((until, kind)) => {
                let now = Instant::now();
                if until > now {
                    Some((until - now, kind))
                } else {
                    state.cooldown = None;
                    None
                }
            }
            None => None,
        })
    }

    pub fn start_cooldown(&self, id: &str, duration: Duration, kind: CooldownKind, reason: &str) {
        self.with_state(id, |state| {
            state.cooldown = Some((Instant::now() + duration, kind));
            state.failovers += 1;
            state.last_error = Some(reason.to_string());
        });
    }

    pub fn note_request(&self, id: &str) {
        self.with_state(id, |state| state.requests += 1);
    }

    pub fn clear_cooldown(&self, id: &str) {
        self.with_state(id, |state| {
            state.cooldown = None;
            state.last_error = None;
        });
    }

    /// Forget accounts that left the config so their state cannot linger.
    pub fn retain(&self, keep: &[String]) {
        self.states
            .lock()
            .unwrap()
            .retain(|id, _| keep.iter().any(|k| k == id));
        self.conversations
            .lock()
            .unwrap()
            .retain(|_, (id, _)| keep.iter().any(|k| k == id));
        let mut active = self.active.lock().unwrap();
        if active.as_ref().is_some_and(|id| !keep.contains(id)) {
            *active = None;
        }
    }

    /// Order accounts for a pool request: the sticky active account first, then
    /// the rest in config order. Accounts that are cooling down are left out.
    /// The second value is the shortest remaining cooldown when everything rests.
    pub fn order<T>(
        &self,
        accounts: Vec<T>,
        id_of: impl Fn(&T) -> &str,
        preferred: Option<&str>,
    ) -> (Vec<T>, Option<Duration>) {
        let active = self.active();
        let mut ready = Vec::new();
        let mut shortest: Option<Duration> = None;
        for account in accounts {
            match self.cooldown_left(id_of(&account)) {
                None => ready.push(account),
                Some((left, _)) => {
                    shortest = Some(shortest.map_or(left, |current| current.min(left)));
                }
            }
        }
        if let Some(active) = active
            && let Some(position) = ready.iter().position(|a| id_of(a) == active)
        {
            let item = ready.remove(position);
            ready.insert(0, item);
        }
        if let Some(preferred) = preferred
            && let Some(position) = ready.iter().position(|a| id_of(a) == preferred)
        {
            let item = ready.remove(position);
            ready.insert(0, item);
        }
        (ready, shortest)
    }
}

/// Parse an HTTP `Retry-After` given in seconds. Date forms are ignored.
pub fn parse_retry_after(value: Option<&str>) -> Option<Duration> {
    let seconds = value?.trim().parse::<u64>().ok()?;
    Some(Duration::from_secs(seconds))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn an_account_serves_one_request_at_a_time() {
        let pool = Pool::default();
        assert!(!pool.slot_busy("a"));
        let held = pool.acquire_slot("a").await;
        assert!(pool.slot_busy("a"));
        assert!(!pool.slot_busy("b"));
        drop(held);
        assert!(!pool.slot_busy("a"));
    }

    #[test]
    fn conversation_stays_pinned_and_is_forgotten_with_its_account() {
        let pool = Pool::default();
        assert_eq!(pool.pinned_account(7), None);
        pool.pin_conversation(7, "b");
        assert_eq!(pool.pinned_account(7).as_deref(), Some("b"));
        pool.retain(&["a".to_string()]);
        assert_eq!(pool.pinned_account(7), None);
    }

    #[test]
    fn order_puts_active_first_and_skips_cooling_accounts() {
        let pool = Pool::default();
        pool.set_active("b");
        pool.start_cooldown(
            "c",
            Duration::from_secs(30),
            CooldownKind::RateLimited,
            "429",
        );
        let (ready, shortest) = pool.order(vec!["a", "b", "c"], |id| id, None);
        assert_eq!(ready, vec!["b", "a"]);
        assert!(shortest.is_some());
    }

    #[test]
    fn all_cooling_reports_the_shortest_wait() {
        let pool = Pool::default();
        pool.start_cooldown("a", Duration::from_secs(90), CooldownKind::RateLimited, "x");
        pool.start_cooldown("b", Duration::from_secs(20), CooldownKind::Rejected, "y");
        let (ready, shortest) = pool.order(vec!["a", "b"], |id| id, None);
        assert!(ready.is_empty());
        assert!(shortest.unwrap() <= Duration::from_secs(20));
    }

    #[test]
    fn retry_after_accepts_seconds_only() {
        assert_eq!(
            parse_retry_after(Some(" 12 ")),
            Some(Duration::from_secs(12))
        );
        assert_eq!(
            parse_retry_after(Some("Wed, 21 Oct 2026 07:28:00 GMT")),
            None
        );
        assert_eq!(parse_retry_after(None), None);
    }
}
