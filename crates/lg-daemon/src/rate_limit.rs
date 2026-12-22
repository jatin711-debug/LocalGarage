//! Small process-local rate limiters for credential and administrator paths.
//!
//! These counters are deliberately not journaled: they protect the current
//! process and expire naturally. Cloudflare or another edge should provide the
//! complementary distributed limit when the daemon is publicly reachable.

use parking_lot::Mutex;
use std::collections::HashMap;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const LOGIN_WINDOW: Duration = Duration::from_secs(15 * 60);
const LOGIN_COOLDOWN: Duration = Duration::from_secs(5 * 60);
const MUTATION_WINDOW: Duration = Duration::from_secs(10 * 60);
const MAX_KEYS: usize = 4096;
const GLOBAL_LOGIN_WINDOW: u64 = 60;
const GLOBAL_LOGIN_FAILURES: u32 = 128;

#[derive(Debug, Clone, Copy)]
struct LoginWindow {
    started_at: u64,
    failures: u32,
    cooldown_until: Option<u64>,
}

#[derive(Debug, Clone, Copy, Default)]
struct RequestWindow {
    started_at: u64,
    requests: u32,
}

#[derive(Default)]
struct LoginLimits {
    by_name: HashMap<String, LoginWindow>,
    global: RequestWindow,
}

#[derive(Default)]
pub struct RateLimiter {
    logins: Mutex<LoginLimits>,
    mutations: Mutex<HashMap<String, RequestWindow>>,
}

impl RateLimiter {
    pub fn allow_login(&self, username: &str) -> Option<u64> {
        let now = now_secs();
        let limits = self.logins.lock();
        let global_until = limits.global.started_at.saturating_add(GLOBAL_LOGIN_WINDOW);
        let account_until = limits
            .by_name
            .get(username)
            .and_then(|entry| entry.cooldown_until);
        let until = account_until
            .into_iter()
            .chain((limits.global.requests >= GLOBAL_LOGIN_FAILURES).then_some(global_until))
            .max()?;
        (until > now).then(|| until - now)
    }

    pub fn record_login_failure(&self, username: &str) {
        let now = now_secs();
        let mut limits = self.logins.lock();
        if limits.global.started_at.saturating_add(GLOBAL_LOGIN_WINDOW) <= now {
            limits.global = RequestWindow {
                started_at: now,
                requests: 0,
            };
        }
        limits.global.requests = limits.global.requests.saturating_add(1);
        // Allocate only on failure. At the cap keep all live windows and
        // charge the shared budget for any new name already in flight.
        limits.by_name.retain(|_, window| {
            window
                .cooldown_until
                .unwrap_or(window.started_at.saturating_add(LOGIN_WINDOW.as_secs()))
                > now
        });
        if limits.by_name.len() >= MAX_KEYS && !limits.by_name.contains_key(username) {
            limits.global.requests = GLOBAL_LOGIN_FAILURES;
            return;
        }
        let entry = limits
            .by_name
            .entry(username.to_string())
            .or_insert(LoginWindow {
                started_at: now,
                failures: 0,
                cooldown_until: None,
            });
        entry.failures = entry.failures.saturating_add(1);
        if entry.failures >= 10 {
            entry.cooldown_until = Some(now.saturating_add(LOGIN_COOLDOWN.as_secs()));
        }
    }

    pub fn record_login_success(&self, username: &str) {
        self.logins.lock().by_name.remove(username);
    }

    /// Return the number of seconds to wait when the administrator mutation
    /// budget is exhausted.
    pub fn allow_mutation(&self, account_id: &str) -> Option<u64> {
        let now = now_secs();
        let mut entries = self.mutations.lock();
        prune_mutations(&mut entries, now);
        let entry = entries
            .entry(account_id.to_string())
            .or_insert(RequestWindow {
                started_at: now,
                requests: 0,
            });
        if entry.started_at.saturating_add(MUTATION_WINDOW.as_secs()) <= now {
            *entry = RequestWindow {
                started_at: now,
                requests: 0,
            };
        }
        if entry.requests >= 30 {
            Some(
                entry
                    .started_at
                    .saturating_add(MUTATION_WINDOW.as_secs())
                    .saturating_sub(now)
                    .max(1),
            )
        } else {
            entry.requests = entry.requests.saturating_add(1);
            None
        }
    }
}

fn prune_mutations(entries: &mut HashMap<String, RequestWindow>, now: u64) {
    entries.retain(|_, value| value.started_at.saturating_add(MUTATION_WINDOW.as_secs()) > now);
    while entries.len() > MAX_KEYS {
        if let Some(oldest) = entries
            .iter()
            .min_by_key(|(_, value)| value.started_at)
            .map(|(key, _)| key.clone())
        {
            entries.remove(&oldest);
        } else {
            break;
        }
    }
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

#[cfg(test)]
mod tests {
    use super::RateLimiter;

    #[test]
    fn login_budget_enters_cooldown() {
        let limiter = RateLimiter::default();
        for _ in 0..10 {
            assert!(limiter.allow_login("alice").is_none());
            limiter.record_login_failure("alice");
        }
        assert!(limiter.allow_login("alice").is_some());
        limiter.record_login_success("alice");
        assert!(limiter.allow_login("alice").is_none());
    }

    #[test]
    fn mutation_budget_is_per_account() {
        let limiter = RateLimiter::default();
        for _ in 0..30 {
            assert!(limiter.allow_mutation("a").is_none());
        }
        assert!(limiter.allow_mutation("a").is_some());
        assert!(limiter.allow_mutation("b").is_none());
    }

    #[test]
    fn new_names_cannot_evict_live_login_windows() {
        let limiter = RateLimiter::default();
        for _ in 0..10 {
            limiter.record_login_failure("alice");
        }
        for n in 0..=super::MAX_KEYS {
            assert!(limiter.allow_login(&n.to_string()).is_none());
        }
        assert_eq!(limiter.logins.lock().by_name.len(), 1);
        for n in 0..=super::MAX_KEYS {
            limiter.record_login_failure(&n.to_string());
        }
        assert!(limiter.allow_login("new-name").is_some());
        let mut limits = limiter.logins.lock();
        assert_eq!(limits.by_name.len(), super::MAX_KEYS);
        limits.global.started_at = 0;
        drop(limits);
        assert!(limiter.allow_login("alice").is_some());
        assert!(limiter.allow_login("new-name").is_none());
    }
}
