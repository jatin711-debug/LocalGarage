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

#[derive(Debug, Clone, Copy)]
struct LoginWindow {
    started_at: u64,
    failures: u32,
    cooldown_until: Option<u64>,
}

#[derive(Debug, Clone, Copy)]
struct MutationWindow {
    started_at: u64,
    requests: u32,
}

#[derive(Default)]
pub struct RateLimiter {
    logins: Mutex<HashMap<String, LoginWindow>>,
    mutations: Mutex<HashMap<String, MutationWindow>>,
}

impl RateLimiter {
    pub fn allow_login(&self, username: &str) -> Option<u64> {
        let now = now_secs();
        let mut entries = self.logins.lock();
        prune_logins(&mut entries, now);
        let entry = entries.entry(username.to_string()).or_insert(LoginWindow {
            started_at: now,
            failures: 0,
            cooldown_until: None,
        });
        if entry.started_at.saturating_add(LOGIN_WINDOW.as_secs()) <= now {
            *entry = LoginWindow {
                started_at: now,
                failures: 0,
                cooldown_until: None,
            };
        }
        entry
            .cooldown_until
            .filter(|until| *until > now)
            .map(|until| until.saturating_sub(now))
    }

    pub fn record_login_failure(&self, username: &str) {
        let now = now_secs();
        let mut entries = self.logins.lock();
        prune_logins(&mut entries, now);
        let entry = entries.entry(username.to_string()).or_insert(LoginWindow {
            started_at: now,
            failures: 0,
            cooldown_until: None,
        });
        if entry.started_at.saturating_add(LOGIN_WINDOW.as_secs()) <= now {
            entry.started_at = now;
            entry.failures = 0;
            entry.cooldown_until = None;
        }
        entry.failures = entry.failures.saturating_add(1);
        if entry.failures >= 10 {
            entry.cooldown_until = Some(now.saturating_add(LOGIN_COOLDOWN.as_secs()));
        }
    }

    pub fn record_login_success(&self, username: &str) {
        self.logins.lock().remove(username);
    }

    /// Return the number of seconds to wait when the administrator mutation
    /// budget is exhausted.
    pub fn allow_mutation(&self, account_id: &str) -> Option<u64> {
        let now = now_secs();
        let mut entries = self.mutations.lock();
        prune_mutations(&mut entries, now);
        let entry = entries
            .entry(account_id.to_string())
            .or_insert(MutationWindow {
                started_at: now,
                requests: 0,
            });
        if entry.started_at.saturating_add(MUTATION_WINDOW.as_secs()) <= now {
            *entry = MutationWindow {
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

fn prune_logins(entries: &mut HashMap<String, LoginWindow>, now: u64) {
    entries.retain(|_, value| {
        value
            .cooldown_until
            .unwrap_or(value.started_at.saturating_add(LOGIN_WINDOW.as_secs()))
            > now
    });
    trim_entries(entries);
}

fn prune_mutations(entries: &mut HashMap<String, MutationWindow>, now: u64) {
    entries.retain(|_, value| value.started_at.saturating_add(MUTATION_WINDOW.as_secs()) > now);
    trim_entries(entries);
}

fn trim_entries<T>(entries: &mut HashMap<String, T>) {
    while entries.len() > MAX_KEYS {
        if let Some(key) = entries.keys().next().cloned() {
            entries.remove(&key);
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
}
