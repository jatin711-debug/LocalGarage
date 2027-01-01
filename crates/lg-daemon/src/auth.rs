//! Bearer tokens.
//!
//! Tokens are 32 bytes of entropy, and only their BLAKE3 hash is stored. That is
//! deliberately not a password KDF: argon2 and friends exist to make *guessable*
//! secrets expensive to attack, and there is nothing to guess here. Stretching a
//! uniformly random 256-bit value buys nothing and costs latency on every
//! request.
//!
//! Hashes live in journaled config, so they survive an index rebuild and
//! replicate with everything else when a second node arrives.

use lg_core::engine::Engine;
use lg_core::journal::SecurityEvent;
use lg_core::{Blake3, Result};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// Config key prefix under which token hashes are stored.
pub const TOKEN_PREFIX: &str = "auth.token.";
/// Tokens under this prefix may read replication history and chunks. They are
/// intentionally separate from ordinary API credentials.
pub const REPLICATION_TOKEN_PREFIX: &str = "auth.replication.";
/// Tokens under this prefix may deliver records and chunks to a node that
/// accepts synchronous replication. Reading history and writing it are
/// separate authorities: a pull credential never grants a push.
pub const REPLICATION_PUSH_TOKEN_PREFIX: &str = "auth.replication_push.";

/// Config key prefix under which drop tokens are stored.
pub const DROP_TOKEN_PREFIX: &str = "drop.token.";
/// Journaled account records. The password is stored only as an Argon2id
/// verifier; plaintext passwords never enter the journal or the index.
pub const ACCOUNT_PREFIX: &str = "auth.account.";
/// Journaled user-scoped API credentials.
pub const USER_TOKEN_PREFIX: &str = "auth.user-token.";

/// Labels are typed by people and shown in lists.
const MAX_LABEL_CHARS: usize = 100;

const SESSION_TTL_MS: u64 = 12 * 60 * 60 * 1000;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Account {
    pub id: String,
    pub username: String,
    pub password_hash: String,
    pub role: String,
    pub enabled: bool,
    pub quota_bytes: Option<u64>,
    #[serde(default)]
    pub must_change_password: bool,
    /// Deleted, not only turned off: its password is gone. Setting a new one
    /// makes it an account that is turned off. Its files are still there.
    #[serde(default)]
    pub deleted: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct UserToken {
    pub id: String,
    pub label: String,
    pub account_id: String,
    pub hash: String,
    pub scopes: Vec<String>,
    pub enabled: bool,
}

/// What a bearer credential may be used for.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TokenKind {
    /// Acts for one account, with that account's role.
    #[default]
    Account,
    /// Acts for the node itself: a full administrator without an account.
    Node,
    /// Reads replication history and payloads, nothing else.
    Replication,
    /// Delivers replicated history to a node that accepts it.
    ReplicationPush,
}

impl TokenKind {
    /// Where credentials identified by their label live, and the name their
    /// audit events carry. Account tokens have ids of their own.
    fn labelled(self) -> Option<(&'static str, &'static str)> {
        match self {
            TokenKind::Account => None,
            TokenKind::Node => Some((TOKEN_PREFIX, "token")),
            TokenKind::Replication => Some((REPLICATION_TOKEN_PREFIX, "replication_token")),
            TokenKind::ReplicationPush => {
                Some((REPLICATION_PUSH_TOKEN_PREFIX, "replication_push_token"))
            }
        }
    }

    /// The prefix of such a credential's id, e.g. `node` in `node:laptop`.
    fn id_prefix(self) -> &'static str {
        match self {
            TokenKind::Account => "tok",
            TokenKind::Node => "node",
            TokenKind::Replication => "replication",
            TokenKind::ReplicationPush => "replication_push",
        }
    }
}

/// A credential as administrators see it. The secret is not kept anywhere.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokenInfo {
    /// Names exactly one credential: `tok_…`, or `<kind>:<label>`.
    pub id: String,
    pub kind: TokenKind,
    pub label: String,
    /// The account an account token acts for.
    pub username: Option<String>,
    pub scopes: Vec<String>,
    /// False once revoked, or while its account is disabled.
    pub enabled: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Principal {
    pub account_id: Option<String>,
    pub username: String,
    pub role: String,
    pub scopes: Vec<String>,
    pub must_change_password: bool,
}

impl Principal {
    pub fn is_admin(&self) -> bool {
        self.role == "admin"
    }

    pub fn can(&self, scope: &str) -> bool {
        self.is_admin() || self.scopes.iter().any(|s| s == "*" || s == scope)
    }

    pub fn owner_prefix(&self) -> Option<String> {
        self.account_id.as_ref().map(|id| format!("users/{id}"))
    }
}

#[derive(Debug, Clone)]
struct Session {
    csrf: String,
    account_id: String,
    expires_at_unix_ms: u64,
}

/// A minted token. The secret half is returned exactly once and never stored.
pub struct MintedToken {
    pub label: String,
    pub secret: String,
}

fn make_security_event(
    actor_account_id: Option<&str>,
    target_account_id: Option<&str>,
    target_token_id: Option<&str>,
    action: &str,
    detail: &str,
) -> Result<SecurityEvent> {
    Ok(SecurityEvent {
        event_id: format!("evt_{}", &random_secret()?[..16]),
        actor_account_id: actor_account_id.map(str::to_string),
        target_account_id: target_account_id.map(str::to_string),
        target_token_id: target_token_id.map(str::to_string),
        action: action.to_string(),
        result: "success".to_string(),
        created_at_unix_ms: crate::now_unix_ms(),
        correlation_id: format!("op_{}", &random_secret()?[..16]),
        detail: detail.to_string(),
    })
}

pub fn security_event(
    actor_account_id: Option<&str>,
    target_account_id: Option<&str>,
    target_token_id: Option<&str>,
    action: &str,
    detail: &str,
) -> Result<SecurityEvent> {
    make_security_event(
        actor_account_id,
        target_account_id,
        target_token_id,
        action,
        detail,
    )
}

fn commit_config_with_event<D, C>(
    engine: &mut Engine<D, C>,
    key: String,
    value: String,
    event: SecurityEvent,
) -> Result<()>
where
    D: lg_core::durability::Durability + Clone,
    C: lg_core::chunk::Chunker,
{
    engine.set_configs_with_security_event(&[(key, value)], event)?;
    Ok(())
}

fn commit_configs_with_event<D, C>(
    engine: &mut Engine<D, C>,
    entries: Vec<(String, String)>,
    event: SecurityEvent,
) -> Result<()>
where
    D: lg_core::durability::Durability + Clone,
    C: lg_core::chunk::Chunker,
{
    engine.set_configs_with_security_event(&entries, event)?;
    Ok(())
}

/// A capability token for browser-based ephemeral uploads ("Magic Drop").
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct DropToken {
    pub id: String,
    pub label: String,
    pub prefix: String,
    pub created_at_unix_ms: u64,
    pub expires_at_unix_ms: u64,
    pub max_bytes: Option<u64>,
    pub bytes_uploaded: u64,
}

impl DropToken {
    pub fn is_expired(&self, now_ms: u64) -> bool {
        now_ms >= self.expires_at_unix_ms
    }

    pub fn has_quota(&self, incoming_bytes: u64) -> bool {
        if let Some(max) = self.max_bytes {
            self.bytes_uploaded.saturating_add(incoming_bytes) <= max
        } else {
            true
        }
    }
}

/// Re-derive the in-memory credential view after a replicated record that
/// changes credentials, keeping node-local browser sessions and live drop
/// reservations. Sessions of accounts that were disabled, removed, or given
/// a new password are revoked, as the primary does locally.
///
/// Call with the engine still held after applying `record`, so authorization
/// changes in the same order as the durable history.
pub fn refresh_after_replicated<D, C>(
    tokens: &parking_lot::RwLock<TokenStore>,
    record: &lg_core::journal::Record,
    engine: &Engine<D, C>,
) -> Result<()>
where
    D: lg_core::durability::Durability + Clone,
    C: lg_core::chunk::Chunker,
{
    let lg_core::journal::Record::ConfigSet(set) = record else {
        return Ok(());
    };
    let credential_key = [
        TOKEN_PREFIX,
        REPLICATION_TOKEN_PREFIX,
        REPLICATION_PUSH_TOKEN_PREFIX,
        ACCOUNT_PREFIX,
        USER_TOKEN_PREFIX,
        DROP_TOKEN_PREFIX,
    ]
    .iter()
    .any(|prefix| set.key.starts_with(prefix));
    if !credential_key {
        return Ok(());
    }
    let fresh = TokenStore::load(engine)?;
    let mut current = tokens.write();
    current.replace_credentials(fresh);
    Ok(())
}

/// Maximum number of active node-local browser sessions held in memory, and how
/// many of them one account may have, so that nobody signs others out by signing
/// in over and over. The oldest one ends.
const MAX_ACTIVE_SESSIONS: usize = 4096;
const MAX_SESSIONS_PER_ACCOUNT: usize = 64;

pub struct TokenStore {
    /// Legacy node tokens keyed by BLAKE3 digest of the secret -> label.
    tokens_by_hash: HashMap<Blake3, String>,
    /// Replication pull tokens keyed by BLAKE3 digest -> label.
    replication_pull_by_hash: HashMap<Blake3, String>,
    /// Replication push tokens keyed by BLAKE3 digest -> label.
    replication_push_by_hash: HashMap<Blake3, String>,
    accounts: Vec<Account>,
    accounts_by_id: HashMap<String, usize>,
    accounts_by_username: HashMap<String, usize>,
    user_tokens: Vec<UserToken>,
    /// Enabled/disabled user tokens keyed by BLAKE3 digest -> index in `user_tokens`.
    user_tokens_by_hash: HashMap<Blake3, usize>,
    /// Browser sessions keyed by the BLAKE3 digest of their secret, so the
    /// per-request lookup is a read-only map probe rather than a scan under
    /// the write lock.
    sessions: HashMap<Blake3, Session>,
    /// Active drop tokens
    drop_tokens: Vec<DropToken>,
    drop_tokens_by_id: HashMap<String, usize>,
    /// Bytes admitted by live requests, separate from committed journal usage
    /// and guarded by its own mutex so streaming chunked drops never take the
    /// outer token write lock.
    drop_reservations: parking_lot::Mutex<HashMap<String, u64>>,
}

impl TokenStore {
    pub fn load<D, C>(engine: &Engine<D, C>) -> Result<Self>
    where
        D: lg_core::durability::Durability + Clone,
        C: lg_core::chunk::Chunker,
    {
        let mut tokens_by_hash = HashMap::new();
        for (key, value) in engine.config_prefix(TOKEN_PREFIX)? {
            let label = key.trim_start_matches(TOKEN_PREFIX).to_string();
            if let Some(hash) = Blake3::from_hex(&value) {
                tokens_by_hash.insert(hash, label);
            }
        }

        let mut replication_pull_by_hash = HashMap::new();
        for (key, value) in engine.config_prefix(REPLICATION_TOKEN_PREFIX)? {
            let label = key.trim_start_matches(REPLICATION_TOKEN_PREFIX).to_string();
            if let Some(hash) = Blake3::from_hex(&value) {
                replication_pull_by_hash.insert(hash, label);
            }
        }

        let mut replication_push_by_hash = HashMap::new();
        for (key, value) in engine.config_prefix(REPLICATION_PUSH_TOKEN_PREFIX)? {
            let label = key
                .trim_start_matches(REPLICATION_PUSH_TOKEN_PREFIX)
                .to_string();
            if let Some(hash) = Blake3::from_hex(&value) {
                replication_push_by_hash.insert(hash, label);
            }
        }

        let mut accounts = Vec::new();
        for (_, value) in engine.config_prefix(ACCOUNT_PREFIX)? {
            if let Ok(account) = serde_json::from_str::<Account>(&value) {
                accounts.push(account);
            }
        }

        let mut user_tokens = Vec::new();
        for (_, value) in engine.config_prefix(USER_TOKEN_PREFIX)? {
            if let Ok(token) = serde_json::from_str::<UserToken>(&value) {
                user_tokens.push(token);
            }
        }

        let mut drop_tokens = Vec::new();
        for (_, value) in engine.config_prefix(DROP_TOKEN_PREFIX)? {
            if let Ok(token) = serde_json::from_str::<DropToken>(&value) {
                drop_tokens.push(token);
            }
        }
        for token in &mut drop_tokens {
            token.bytes_uploaded = engine.quota_usage(&token.id)?;
        }

        let mut store = TokenStore {
            tokens_by_hash,
            replication_pull_by_hash,
            replication_push_by_hash,
            accounts,
            accounts_by_id: HashMap::new(),
            accounts_by_username: HashMap::new(),
            user_tokens,
            user_tokens_by_hash: HashMap::new(),
            sessions: HashMap::new(),
            drop_tokens,
            drop_tokens_by_id: HashMap::new(),
            drop_reservations: parking_lot::Mutex::new(HashMap::new()),
        };
        store.rebuild_indexes();
        Ok(store)
    }

    fn rebuild_indexes(&mut self) {
        self.accounts_by_id.clear();
        self.accounts_by_username.clear();
        for (idx, account) in self.accounts.iter().enumerate() {
            self.accounts_by_id.insert(account.id.clone(), idx);
            self.accounts_by_username
                .insert(account.username.clone(), idx);
        }

        self.user_tokens_by_hash.clear();
        for (idx, token) in self.user_tokens.iter().enumerate() {
            if let Some(hash) = Blake3::from_hex(&token.hash) {
                self.user_tokens_by_hash.insert(hash, idx);
            }
        }

        self.drop_tokens_by_id.clear();
        for (idx, token) in self.drop_tokens.iter().enumerate() {
            self.drop_tokens_by_id.insert(token.id.clone(), idx);
        }
    }

    pub fn is_empty(&self) -> bool {
        self.tokens_by_hash.is_empty() && self.accounts.is_empty()
    }

    pub fn len(&self) -> usize {
        self.tokens_by_hash.len() + self.user_tokens.iter().filter(|t| t.enabled).count()
    }

    pub fn labels(&self) -> Vec<&str> {
        self.tokens_by_hash
            .values()
            .map(String::as_str)
            .chain(
                self.user_tokens
                    .iter()
                    .filter(|t| t.enabled)
                    .map(|t| t.label.as_str()),
            )
            .collect()
    }

    /// Every credential, sorted by kind and label.
    pub fn token_infos(&self) -> Vec<TokenInfo> {
        let labelled = |kind: TokenKind, labels: &HashMap<Blake3, String>| {
            labels
                .values()
                .map(|label| TokenInfo {
                    id: format!("{}:{label}", kind.id_prefix()),
                    kind,
                    label: label.clone(),
                    username: None,
                    scopes: Vec::new(),
                    enabled: true,
                })
                .collect::<Vec<_>>()
        };
        let mut infos = labelled(TokenKind::Node, &self.tokens_by_hash);
        infos.extend(labelled(
            TokenKind::Replication,
            &self.replication_pull_by_hash,
        ));
        infos.extend(labelled(
            TokenKind::ReplicationPush,
            &self.replication_push_by_hash,
        ));
        infos.extend(self.user_tokens.iter().map(|token| {
            let account = self.account_by_id(&token.account_id);
            TokenInfo {
                id: token.id.clone(),
                kind: TokenKind::Account,
                label: token.label.clone(),
                username: account.map(|account| account.username.clone()),
                scopes: token.scopes.clone(),
                enabled: token.enabled && account.is_some_and(|account| account.enabled),
            }
        }));
        infos.sort_by(|a, b| (a.kind as u8, &a.label, &a.id).cmp(&(b.kind as u8, &b.label, &b.id)));
        infos
    }

    /// Returns the label of the matching token, if any.
    pub fn verify(&self, presented: &str) -> Option<&str> {
        let presented = Blake3::of(presented.as_bytes());
        self.tokens_by_hash.get(&presented).map(String::as_str)
    }

    /// Authenticate a bearer credential and return its account scope.
    pub fn principal_for_token(&self, presented: &str) -> Option<Principal> {
        let presented_hash = Blake3::of(presented.as_bytes());
        if let Some(&token_idx) = self.user_tokens_by_hash.get(&presented_hash) {
            let token = self.user_tokens.get(token_idx)?;
            if token.enabled {
                let &account_idx = self.accounts_by_id.get(&token.account_id)?;
                let account = self.accounts.get(account_idx)?;
                if account.enabled {
                    return Some(Principal {
                        account_id: Some(account.id.clone()),
                        username: account.username.clone(),
                        role: account.role.clone(),
                        scopes: token.scopes.clone(),
                        must_change_password: account.must_change_password,
                    });
                }
            }
        }

        if self.tokens_by_hash.contains_key(&presented_hash) {
            return Some(Principal {
                account_id: None,
                username: "legacy-admin".to_string(),
                role: "admin".to_string(),
                scopes: vec!["*".to_string()],
                must_change_password: false,
            });
        }
        None
    }

    pub fn principal_for_replication(&self, presented: &str) -> Option<Principal> {
        if self.verify_replication(presented).is_some() {
            return Some(Principal {
                account_id: None,
                username: "replication".to_string(),
                role: "replication".to_string(),
                scopes: vec!["replication".to_string()],
                must_change_password: false,
            });
        }
        None
    }

    pub fn account_by_username(&self, username: &str) -> Option<&Account> {
        let normalized = normalize_username(username).ok()?;
        let &idx = self.accounts_by_username.get(&normalized)?;
        self.accounts.get(idx)
    }

    pub fn account_by_id(&self, id: &str) -> Option<&Account> {
        let &idx = self.accounts_by_id.get(id)?;
        self.accounts.get(idx)
    }

    pub fn accounts(&self) -> &[Account] {
        &self.accounts
    }

    pub fn user_tokens(&self) -> &[UserToken] {
        &self.user_tokens
    }

    pub fn add_account(&mut self, account: Account) {
        if let Some(&idx) = self.accounts_by_id.get(&account.id) {
            let old_username = self.accounts[idx].username.clone();
            if old_username != account.username {
                self.accounts_by_username.remove(&old_username);
                self.accounts_by_username
                    .insert(account.username.clone(), idx);
            }
            self.accounts[idx] = account;
        } else {
            let idx = self.accounts.len();
            self.accounts_by_id.insert(account.id.clone(), idx);
            self.accounts_by_username
                .insert(account.username.clone(), idx);
            self.accounts.push(account);
        }
    }

    pub fn add_user_token(&mut self, token: UserToken) {
        if let Some(pos) = self.user_tokens.iter().position(|t| t.id == token.id) {
            if let Some(old_hash) = Blake3::from_hex(&self.user_tokens[pos].hash) {
                self.user_tokens_by_hash.remove(&old_hash);
            }
            if let Some(new_hash) = Blake3::from_hex(&token.hash) {
                self.user_tokens_by_hash.insert(new_hash, pos);
            }
            self.user_tokens[pos] = token;
        } else {
            let idx = self.user_tokens.len();
            if let Some(hash) = Blake3::from_hex(&token.hash) {
                self.user_tokens_by_hash.insert(hash, idx);
            }
            self.user_tokens.push(token);
        }
    }

    pub fn revoke_account_tokens(&mut self, account_id: &str) {
        for token in &mut self.user_tokens {
            if token.account_id == account_id {
                token.enabled = false;
            }
        }
    }

    /// Adopt freshly loaded durable credentials, keeping node-local sessions
    /// and reservations, and revoking sessions whose account no longer
    /// permits them.
    pub(crate) fn replace_credentials(&mut self, fresh: TokenStore) {
        let stale_accounts: Vec<String> = self
            .accounts
            .iter()
            .filter(|old| {
                !fresh
                    .account_by_id(&old.id)
                    .is_some_and(|new| new.enabled && new.password_hash == old.password_hash)
            })
            .map(|account| account.id.clone())
            .collect();
        self.tokens_by_hash = fresh.tokens_by_hash;
        self.replication_pull_by_hash = fresh.replication_pull_by_hash;
        self.replication_push_by_hash = fresh.replication_push_by_hash;
        self.accounts = fresh.accounts;
        self.accounts_by_id = fresh.accounts_by_id;
        self.accounts_by_username = fresh.accounts_by_username;
        self.user_tokens = fresh.user_tokens;
        self.user_tokens_by_hash = fresh.user_tokens_by_hash;
        self.drop_tokens = fresh.drop_tokens;
        self.drop_tokens_by_id = fresh.drop_tokens_by_id;
        for account_id in stale_accounts {
            self.revoke_account_sessions(&account_id);
        }
    }

    pub fn verify_password(&self, username: &str, password: &str) -> Option<Principal> {
        self.password_check(username).verify(password)
    }

    /// Capture what a password check needs, so the expensive Argon2 work can
    /// run after the store's lock is released. Unknown and disabled accounts
    /// are checked against a dummy hash inside [`PasswordCheck::verify`], so
    /// response time does not reveal which usernames exist and first-use dummy
    /// initialization never runs while holding the store lock.
    pub fn password_check(&self, username: &str) -> PasswordCheck {
        match self.account_by_username(username) {
            Some(account) if account.enabled => PasswordCheck {
                encoded: Some(account.password_hash.clone()),
                principal: Some(Principal {
                    account_id: Some(account.id.clone()),
                    username: account.username.clone(),
                    role: account.role.clone(),
                    scopes: vec!["objects:read".to_string(), "objects:write".to_string()],
                    must_change_password: account.must_change_password,
                }),
            },
            _ => PasswordCheck {
                encoded: None,
                principal: None,
            },
        }
    }

    /// Whether the account behind a verified check is still enabled with the
    /// same password hash. A disable or reset that landed while Argon2 ran
    /// must not be followed by a fresh session.
    pub fn password_check_is_current(&self, check: &PasswordCheck) -> bool {
        let (Some(principal), Some(encoded)) = (&check.principal, &check.encoded) else {
            return false;
        };
        let Some(account_id) = principal.account_id.as_deref() else {
            return false;
        };
        self.account_by_id(account_id)
            .is_some_and(|account| account.enabled && account.password_hash == *encoded)
    }

    pub fn create_session(&mut self, principal: &Principal) -> Result<(String, String, u64)> {
        let account_id = principal
            .account_id
            .clone()
            .ok_or_else(|| lg_core::Error::Encode("sessions require an account".to_string()))?;
        let session_secret = random_secret()?;
        let csrf = random_secret()?;
        let now = crate::now_unix_ms();
        let expires_at_unix_ms = now.saturating_add(SESSION_TTL_MS);
        // Expired sessions are refused on lookup; they are dropped here, in
        // amortized batches, rather than on every request.
        if self.sessions.len() >= SESSION_PRUNE_THRESHOLD {
            self.sessions.retain(|_, s| s.expires_at_unix_ms > now);
        }
        let own = self
            .sessions
            .values()
            .filter(|s| s.account_id == account_id);
        let crowded = own.count() >= MAX_SESSIONS_PER_ACCOUNT;
        if crowded || self.sessions.len() >= MAX_ACTIVE_SESSIONS {
            let oldest = self
                .sessions
                .iter()
                .filter(|(_, s)| !crowded || s.account_id == account_id)
                .min_by_key(|(_, s)| s.expires_at_unix_ms)
                .map(|(k, _)| *k);
            if let Some(oldest) = oldest {
                self.sessions.remove(&oldest);
            }
        }
        let id_hash = Blake3::of(session_secret.as_bytes());
        self.sessions.insert(
            id_hash,
            Session {
                csrf: csrf.clone(),
                account_id,
                expires_at_unix_ms,
            },
        );
        Ok((session_secret, csrf, expires_at_unix_ms))
    }

    /// Resolve a browser session. Read-only, so request authentication only
    /// needs the store's shared lock.
    pub fn session_principal(&self, session_secret: &str) -> Option<(Principal, String)> {
        let hash = Blake3::of(session_secret.as_bytes());
        let session = self.sessions.get(&hash)?;
        if session.expires_at_unix_ms <= crate::now_unix_ms() {
            return None;
        }
        let account = self.account_by_id(&session.account_id)?;
        if !account.enabled {
            return None;
        }
        Some((
            Principal {
                account_id: Some(account.id.clone()),
                username: account.username.clone(),
                role: account.role.clone(),
                scopes: vec!["objects:read".to_string(), "objects:write".to_string()],
                must_change_password: account.must_change_password,
            },
            session.csrf.clone(),
        ))
    }

    pub fn remove_session(&mut self, session_secret: &str) {
        let hash = Blake3::of(session_secret.as_bytes());
        self.sessions.remove(&hash);
    }

    /// Invalidate all browser sessions belonging to an account after an
    /// administrative disable or password reset.
    pub fn revoke_account_sessions(&mut self, account_id: &str) {
        self.sessions
            .retain(|_, session| session.account_id != account_id);
    }

    /// Invalidate every browser session of an account except `keep`, the
    /// secret of the session that changed the account's password. A session
    /// opened elsewhere with the old password must not outlive it.
    pub fn revoke_other_account_sessions(&mut self, account_id: &str, keep: Option<&str>) {
        let keep = keep.map(|secret| Blake3::of(secret.as_bytes()));
        self.sessions.retain(|hash, session| {
            session.account_id != account_id || keep.as_ref() == Some(hash)
        });
    }

    /// Verify a credential that may read replication history and chunks.
    pub fn verify_replication(&self, presented: &str) -> Option<&str> {
        let presented = Blake3::of(presented.as_bytes());
        self.replication_pull_by_hash
            .get(&presented)
            .map(String::as_str)
    }

    /// Verify a credential that may push history to a receiving node.
    pub fn verify_replication_push(&self, presented: &str) -> Option<&str> {
        let presented = Blake3::of(presented.as_bytes());
        self.replication_push_by_hash
            .get(&presented)
            .map(String::as_str)
    }

    /// Advance committed usage to a journal total. Out-of-order request
    /// completions must never lower the cumulative durable charge.
    pub fn reconcile_quota(&mut self, id: &str, durable_bytes: u64) {
        if let Some(&idx) = self.drop_tokens_by_id.get(id) {
            if let Some(token) = self.drop_tokens.get_mut(idx) {
                token.bytes_uploaded = token.bytes_uploaded.max(durable_bytes);
            }
        }
    }

    /// Retrieve a drop token by id.
    pub fn get_drop_token(&self, id: &str) -> Option<&DropToken> {
        let &idx = self.drop_tokens_by_id.get(id)?;
        self.drop_tokens.get(idx)
    }

    /// List all drop tokens.
    pub fn list_drop_tokens(&self) -> &[DropToken] {
        &self.drop_tokens
    }

    /// Record a freshly created drop token in the in-memory store.
    pub fn add_drop_token(&mut self, token: DropToken) {
        if let Some(&idx) = self.drop_tokens_by_id.get(&token.id) {
            self.drop_tokens[idx] = token;
        } else {
            let idx = self.drop_tokens.len();
            self.drop_tokens_by_id.insert(token.id.clone(), idx);
            self.drop_tokens.push(token);
        }
    }

    /// Try to atomically reserve quota for an incoming drop upload.
    /// Uses an internal reservation mutex so streaming chunked drops only need
    /// a shared read lock on the token store.
    pub fn try_reserve_quota(
        &self,
        id: &str,
        incoming_bytes: u64,
    ) -> std::result::Result<(), &'static str> {
        let Some(token) = self.get_drop_token(id) else {
            return Err("drop token not found");
        };
        let now = crate::now_unix_ms();
        if token.is_expired(now) {
            return Err("drop token has expired");
        }
        let mut reservations = self.drop_reservations.lock();
        if let Some(max) = token.max_bytes {
            let reserved = reservations.get(id).copied().unwrap_or(0);
            if token
                .bytes_uploaded
                .saturating_add(reserved)
                .saturating_add(incoming_bytes)
                > max
            {
                return Err("drop token storage quota exceeded");
            }
        }
        let reserved = reservations.entry(id.to_string()).or_default();
        *reserved = reserved.saturating_add(incoming_bytes);
        Ok(())
    }

    /// Release previously reserved quota if an upload fails or aborts.
    pub fn release_quota(&self, id: &str, bytes: u64) {
        if bytes == 0 {
            return;
        }
        let mut reservations = self.drop_reservations.lock();
        if let Some(reserved) = reservations.get_mut(id) {
            *reserved = reserved.saturating_sub(bytes);
            if *reserved == 0 {
                reservations.remove(id);
            }
        }
    }

    /// Increment uploaded bytes for a drop token.
    pub fn record_drop_upload(&mut self, id: &str, bytes: u64) {
        if let Some(&idx) = self.drop_tokens_by_id.get(id) {
            if let Some(token) = self.drop_tokens.get_mut(idx) {
                token.bytes_uploaded = token.bytes_uploaded.saturating_add(bytes);
            }
        }
    }
}

/// Mint a token and record its hash. The secret is returned once.
pub fn mint<D, C>(engine: &mut Engine<D, C>, label: &str) -> Result<MintedToken>
where
    D: lg_core::durability::Durability + Clone,
    C: lg_core::chunk::Chunker,
{
    mint_labelled(engine, TokenKind::Node, label, None)
}

/// Mint a credential that lets a synchronous-replication primary push history
/// into this node. Only meaningful on a node started with
/// `--accept-sync-replication`.
pub fn mint_replication_push<D, C>(engine: &mut Engine<D, C>, label: &str) -> Result<MintedToken>
where
    D: lg_core::durability::Durability + Clone,
    C: lg_core::chunk::Chunker,
{
    mint_labelled(engine, TokenKind::ReplicationPush, label, None)
}

/// Mint a token restricted to replication control-plane endpoints.
pub fn mint_replication<D, C>(engine: &mut Engine<D, C>, label: &str) -> Result<MintedToken>
where
    D: lg_core::durability::Durability + Clone,
    C: lg_core::chunk::Chunker,
{
    mint_labelled(engine, TokenKind::Replication, label, None)
}

/// Mint any kind of credential and attribute it to an administrator. The
/// secret is returned once, next to what was recorded.
pub fn mint_token<D, C>(
    engine: &mut Engine<D, C>,
    kind: TokenKind,
    label: &str,
    username: Option<&str>,
    actor_account_id: Option<&str>,
) -> Result<(TokenInfo, String)>
where
    D: lg_core::durability::Durability + Clone,
    C: lg_core::chunk::Chunker,
{
    let invalid = |message: &str| lg_core::Error::InvalidInput(message.to_string());
    let label = label.trim();
    if label.is_empty() || label.chars().count() > MAX_LABEL_CHARS {
        return Err(invalid("a token label must have 1 to 100 characters"));
    }
    if label.chars().any(char::is_control) {
        return Err(invalid("a token label must not contain control characters"));
    }
    let (id, secret) = match (kind, username) {
        (TokenKind::Account, Some(username)) => {
            let store = TokenStore::load(engine)?;
            let account = store
                .account_by_username(&normalize_username(username)?)
                .ok_or_else(|| {
                    lg_core::Error::NotFound(format!("account not found: {username}"))
                })?;
            mint_account_token(
                engine,
                account,
                label,
                vec!["objects:read".to_string(), "objects:write".to_string()],
                actor_account_id,
            )?
        }
        (TokenKind::Account, None) => {
            return Err(invalid("name the account the token is for"));
        }
        (_, Some(_)) => {
            return Err(invalid("only an account token belongs to an account"));
        }
        (_, None) => {
            let minted = mint_labelled(engine, kind, label, actor_account_id)?;
            (format!("{}:{label}", kind.id_prefix()), minted.secret)
        }
    };
    let info = TokenStore::load(engine)?
        .token_infos()
        .into_iter()
        .find(|info| info.id == id)
        .ok_or_else(|| lg_core::Error::NotFound(format!("token not found: {id}")))?;
    Ok((info, secret))
}

fn mint_labelled<D, C>(
    engine: &mut Engine<D, C>,
    kind: TokenKind,
    label: &str,
    actor_account_id: Option<&str>,
) -> Result<MintedToken>
where
    D: lg_core::durability::Durability + Clone,
    C: lg_core::chunk::Chunker,
{
    let Some((prefix, name)) = kind.labelled() else {
        return Err(lg_core::Error::InvalidInput(
            "an account token needs an account".to_string(),
        ));
    };
    let key = format!("{prefix}{label}");
    // The label is the identity. Replacing it would silently cut off whoever
    // holds the credential that has it now.
    if engine.config(&key)?.is_some_and(|hash| !hash.is_empty()) {
        return Err(lg_core::Error::InvalidInput(format!(
            "a token labelled {label:?} already exists; revoke it first or choose another label"
        )));
    }
    let secret = random_secret()?;
    let hash = Blake3::of(secret.as_bytes());
    let event = make_security_event(
        actor_account_id,
        None,
        None,
        &format!("{name}.minted"),
        "token minted",
    )?;
    commit_config_with_event(engine, key, hash.to_hex(), event)?;
    Ok(MintedToken {
        label: label.to_string(),
        secret,
    })
}

/// Create or replace an account in the journal. Account creation is an
/// administrative operation; the daemon never stores plaintext passwords.
pub fn create_account<D, C>(
    engine: &mut Engine<D, C>,
    username: &str,
    password: &str,
    role: &str,
    quota_bytes: Option<u64>,
) -> Result<Account>
where
    D: lg_core::durability::Durability + Clone,
    C: lg_core::chunk::Chunker,
{
    create_account_with_actor(engine, username, password, role, quota_bytes, None)
}

/// Create an account and attribute the journaled security event to an
/// administrator when one is known.
pub fn create_account_with_actor<D, C>(
    engine: &mut Engine<D, C>,
    username: &str,
    password: &str,
    role: &str,
    quota_bytes: Option<u64>,
    actor_account_id: Option<&str>,
) -> Result<Account>
where
    D: lg_core::durability::Durability + Clone,
    C: lg_core::chunk::Chunker,
{
    create_account_record(
        engine,
        username,
        password,
        role,
        quota_bytes,
        false,
        actor_account_id,
    )
}

/// Create a member account with a one-time password. The returned password is
/// never journaled and must be shown to the administrator exactly once.
pub fn create_temporary_account<D, C>(
    engine: &mut Engine<D, C>,
    username: &str,
    role: &str,
    quota_bytes: Option<u64>,
) -> Result<(Account, String)>
where
    D: lg_core::durability::Durability + Clone,
    C: lg_core::chunk::Chunker,
{
    create_account_with_temporary_password_with_actor(
        engine,
        username,
        role,
        quota_bytes,
        None,
        None,
    )
}

/// Create an account whose password must be changed on first login. The
/// plaintext is returned to the caller exactly once and is never journaled.
/// Supplying a password is useful for trusted automation; omitting it creates
/// a cryptographically random onboarding secret.
pub fn create_account_with_temporary_password<D, C>(
    engine: &mut Engine<D, C>,
    username: &str,
    role: &str,
    quota_bytes: Option<u64>,
    temporary_password: Option<&str>,
) -> Result<(Account, String)>
where
    D: lg_core::durability::Durability + Clone,
    C: lg_core::chunk::Chunker,
{
    create_account_with_temporary_password_with_actor(
        engine,
        username,
        role,
        quota_bytes,
        temporary_password,
        None,
    )
}

/// Generate a cryptographically random onboarding secret for a new account.
pub fn generate_temporary_password() -> Result<String> {
    random_secret()
}

/// Validate password length and compute its Argon2id verifier off the engine
/// lock. Pass the resulting encoded hash into the `*_with_hash` account helpers.
pub fn hash_password_for_storage(password: &str) -> Result<String> {
    check_password(password)?;
    hash_password(password)
}

fn check_password(password: &str) -> Result<()> {
    if password.len() < 12 {
        return Err(lg_core::Error::InvalidInput(
            "password must be at least 12 bytes".to_string(),
        ));
    }
    Ok(())
}

/// Whether an account could be created with this name and password, as far as
/// that can be said without looking at the others.
pub fn check_new_account(username: &str, password: &str) -> Result<()> {
    normalize_username(username)?;
    check_password(password)
}

/// Create an account with a one-time password and an attributed audit event.
pub fn create_account_with_temporary_password_with_actor<D, C>(
    engine: &mut Engine<D, C>,
    username: &str,
    role: &str,
    quota_bytes: Option<u64>,
    temporary_password: Option<&str>,
    actor_account_id: Option<&str>,
) -> Result<(Account, String)>
where
    D: lg_core::durability::Durability + Clone,
    C: lg_core::chunk::Chunker,
{
    let temporary_password = match temporary_password {
        Some(password) => password.to_string(),
        None => random_secret()?,
    };
    let password_hash = hash_password_for_storage(&temporary_password)?;
    let account = create_account_record_with_hash(
        engine,
        username,
        password_hash,
        role,
        quota_bytes,
        true,
        actor_account_id,
    )?;
    Ok((account, temporary_password))
}

/// Create an account using an Argon2id hash already computed outside the
/// engine lock.
pub fn create_account_with_hash_with_actor<D, C>(
    engine: &mut Engine<D, C>,
    username: &str,
    password_hash: String,
    role: &str,
    quota_bytes: Option<u64>,
    must_change_password: bool,
    actor_account_id: Option<&str>,
) -> Result<Account>
where
    D: lg_core::durability::Durability + Clone,
    C: lg_core::chunk::Chunker,
{
    create_account_record_with_hash(
        engine,
        username,
        password_hash,
        role,
        quota_bytes,
        must_change_password,
        actor_account_id,
    )
}

fn create_account_record<D, C>(
    engine: &mut Engine<D, C>,
    username: &str,
    password: &str,
    role: &str,
    quota_bytes: Option<u64>,
    must_change_password: bool,
    actor_account_id: Option<&str>,
) -> Result<Account>
where
    D: lg_core::durability::Durability + Clone,
    C: lg_core::chunk::Chunker,
{
    let password_hash = hash_password_for_storage(password)?;
    create_account_record_with_hash(
        engine,
        username,
        password_hash,
        role,
        quota_bytes,
        must_change_password,
        actor_account_id,
    )
}

fn create_account_record_with_hash<D, C>(
    engine: &mut Engine<D, C>,
    username: &str,
    password_hash: String,
    role: &str,
    quota_bytes: Option<u64>,
    must_change_password: bool,
    actor_account_id: Option<&str>,
) -> Result<Account>
where
    D: lg_core::durability::Durability + Clone,
    C: lg_core::chunk::Chunker,
{
    let username = normalize_username(username)?;
    if role != "admin" && role != "member" {
        return Err(lg_core::Error::InvalidInput(
            "account role must be admin or member".to_string(),
        ));
    }
    // Sign-in resolves a username to one account; a second account under
    // the same name would make which one answers arbitrary. A deleted
    // account is disabled, not removed, and keeps its name.
    if TokenStore::load(engine)?
        .account_by_username(&username)
        .is_some()
    {
        return Err(lg_core::Error::InvalidInput(format!(
            "an account named {username} already exists"
        )));
    }
    let id = format!("usr_{}", &random_secret()?[..24]);
    let account = Account {
        id: id.clone(),
        username,
        password_hash,
        role: role.to_string(),
        enabled: true,
        quota_bytes,
        must_change_password,
        deleted: false,
    };
    let value = serde_json::to_string(&account)
        .map_err(|e| lg_core::Error::Encode(format!("failed to serialize account: {e}")))?;
    let event = make_security_event(
        actor_account_id,
        Some(&id),
        None,
        "account.created",
        if must_change_password {
            "account created with temporary password"
        } else {
            "account created"
        },
    )?;
    commit_config_with_event(engine, format!("{ACCOUNT_PREFIX}{id}"), value, event)?;
    Ok(account)
}

/// Mint a user-scoped API token. The token secret is returned once.
pub fn mint_user_token<D, C>(
    engine: &mut Engine<D, C>,
    account: &Account,
    label: &str,
    scopes: Vec<String>,
) -> Result<MintedToken>
where
    D: lg_core::durability::Durability + Clone,
    C: lg_core::chunk::Chunker,
{
    let (_, secret) = mint_account_token(engine, account, label, scopes, None)?;
    Ok(MintedToken {
        label: label.to_string(),
        secret,
    })
}

/// Returns the new token's id and its secret.
fn mint_account_token<D, C>(
    engine: &mut Engine<D, C>,
    account: &Account,
    label: &str,
    scopes: Vec<String>,
    actor_account_id: Option<&str>,
) -> Result<(String, String)>
where
    D: lg_core::durability::Durability + Clone,
    C: lg_core::chunk::Chunker,
{
    let secret = random_secret()?;
    let id = format!("tok_{}", &random_secret()?[..16]);
    let token = UserToken {
        id: id.clone(),
        label: label.to_string(),
        account_id: account.id.clone(),
        hash: Blake3::of(secret.as_bytes()).to_hex(),
        scopes,
        enabled: true,
    };
    let value = serde_json::to_string(&token)
        .map_err(|e| lg_core::Error::Encode(format!("failed to serialize user token: {e}")))?;
    let event = make_security_event(
        actor_account_id,
        Some(&account.id),
        Some(&id),
        "user_token.minted",
        "user token minted",
    )?;
    commit_config_with_event(engine, format!("{USER_TOKEN_PREFIX}{id}"), value, event)?;
    Ok((id, secret))
}

pub fn set_account_enabled<D, C>(
    engine: &mut Engine<D, C>,
    username: &str,
    enabled: bool,
) -> Result<Account>
where
    D: lg_core::durability::Durability + Clone,
    C: lg_core::chunk::Chunker,
{
    set_account_enabled_with_actor(engine, username, enabled, None)
}

/// Disable every user-scoped token for an account in one journal commit.
pub fn revoke_user_tokens_with_actor<D, C>(
    engine: &mut Engine<D, C>,
    account_id: &str,
    actor_account_id: Option<&str>,
) -> Result<usize>
where
    D: lg_core::durability::Durability + Clone,
    C: lg_core::chunk::Chunker,
{
    let store = TokenStore::load(engine)?;
    let mut entries = Vec::new();
    for token in store
        .user_tokens()
        .iter()
        .filter(|token| token.account_id == account_id && token.enabled)
    {
        let mut revoked = token.clone();
        revoked.enabled = false;
        let value = serde_json::to_string(&revoked).map_err(|e| {
            lg_core::Error::Encode(format!("failed to serialize revoked user token: {e}"))
        })?;
        entries.push((format!("{USER_TOKEN_PREFIX}{}", token.id), value));
    }
    let count = entries.len();
    let event = make_security_event(
        actor_account_id,
        Some(account_id),
        None,
        "user_tokens.revoked",
        "all user-scoped tokens revoked",
    )?;
    if entries.is_empty() {
        engine.commit_security_event(event)?;
    } else {
        commit_configs_with_event(engine, entries, event)?;
    }
    Ok(count)
}

/// Revoke the credential with this id.
pub fn revoke_token<D, C>(
    engine: &mut Engine<D, C>,
    id: &str,
    actor_account_id: Option<&str>,
) -> Result<()>
where
    D: lg_core::durability::Durability + Clone,
    C: lg_core::chunk::Chunker,
{
    let store = TokenStore::load(engine)?;
    if let Some(token) = store.user_tokens().iter().find(|token| token.id == id) {
        let mut revoked = token.clone();
        revoked.enabled = false;
        let value = serde_json::to_string(&revoked).map_err(|e| {
            lg_core::Error::Encode(format!("failed to serialize revoked user token: {e}"))
        })?;
        let event = make_security_event(
            actor_account_id,
            Some(&token.account_id),
            Some(&token.id),
            "user_token.revoked",
            "user token revoked",
        )?;
        return commit_config_with_event(engine, format!("{USER_TOKEN_PREFIX}{id}"), value, event);
    }
    let found = store.token_infos().into_iter().find(|info| info.id == id);
    let Some((info, (prefix, name))) =
        found.and_then(|info| info.kind.labelled().map(|place| (info, place)))
    else {
        return Err(lg_core::Error::NotFound(format!("token not found: {id}")));
    };
    let event = make_security_event(
        actor_account_id,
        None,
        None,
        &format!("{name}.revoked"),
        "token revoked",
    )?;
    commit_config_with_event(
        engine,
        format!("{prefix}{}", info.label),
        String::new(),
        event,
    )
}

/// Find the one credential a person means by `name`: its id, or its label if
/// no other working credential has the same one.
pub fn find_token<'a>(tokens: &'a [TokenInfo], name: &str) -> Result<&'a TokenInfo> {
    if let Some(token) = tokens.iter().find(|token| token.id == name) {
        return Ok(token);
    }
    let mut matching = tokens
        .iter()
        .filter(|token| token.label == name && token.enabled);
    match (matching.next(), matching.next()) {
        (Some(token), None) => Ok(token),
        (None, _) => Err(lg_core::Error::NotFound(format!("token not found: {name}"))),
        (Some(first), Some(second)) => Err(lg_core::Error::InvalidInput(format!(
            "several tokens are labelled {name:?}, among them {} and {}; name one by its id",
            first.id, second.id
        ))),
    }
}

/// Stop a Drop link from accepting anything more.
pub fn revoke_drop_token<D, C>(
    engine: &mut Engine<D, C>,
    id: &str,
    actor_account_id: Option<&str>,
) -> Result<()>
where
    D: lg_core::durability::Durability + Clone,
    C: lg_core::chunk::Chunker,
{
    let key = format!("{DROP_TOKEN_PREFIX}{id}");
    if engine.config(&key)?.is_none_or(|value| value.is_empty()) {
        return Err(lg_core::Error::NotFound("drop token not found".to_string()));
    }
    let event = make_security_event(
        actor_account_id,
        None,
        None,
        "drop_token.revoked",
        "drop link revoked",
    )?;
    commit_config_with_event(engine, key, String::new(), event)
}

pub fn set_account_enabled_with_actor<D, C>(
    engine: &mut Engine<D, C>,
    username: &str,
    enabled: bool,
    actor_account_id: Option<&str>,
) -> Result<Account>
where
    D: lg_core::durability::Durability + Clone,
    C: lg_core::chunk::Chunker,
{
    update_account_with_actor(engine, username, Some(enabled), None, actor_account_id)
}

/// Mark an account as deleted, forget its password and revoke its user-scoped
/// tokens in the same journal commit. The account record remains durable so ownership and audit history
/// remain reconstructable after an index rebuild.
pub fn delete_account_with_actor<D, C>(
    engine: &mut Engine<D, C>,
    username: &str,
    actor_account_id: Option<&str>,
) -> Result<Account>
where
    D: lg_core::durability::Durability + Clone,
    C: lg_core::chunk::Chunker,
{
    let normalized = normalize_username(username)?;
    let store = TokenStore::load(engine)?;
    let account = store
        .account_by_username(&normalized)
        .cloned()
        .ok_or_else(|| lg_core::Error::NotFound(format!("account not found: {normalized}")))?;
    let updated = Account {
        enabled: false,
        deleted: true,
        password_hash: String::new(),
        ..account
    };
    let value = serde_json::to_string(&updated)
        .map_err(|e| lg_core::Error::Encode(format!("failed to serialize account: {e}")))?;
    let mut entries = vec![(format!("{ACCOUNT_PREFIX}{}", updated.id), value)];
    for token in store
        .user_tokens()
        .iter()
        .filter(|token| token.account_id == updated.id && token.enabled)
    {
        let mut revoked = token.clone();
        revoked.enabled = false;
        let serialized = serde_json::to_string(&revoked).map_err(|e| {
            lg_core::Error::Encode(format!("failed to serialize revoked user token: {e}"))
        })?;
        entries.push((format!("{USER_TOKEN_PREFIX}{}", token.id), serialized));
    }
    let event = make_security_event(
        actor_account_id,
        Some(&updated.id),
        None,
        "account.deleted",
        "account deleted and user tokens revoked",
    )?;
    commit_configs_with_event(engine, entries, event)?;
    Ok(updated)
}

/// Update account state while preserving all other journaled account fields.
/// `quota_bytes` uses `Some(None)` to explicitly remove a quota and `None` to
/// leave the existing quota unchanged.
pub fn update_account<D, C>(
    engine: &mut Engine<D, C>,
    username: &str,
    enabled: Option<bool>,
    quota_bytes: Option<Option<u64>>,
) -> Result<Account>
where
    D: lg_core::durability::Durability + Clone,
    C: lg_core::chunk::Chunker,
{
    update_account_with_actor(engine, username, enabled, quota_bytes, None)
}

pub fn update_account_with_actor<D, C>(
    engine: &mut Engine<D, C>,
    username: &str,
    enabled: Option<bool>,
    quota_bytes: Option<Option<u64>>,
    actor_account_id: Option<&str>,
) -> Result<Account>
where
    D: lg_core::durability::Durability + Clone,
    C: lg_core::chunk::Chunker,
{
    let normalized = normalize_username(username)?;
    let store = TokenStore::load(engine)?;
    let account = store
        .account_by_username(&normalized)
        .cloned()
        .ok_or_else(|| lg_core::Error::NotFound(format!("account not found: {normalized}")))?;
    if account.deleted && enabled == Some(true) {
        return Err(lg_core::Error::InvalidInput(format!(
            "{normalized} was deleted; give the account a new password first"
        )));
    }
    let updated = Account {
        enabled: enabled.unwrap_or(account.enabled),
        quota_bytes: quota_bytes.unwrap_or(account.quota_bytes),
        ..account
    };
    let value = serde_json::to_string(&updated)
        .map_err(|e| lg_core::Error::Encode(format!("failed to serialize account: {e}")))?;
    let mut entries = vec![(format!("{ACCOUNT_PREFIX}{}", updated.id), value)];
    if !updated.enabled {
        for token in store
            .user_tokens()
            .iter()
            .filter(|token| token.account_id == updated.id && token.enabled)
        {
            let mut revoked = token.clone();
            revoked.enabled = false;
            let serialized = serde_json::to_string(&revoked).map_err(|e| {
                lg_core::Error::Encode(format!("failed to serialize revoked user token: {e}"))
            })?;
            entries.push((format!("{USER_TOKEN_PREFIX}{}", token.id), serialized));
        }
    }
    let action = if enabled == Some(false) {
        "account.disabled"
    } else if enabled == Some(true) {
        "account.enabled"
    } else {
        "account.updated"
    };
    let event = make_security_event(
        actor_account_id,
        Some(&updated.id),
        None,
        action,
        if !updated.enabled {
            "account disabled and user tokens revoked"
        } else {
            "account state updated"
        },
    )?;
    commit_configs_with_event(engine, entries, event)?;
    Ok(updated)
}

/// Replace an account password by appending a new journaled account state.
/// Existing sessions are intentionally not retained after a credential reset;
/// callers must clear them in the node-local session store.
///
/// The new password is permanent. This is for an operator on the daemon host,
/// who may be recovering their own account without a browser.
pub fn reset_account_password<D, C>(
    engine: &mut Engine<D, C>,
    username: &str,
    password: &str,
) -> Result<Account>
where
    D: lg_core::durability::Durability + Clone,
    C: lg_core::chunk::Chunker,
{
    reset_account_password_with_actor(engine, username, password, None)
}

pub fn reset_account_password_with_actor<D, C>(
    engine: &mut Engine<D, C>,
    username: &str,
    password: &str,
    actor_account_id: Option<&str>,
) -> Result<Account>
where
    D: lg_core::durability::Durability + Clone,
    C: lg_core::chunk::Chunker,
{
    let password_hash = hash_password_for_storage(password)?;
    reset_account_password_hash_with_actor(engine, username, password_hash, false, actor_account_id)
}

/// Replace an account password using an Argon2id hash already computed outside
/// the engine lock. With `must_change_password` the account can do nothing but
/// choose its own password after signing in.
pub fn reset_account_password_hash_with_actor<D, C>(
    engine: &mut Engine<D, C>,
    username: &str,
    password_hash: String,
    must_change_password: bool,
    actor_account_id: Option<&str>,
) -> Result<Account>
where
    D: lg_core::durability::Durability + Clone,
    C: lg_core::chunk::Chunker,
{
    let normalized = normalize_username(username)?;
    let store = TokenStore::load(engine)?;
    let account = store
        .account_by_username(&normalized)
        .cloned()
        .ok_or_else(|| lg_core::Error::NotFound(format!("account not found: {normalized}")))?;
    let updated = Account {
        password_hash,
        must_change_password,
        deleted: false,
        ..account
    };
    let value = serde_json::to_string(&updated)
        .map_err(|e| lg_core::Error::Encode(format!("failed to serialize account: {e}")))?;
    let mut entries = vec![(format!("{ACCOUNT_PREFIX}{}", updated.id), value)];
    for token in store
        .user_tokens()
        .iter()
        .filter(|token| token.account_id == updated.id && token.enabled)
    {
        let mut revoked = token.clone();
        revoked.enabled = false;
        let serialized = serde_json::to_string(&revoked).map_err(|e| {
            lg_core::Error::Encode(format!("failed to serialize revoked user token: {e}"))
        })?;
        entries.push((format!("{USER_TOKEN_PREFIX}{}", token.id), serialized));
    }
    let event = make_security_event(
        actor_account_id,
        Some(&updated.id),
        None,
        "account.password_reset",
        "password reset and user tokens revoked",
    )?;
    commit_configs_with_event(engine, entries, event)?;
    Ok(updated)
}

/// Complete the mandatory first-login password change for an account.
pub fn complete_password_reset<D, C>(
    engine: &mut Engine<D, C>,
    account_id: &str,
    password: &str,
) -> Result<Account>
where
    D: lg_core::durability::Durability + Clone,
    C: lg_core::chunk::Chunker,
{
    complete_password_reset_with_actor(engine, account_id, password, None)
}

pub fn complete_password_reset_with_actor<D, C>(
    engine: &mut Engine<D, C>,
    account_id: &str,
    password: &str,
    actor_account_id: Option<&str>,
) -> Result<Account>
where
    D: lg_core::durability::Durability + Clone,
    C: lg_core::chunk::Chunker,
{
    let password_hash = hash_password_for_storage(password)?;
    complete_password_reset_hash_with_actor(engine, account_id, password_hash, actor_account_id)
}

/// Complete the mandatory first-login password change using an Argon2id hash
/// already computed outside the engine lock.
pub fn complete_password_reset_hash_with_actor<D, C>(
    engine: &mut Engine<D, C>,
    account_id: &str,
    password_hash: String,
    actor_account_id: Option<&str>,
) -> Result<Account>
where
    D: lg_core::durability::Durability + Clone,
    C: lg_core::chunk::Chunker,
{
    let store = TokenStore::load(engine)?;
    let account = store
        .account_by_id(account_id)
        .cloned()
        .ok_or_else(|| lg_core::Error::NotFound("account not found".to_string()))?;
    let updated = Account {
        password_hash,
        must_change_password: false,
        ..account
    };
    let value = serde_json::to_string(&updated)
        .map_err(|e| lg_core::Error::Encode(format!("failed to serialize account: {e}")))?;
    let mut entries = vec![(format!("{ACCOUNT_PREFIX}{}", updated.id), value)];
    for token in store
        .user_tokens()
        .iter()
        .filter(|token| token.account_id == updated.id && token.enabled)
    {
        let mut revoked = token.clone();
        revoked.enabled = false;
        let serialized = serde_json::to_string(&revoked).map_err(|e| {
            lg_core::Error::Encode(format!("failed to serialize revoked user token: {e}"))
        })?;
        entries.push((format!("{USER_TOKEN_PREFIX}{}", token.id), serialized));
    }
    let event = make_security_event(
        actor_account_id,
        Some(&updated.id),
        None,
        "account.password_changed",
        "temporary password completed and user tokens revoked",
    )?;
    commit_configs_with_event(engine, entries, event)?;
    Ok(updated)
}

pub fn normalize_username(username: &str) -> Result<String> {
    let normalized = username.trim().to_ascii_lowercase();
    if normalized.is_empty()
        || normalized.len() > 64
        || !normalized
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_' || b == b'.')
    {
        return Err(lg_core::Error::InvalidInput(
            "username must contain 1-64 ASCII letters, digits, '.', '_' or '-'".to_string(),
        ));
    }
    Ok(normalized)
}

/// The parameters behind `argon2id$v1$`. Written out rather than taken from the
/// library: if its defaults changed, nobody could sign in any more. Stronger
/// ones need a `v2`.
fn password_argon2() -> Result<argon2::Argon2<'static>> {
    let params = argon2::Params::new(19 * 1024, 2, 1, None)
        .map_err(|e| lg_core::Error::Crypto(format!("Argon2id parameters: {e}")))?;
    Ok(argon2::Argon2::new(
        argon2::Algorithm::Argon2id,
        argon2::Version::V0x13,
        params,
    ))
}

fn hash_password(password: &str) -> Result<String> {
    let mut salt = [0u8; 16];
    getrandom_fill(&mut salt)?;
    let mut digest = [0u8; 32];
    password_argon2()?
        .hash_password_into(password.as_bytes(), &salt, &mut digest)
        .map_err(|e| lg_core::Error::Crypto(format!("Argon2id password hashing failed: {e}")))?;
    Ok(format!(
        "argon2id$v1${}${}",
        hex_encode(&salt),
        hex_encode(&digest)
    ))
}

/// Sessions held before expired ones are pruned on the next login.
const SESSION_PRUNE_THRESHOLD: usize = 256;

/// The inputs of one password check, detached from the token store.
#[derive(Clone)]
pub struct PasswordCheck {
    encoded: Option<String>,
    principal: Option<Principal>,
}

impl PasswordCheck {
    /// Whether there is an enabled account by the name that was given. Not for
    /// the client to learn.
    pub fn is_for_an_account(&self) -> bool {
        self.principal.is_some()
    }

    /// Run Argon2. Expensive by design: call it off the async executor and
    /// without holding the token store lock.
    pub fn verify(&self, password: &str) -> Option<Principal> {
        let encoded = match self.encoded.as_deref() {
            Some(encoded) => encoded,
            None => dummy_password_hash(),
        };
        let matches = verify_password_hash(encoded, password);
        match &self.principal {
            Some(principal) if matches => Some(principal.clone()),
            _ => None,
        }
    }
}

/// A valid hash no password produces in practice, so checks against unknown
/// accounts spend the same Argon2 work as checks against real ones.
fn dummy_password_hash() -> &'static str {
    static DUMMY: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    DUMMY.get_or_init(|| {
        let salt = [0x5a_u8; 16];
        let mut digest = [0u8; 32];
        let _ = password_argon2().map(|argon2| {
            argon2.hash_password_into(b"localgarage-unknown-account", &salt, &mut digest)
        });
        format!("argon2id$v1${}${}", hex_encode(&salt), hex_encode(&digest))
    })
}

fn verify_password_hash(encoded: &str, password: &str) -> bool {
    let mut parts = encoded.split('$');
    if parts.next() != Some("argon2id") || parts.next() != Some("v1") {
        return false;
    }
    let Some(salt) = parts.next().and_then(hex_bytes) else {
        return false;
    };
    let Some(expected) = parts.next().and_then(hex_bytes) else {
        return false;
    };
    let mut actual = vec![0u8; expected.len()];
    password_argon2().is_ok_and(|argon2| {
        argon2
            .hash_password_into(password.as_bytes(), &salt, &mut actual)
            .is_ok()
    }) && constant_time_eq(&actual, &expected)
}

fn hex_encode(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn hex_bytes(value: &str) -> Option<Vec<u8>> {
    // Slicing below is by bytes, and would panic in the middle of a character.
    if !value.len().is_multiple_of(2) || !value.is_ascii() {
        return None;
    }
    (0..value.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&value[i..i + 2], 16).ok())
        .collect()
}

/// Normalise an administrator-chosen Drop prefix.
///
/// Surrounding slashes and whitespace are dropped; inside, the prefix follows
/// the object-name rules plus a few a path should never need: no backslash,
/// control character, or empty, `.` or `..` segment. A prefix inside the
/// account namespace must name the account (`users/<id>`, or below it), so
/// an uploader can never choose which library a link writes into.
pub fn normalize_drop_prefix(prefix: &str) -> std::result::Result<String, &'static str> {
    let prefix = prefix.trim().trim_matches('/');
    if prefix.len() > 512 {
        return Err("drop prefixes are limited to 512 bytes");
    }
    if prefix.contains('\\') {
        return Err("drop prefixes may not contain backslashes");
    }
    if prefix.chars().any(char::is_control) {
        return Err("drop prefixes may not contain control characters");
    }
    if !prefix.is_empty()
        && prefix
            .split('/')
            .any(|segment| segment.is_empty() || segment == "." || segment == "..")
    {
        return Err("drop prefixes may not contain empty, '.' or '..' path segments");
    }
    if prefix == "users" {
        return Err("a drop prefix inside users/ must name an account: users/<account id>");
    }
    Ok(prefix.to_string())
}

/// Mint a scoped, time-bounded drop token for mobile web uploads ("Magic Drop").
///
/// The prefix is normalised with [`normalize_drop_prefix`]; one that names an
/// account must name one that exists.
pub fn mint_drop_token<D, C>(
    engine: &mut Engine<D, C>,
    label: &str,
    prefix: &str,
    expires_in_secs: u64,
    max_bytes: Option<u64>,
) -> Result<DropToken>
where
    D: lg_core::durability::Durability + Clone,
    C: lg_core::chunk::Chunker,
{
    let prefix = normalize_drop_prefix(prefix)
        .map_err(|reason| lg_core::Error::InvalidInput(reason.to_string()))?;
    if let Some(account) = prefix.strip_prefix("users/") {
        let account = account.split('/').next().unwrap_or_default();
        if engine
            .config(&format!("{ACCOUNT_PREFIX}{account}"))?
            .is_none()
        {
            return Err(lg_core::Error::InvalidInput(format!(
                "the drop prefix names an account that does not exist: {account}"
            )));
        }
    }
    let rand = random_secret()?;
    let id = format!("drp_{}", &rand[..16]);
    let now_ms = crate::now_unix_ms();
    let expires_at_unix_ms = expires_in_secs
        .checked_mul(1000)
        .and_then(|lifetime| now_ms.checked_add(lifetime))
        .ok_or_else(|| {
            lg_core::Error::InvalidInput("the drop link's lifetime is too long".to_string())
        })?;

    let token = DropToken {
        id: id.clone(),
        label: label.to_string(),
        prefix,
        created_at_unix_ms: now_ms,
        expires_at_unix_ms,
        max_bytes,
        bytes_uploaded: 0,
    };

    let serialized = serde_json::to_string(&token)
        .map_err(|e| lg_core::Error::Encode(format!("failed to serialize drop token: {e}")))?;
    // The id is the capability itself, so the event must not name it.
    let event = make_security_event(None, None, None, "drop_token.minted", "drop link created")?;
    commit_config_with_event(
        engine,
        format!("{DROP_TOKEN_PREFIX}{id}"),
        serialized,
        event,
    )?;

    Ok(token)
}

/// A random identifier, 128 bits as hex.
pub(crate) fn random_id() -> Result<String> {
    let mut bytes = [0u8; 16];
    getrandom_fill(&mut bytes)?;
    Ok(hex_encode(&bytes))
}

fn random_secret() -> Result<String> {
    // Reuse the engine crate rather than adding a second source of randomness.
    let mut bytes = [0u8; 32];
    getrandom_fill(&mut bytes)?;
    let mut out = String::with_capacity(64);
    for byte in bytes {
        use std::fmt::Write;
        let _ = write!(out, "{byte:02x}");
    }
    Ok(out)
}

fn getrandom_fill(bytes: &mut [u8]) -> Result<()> {
    // BLAKE3 of a fresh engine-minted node id would also work, but a direct
    // syscall is clearer about where the entropy comes from.
    getrandom::fill(bytes).map_err(|e| lg_core::Error::Entropy {
        detail: e.to_string(),
    })
}

/// Always inspects every byte, so timing does not reveal the match length.
fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn constant_time_compare_matches_ordinary_equality() {
        assert!(constant_time_eq(b"abc", b"abc"));
        assert!(!constant_time_eq(b"abc", b"abd"));
        assert!(!constant_time_eq(b"abc", b"ab"));
        assert!(constant_time_eq(b"", b""));
    }

    fn empty_store() -> TokenStore {
        TokenStore {
            tokens_by_hash: HashMap::new(),
            replication_pull_by_hash: HashMap::new(),
            replication_push_by_hash: HashMap::new(),
            accounts: Vec::new(),
            accounts_by_id: HashMap::new(),
            accounts_by_username: HashMap::new(),
            user_tokens: Vec::new(),
            user_tokens_by_hash: HashMap::new(),
            sessions: HashMap::new(),
            drop_tokens: Vec::new(),
            drop_tokens_by_id: HashMap::new(),
            drop_reservations: parking_lot::Mutex::new(HashMap::new()),
        }
    }

    #[test]
    fn an_empty_store_verifies_nothing() {
        let store = empty_store();
        assert!(store.is_empty());
        assert_eq!(store.verify("anything"), None);
    }

    #[test]
    fn a_known_token_verifies_and_others_do_not() {
        let mut store = empty_store();
        store
            .tokens_by_hash
            .insert(Blake3::of(b"s3cret"), "primary".to_string());
        assert_eq!(store.verify("s3cret"), Some("primary"));
        assert_eq!(store.verify("s3cre"), None);
        assert_eq!(store.verify(""), None);
    }

    #[test]
    fn drop_reservations_do_not_lower_committed_usage_or_lose_other_requests() {
        let mut store = empty_store();
        store.add_drop_token(DropToken {
            id: "drop".to_string(),
            label: "test".to_string(),
            prefix: String::new(),
            created_at_unix_ms: 0,
            expires_at_unix_ms: u64::MAX,
            max_bytes: Some(100),
            bytes_uploaded: 40,
        });
        store.try_reserve_quota("drop", 20).unwrap();
        store.try_reserve_quota("drop", 30).unwrap();
        assert!(store.try_reserve_quota("drop", 11).is_err());
        assert_eq!(store.get_drop_token("drop").unwrap().bytes_uploaded, 40);
        store.release_quota("drop", 30);
        store.reconcile_quota("drop", 60);
        store.release_quota("drop", 20);
        store.reconcile_quota("drop", 40); // An older request completes later.
        assert_eq!(store.get_drop_token("drop").unwrap().bytes_uploaded, 60);
        assert!(store.try_reserve_quota("drop", 41).is_err());
        store.try_reserve_quota("drop", 40).unwrap();
    }

    fn store_with(accounts: Vec<Account>) -> TokenStore {
        let mut store = empty_store();
        for account in accounts {
            store.add_account(account);
        }
        store
    }

    fn account(id: &str, password: &str, enabled: bool) -> Account {
        Account {
            id: id.to_string(),
            username: id.to_string(),
            password_hash: hash_password(password).unwrap(),
            role: "user".to_string(),
            enabled,
            quota_bytes: None,
            must_change_password: false,
            deleted: false,
        }
    }

    #[test]
    fn detached_password_checks_refuse_unknown_disabled_and_stale_accounts() {
        let mut store = store_with(vec![
            account("ana", "right", true),
            account("bo", "pw", false),
        ]);

        let check = store.password_check("ana");
        assert!(check.verify("wrong").is_none());
        assert_eq!(
            check.verify("right").and_then(|p| p.account_id),
            Some("ana".to_string())
        );
        assert!(store.password_check_is_current(&check));

        // Unknown and disabled accounts still run a real Argon2 check against
        // the dummy hash, and never verify.
        assert!(store.password_check("nobody").verify("right").is_none());
        assert!(store.password_check("bo").verify("pw").is_none());

        // A reset that lands while Argon2 runs makes the check stale.
        store.accounts[0].password_hash = hash_password("new").unwrap();
        assert!(!store.password_check_is_current(&check));
    }

    #[test]
    fn replicated_credentials_revoke_sessions_of_changed_accounts_only() {
        let mut store = store_with(vec![
            account("ana", "right", true),
            account("bo", "pw", true),
            account("cy", "pw", true),
        ]);
        let mut secrets = Vec::new();
        for (name, password) in [("ana", "right"), ("bo", "pw"), ("cy", "pw")] {
            let principal = store.password_check(name).verify(password).unwrap();
            secrets.push(store.create_session(&principal).unwrap().0);
        }

        // The primary disabled bo and reset cy's password; ana is unchanged.
        let mut fresh_accounts = store.accounts.clone();
        fresh_accounts[1].enabled = false;
        fresh_accounts[2].password_hash = hash_password("new").unwrap();
        store.replace_credentials(store_with(fresh_accounts));

        assert!(store.session_principal(&secrets[0]).is_some());
        assert!(store.session_principal(&secrets[1]).is_none());
        assert!(store.session_principal(&secrets[2]).is_none());
        assert!(store.password_check("bo").verify("pw").is_none());
        assert!(store.password_check("cy").verify("new").is_some());
    }

    #[test]
    fn sessions_resolve_by_digest_and_expire_without_a_write() {
        let mut store = store_with(vec![account("ana", "right", true)]);
        let principal = store.password_check("ana").verify("right").unwrap();
        let (secret, csrf, _) = store.create_session(&principal).unwrap();
        let (found, found_csrf) = store.session_principal(&secret).unwrap();
        assert_eq!(found.account_id.as_deref(), Some("ana"));
        assert_eq!(found_csrf, csrf);
        assert!(store.session_principal("not-a-session").is_none());

        for session in store.sessions.values_mut() {
            session.expires_at_unix_ms = 0;
        }
        assert!(store.session_principal(&secret).is_none(), "expired");

        let (again, _, _) = store.create_session(&principal).unwrap();
        store.revoke_account_sessions("ana");
        assert!(store.session_principal(&again).is_none(), "revoked");
    }

    #[test]
    fn signing_in_over_and_over_ends_only_ones_own_sessions() {
        let mut store = store_with(vec![account("ana", "a", true), account("bob", "b", true)]);
        let ana = store.password_check("ana").verify("a").unwrap();
        let bob = store.password_check("bob").verify("b").unwrap();
        let (kept, _, _) = store.create_session(&ana).unwrap();
        for _ in 0..MAX_SESSIONS_PER_ACCOUNT * 2 {
            store.create_session(&bob).unwrap();
        }
        assert!(store.session_principal(&kept).is_some());
        assert_eq!(store.sessions.len(), 1 + MAX_SESSIONS_PER_ACCOUNT);
    }

    /// Passwords stored by any released version must keep working.
    #[test]
    fn stored_password_hashes_keep_their_meaning() {
        let stored = "argon2id$v1$5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a$77f17e47ee6aeeb98e543b56e1cf2a63bb617fc8a271047757e4efa78986e5b9";
        assert!(verify_password_hash(stored, "localgarage-unknown-account"));
        assert!(!verify_password_hash(stored, "another"));
        assert!(!verify_password_hash("argon2id$v1$a\u{e9}b$00", "x"));
    }
}
