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
/// Failures per minute, over all names, from which on the daemon considers
/// itself under attack.
const GLOBAL_LOGIN_FAILURES: u32 = 128;
/// Failures in a row that put a name on hold, normally and under attack.
const NAME_FAILURES: u32 = 10;
const NAME_FAILURES_UNDER_ATTACK: u32 = 3;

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
    accounts: HashMap<String, LoginWindow>,
    /// Names nobody has an account under. They are put on hold like the others,
    /// or the difference would tell which accounts exist, but anybody can think
    /// up more without end: only the last [`MAX_KEYS`] are remembered, and they
    /// must not push out an account.
    made_up: HashMap<String, LoginWindow>,
    global: RequestWindow,
}

impl LoginLimits {
    fn window(&self, username: &str) -> Option<&LoginWindow> {
        self.accounts
            .get(username)
            .or_else(|| self.made_up.get(username))
    }
}

impl LoginWindow {
    fn ends_at(&self) -> u64 {
        self.cooldown_until
            .unwrap_or(self.started_at.saturating_add(LOGIN_WINDOW.as_secs()))
    }
}

#[derive(Default)]
pub struct RateLimiter {
    logins: Mutex<LoginLimits>,
    mutations: Mutex<HashMap<String, RequestWindow>>,
}

impl RateLimiter {
    /// Seconds until a sign-in under this name may be tried, or `None` for now.
    ///
    /// Guessing at many names at once makes each of them more sensitive but
    /// never locks out one that nobody has guessed at: an attacker must not be
    /// able to keep everybody from signing in.
    pub fn allow_login(&self, username: &str) -> Option<u64> {
        let now = now_secs();
        let limits = self.logins.lock();
        let window = limits.window(username)?;
        let attack_ends = limits.global.started_at.saturating_add(GLOBAL_LOGIN_WINDOW);
        let attacked = limits.global.requests >= GLOBAL_LOGIN_FAILURES && window.ends_at() > now;
        let sensitive = attacked && window.failures >= NAME_FAILURES_UNDER_ATTACK;
        let until = window
            .cooldown_until
            .into_iter()
            .chain(sensitive.then_some(attack_ends))
            .max()?;
        (until > now).then(|| until - now)
    }

    /// `known` says whether there is an account by this name.
    pub fn record_login_failure(&self, username: &str, known: bool) {
        let now = now_secs();
        let mut limits = self.logins.lock();
        if limits.global.started_at.saturating_add(GLOBAL_LOGIN_WINDOW) <= now {
            limits.global = RequestWindow {
                started_at: now,
                requests: 0,
            };
        }
        limits.global.requests = limits.global.requests.saturating_add(1);
        let names = if known {
            &mut limits.accounts
        } else {
            &mut limits.made_up
        };
        names.retain(|_, window| window.ends_at() > now);
        if !known && names.len() >= MAX_KEYS && !names.contains_key(username) {
            let oldest = names.iter().min_by_key(|(_, window)| window.started_at);
            if let Some(oldest) = oldest.map(|(name, _)| name.clone()) {
                names.remove(&oldest);
            }
        }
        let entry = names.entry(username.to_string()).or_insert(LoginWindow {
            started_at: now,
            failures: 0,
            cooldown_until: None,
        });
        entry.failures = entry.failures.saturating_add(1);
        if entry.failures >= NAME_FAILURES {
            entry.cooldown_until = Some(now.saturating_add(LOGIN_COOLDOWN.as_secs()));
        }
    }

    pub fn record_login_success(&self, username: &str) {
        self.logins.lock().accounts.remove(username);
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
            limiter.record_login_failure("alice", true);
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
    fn guessing_at_many_names_locks_out_nobody_else() {
        let limiter = RateLimiter::default();
        for _ in 0..10 {
            limiter.record_login_failure("alice", true);
        }
        limiter.record_login_failure("bob", true);
        for _ in 0..3 {
            limiter.record_login_failure("carol", true);
        }
        assert!(limiter.allow_login("carol").is_none(), "nothing going on");
        for n in 0..=super::MAX_KEYS {
            limiter.record_login_failure(&format!("made-up-{n}"), false);
        }

        assert!(limiter.allow_login("alice").is_some(), "still on hold");
        assert!(limiter.allow_login("carol").is_some(), "more sensitive now");
        assert!(limiter.allow_login("bob").is_none(), "one typo");
        assert!(limiter.allow_login("dave").is_none(), "never guessed at");
        let limits = limiter.logins.lock();
        assert_eq!(limits.accounts.len(), 3);
        assert_eq!(limits.made_up.len(), super::MAX_KEYS);
    }

    #[test]
    fn a_name_without_an_account_is_put_on_hold_like_any_other() {
        let limiter = RateLimiter::default();
        for _ in 0..10 {
            assert!(limiter.allow_login("nobody").is_none());
            limiter.record_login_failure("nobody", false);
        }
        assert!(limiter.allow_login("nobody").is_some());
    }
}
