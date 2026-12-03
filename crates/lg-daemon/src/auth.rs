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
use std::time::{SystemTime, UNIX_EPOCH};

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
        created_at_unix_ms: now_ms(),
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

/// A replication credential: its label, the hash of its secret, and whether
/// it pushes history (`true`) or reads it (`false`).
struct ReplicationCredential {
    label: String,
    hash: Blake3,
    push: bool,
}

pub struct TokenStore {
    /// (label, hash of the secret)
    tokens: Vec<(String, Blake3)>,
    replication_tokens: Vec<ReplicationCredential>,
    accounts: Vec<Account>,
    user_tokens: Vec<UserToken>,
    /// Browser sessions keyed by the BLAKE3 digest of their secret, so the
    /// per-request lookup is a read-only map probe rather than a scan under
    /// the write lock.
    sessions: HashMap<Blake3, Session>,
    /// Active drop tokens
    drop_tokens: Vec<DropToken>,
    /// Bytes admitted by live requests, separate from committed journal usage.
    drop_reservations: HashMap<String, u64>,
}

impl TokenStore {
    pub fn load<D, C>(engine: &Engine<D, C>) -> Result<Self>
    where
        D: lg_core::durability::Durability + Clone,
        C: lg_core::chunk::Chunker,
    {
        let mut tokens = Vec::new();
        for (key, value) in engine.config_prefix(TOKEN_PREFIX)? {
            let label = key.trim_start_matches(TOKEN_PREFIX).to_string();
            if let Some(hash) = Blake3::from_hex(&value) {
                tokens.push((label, hash));
            }
        }

        let mut replication_tokens = Vec::new();
        for (prefix, push) in [
            (REPLICATION_TOKEN_PREFIX, false),
            (REPLICATION_PUSH_TOKEN_PREFIX, true),
        ] {
            for (key, value) in engine.config_prefix(prefix)? {
                let label = key.trim_start_matches(prefix).to_string();
                if let Some(hash) = Blake3::from_hex(&value) {
                    replication_tokens.push(ReplicationCredential { label, hash, push });
                }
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

        Ok(TokenStore {
            tokens,
            replication_tokens,
            accounts,
            user_tokens,
            sessions: HashMap::new(),
            drop_tokens,
            drop_reservations: HashMap::new(),
        })
    }

    pub fn is_empty(&self) -> bool {
        self.tokens.is_empty() && self.accounts.is_empty()
    }

    pub fn len(&self) -> usize {
        self.tokens.len() + self.user_tokens.iter().filter(|t| t.enabled).count()
    }

    pub fn labels(&self) -> Vec<&str> {
        self.tokens
            .iter()
            .map(|(label, _)| label.as_str())
            .chain(
                self.user_tokens
                    .iter()
                    .filter(|t| t.enabled)
                    .map(|t| t.label.as_str()),
            )
            .collect()
    }

    /// Returns the label of the matching token, if any.
    pub fn verify(&self, presented: &str) -> Option<&str> {
        let presented = Blake3::of(presented.as_bytes());
        let mut found: Option<&str> = None;
        for (label, known) in &self.tokens {
            if constant_time_eq(presented.as_bytes(), known.as_bytes()) {
                found = Some(label.as_str());
            }
        }
        found
    }

    /// Authenticate a bearer credential and return its account scope.
    pub fn principal_for_token(&self, presented: &str) -> Option<Principal> {
        let presented_hash = Blake3::of(presented.as_bytes());
        for token in &self.user_tokens {
            if !token.enabled
                || !constant_time_eq(
                    presented_hash.as_bytes(),
                    hex_bytes(&token.hash)?.as_slice(),
                )
            {
                continue;
            }
            let account = self
                .accounts
                .iter()
                .find(|a| a.id == token.account_id && a.enabled)?;
            return Some(Principal {
                account_id: Some(account.id.clone()),
                username: account.username.clone(),
                role: account.role.clone(),
                scopes: token.scopes.clone(),
                must_change_password: account.must_change_password,
            });
        }

        if self.verify(presented).is_some() {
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
        self.accounts.iter().find(|a| a.username == normalized)
    }

    pub fn accounts(&self) -> &[Account] {
        &self.accounts
    }

    pub fn user_tokens(&self) -> &[UserToken] {
        &self.user_tokens
    }

    pub fn add_account(&mut self, account: Account) {
        self.accounts.retain(|existing| existing.id != account.id);
        self.accounts.push(account);
    }

    pub fn add_user_token(&mut self, token: UserToken) {
        self.user_tokens.retain(|existing| existing.id != token.id);
        self.user_tokens.push(token);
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
    fn replace_credentials(&mut self, fresh: TokenStore) {
        let stale_accounts: Vec<String> = self
            .accounts
            .iter()
            .filter(|old| {
                !fresh.accounts.iter().any(|new| {
                    new.id == old.id && new.enabled && new.password_hash == old.password_hash
                })
            })
            .map(|account| account.id.clone())
            .collect();
        self.tokens = fresh.tokens;
        self.replication_tokens = fresh.replication_tokens;
        self.accounts = fresh.accounts;
        self.user_tokens = fresh.user_tokens;
        self.drop_tokens = fresh.drop_tokens;
        for account_id in stale_accounts {
            self.revoke_account_sessions(&account_id);
        }
    }

    pub fn verify_password(&self, username: &str, password: &str) -> Option<Principal> {
        self.password_check(username).verify(password)
    }

    /// Capture what a password check needs, so the expensive Argon2 work can
    /// run after the store's lock is released. Unknown and disabled accounts
    /// are checked against a dummy hash, so response time does not reveal
    /// which usernames exist.
    pub fn password_check(&self, username: &str) -> PasswordCheck {
        match self.account_by_username(username) {
            Some(account) if account.enabled => PasswordCheck {
                encoded: account.password_hash.clone(),
                principal: Some(Principal {
                    account_id: Some(account.id.clone()),
                    username: account.username.clone(),
                    role: account.role.clone(),
                    scopes: vec!["objects:read".to_string(), "objects:write".to_string()],
                    must_change_password: account.must_change_password,
                }),
            },
            _ => PasswordCheck {
                encoded: dummy_password_hash().to_string(),
                principal: None,
            },
        }
    }

    /// Whether the account behind a verified check is still enabled with the
    /// same password hash. A disable or reset that landed while Argon2 ran
    /// must not be followed by a fresh session.
    pub fn password_check_is_current(&self, check: &PasswordCheck) -> bool {
        let Some(principal) = &check.principal else {
            return false;
        };
        self.accounts.iter().any(|account| {
            Some(&account.id) == principal.account_id.as_ref()
                && account.enabled
                && account.password_hash == check.encoded
        })
    }

    pub fn create_session(&mut self, principal: &Principal) -> Result<(String, String, u64)> {
        let account_id = principal
            .account_id
            .clone()
            .ok_or_else(|| lg_core::Error::Encode("sessions require an account".to_string()))?;
        let session_secret = random_secret()?;
        let csrf = random_secret()?;
        let now = now_ms();
        let expires_at_unix_ms = now.saturating_add(SESSION_TTL_MS);
        // Expired sessions are refused on lookup; they are dropped here, in
        // amortized batches, rather than on every request.
        if self.sessions.len() >= SESSION_PRUNE_THRESHOLD {
            self.sessions.retain(|_, s| s.expires_at_unix_ms > now);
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
        if session.expires_at_unix_ms <= now_ms() {
            return None;
        }
        let session = session.clone();
        let account = self
            .accounts
            .iter()
            .find(|a| a.id == session.account_id && a.enabled)?;
        Some((
            Principal {
                account_id: Some(account.id.clone()),
                username: account.username.clone(),
                role: account.role.clone(),
                scopes: vec!["objects:read".to_string(), "objects:write".to_string()],
                must_change_password: account.must_change_password,
            },
            session.csrf,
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
        self.verify_replication_kind(presented, false)
    }

    /// Verify a credential that may push history to a receiving node.
    pub fn verify_replication_push(&self, presented: &str) -> Option<&str> {
        self.verify_replication_kind(presented, true)
    }

    fn verify_replication_kind(&self, presented: &str, push: bool) -> Option<&str> {
        let presented = Blake3::of(presented.as_bytes());
        let mut found = None;
        for credential in &self.replication_tokens {
            if constant_time_eq(presented.as_bytes(), credential.hash.as_bytes())
                && credential.push == push
            {
                found = Some(credential.label.as_str());
            }
        }
        found
    }

    /// Advance committed usage to a journal total. Out-of-order request
    /// completions must never lower the cumulative durable charge.
    pub fn reconcile_quota(&mut self, id: &str, durable_bytes: u64) {
        if let Some(token) = self.drop_tokens.iter_mut().find(|t| t.id == id) {
            token.bytes_uploaded = token.bytes_uploaded.max(durable_bytes);
        }
    }

    /// Retrieve a drop token by id.
    pub fn get_drop_token(&self, id: &str) -> Option<&DropToken> {
        self.drop_tokens.iter().find(|t| t.id == id)
    }

    /// List all drop tokens.
    pub fn list_drop_tokens(&self) -> &[DropToken] {
        &self.drop_tokens
    }

    /// Record a freshly created drop token in the in-memory store.
    pub fn add_drop_token(&mut self, token: DropToken) {
        self.drop_tokens.retain(|t| t.id != token.id);
        self.drop_tokens.push(token);
    }

    /// Try to atomically reserve quota for an incoming drop upload.
    pub fn try_reserve_quota(
        &mut self,
        id: &str,
        incoming_bytes: u64,
    ) -> std::result::Result<(), &'static str> {
        let Some(token) = self.drop_tokens.iter_mut().find(|t| t.id == id) else {
            return Err("drop token not found");
        };
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64;
        if token.is_expired(now_ms) {
            return Err("drop token has expired");
        }
        if let Some(max) = token.max_bytes {
            let reserved = self.drop_reservations.get(id).copied().unwrap_or(0);
            if token
                .bytes_uploaded
                .saturating_add(reserved)
                .saturating_add(incoming_bytes)
                > max
            {
                return Err("drop token storage quota exceeded");
            }
        }
        let reserved = self.drop_reservations.entry(id.to_string()).or_default();
        *reserved = reserved.saturating_add(incoming_bytes);
        Ok(())
    }

    /// Release previously reserved quota if an upload fails or aborts.
    pub fn release_quota(&mut self, id: &str, bytes: u64) {
        if let Some(reserved) = self.drop_reservations.get_mut(id) {
            *reserved = reserved.saturating_sub(bytes);
            if *reserved == 0 {
                self.drop_reservations.remove(id);
            }
        }
    }

    /// Increment uploaded bytes for a drop token.
    pub fn record_drop_upload(&mut self, id: &str, bytes: u64) {
        if let Some(token) = self.drop_tokens.iter_mut().find(|t| t.id == id) {
            token.bytes_uploaded = token.bytes_uploaded.saturating_add(bytes);
        }
    }
}

/// Mint a token and record its hash. The secret is returned once.
pub fn mint<D, C>(engine: &mut Engine<D, C>, label: &str) -> Result<MintedToken>
where
    D: lg_core::durability::Durability + Clone,
    C: lg_core::chunk::Chunker,
{
    mint_with_actor(engine, label, None)
}

/// Mint a node token and record the administrative actor in the audit trail.
pub fn mint_with_actor<D, C>(
    engine: &mut Engine<D, C>,
    label: &str,
    actor_account_id: Option<&str>,
) -> Result<MintedToken>
where
    D: lg_core::durability::Durability + Clone,
    C: lg_core::chunk::Chunker,
{
    let secret = random_secret()?;
    let hash = Blake3::of(secret.as_bytes());
    let event = make_security_event(
        actor_account_id,
        None,
        None,
        "token.minted",
        "node token minted",
    )?;
    commit_config_with_event(
        engine,
        format!("{TOKEN_PREFIX}{label}"),
        hash.to_hex(),
        event,
    )?;
    Ok(MintedToken {
        label: label.to_string(),
        secret,
    })
}

/// Mint a credential that lets a synchronous-replication primary push history
/// into this node. Only meaningful on a node started with
/// `--accept-sync-replication`.
pub fn mint_replication_push<D, C>(engine: &mut Engine<D, C>, label: &str) -> Result<MintedToken>
where
    D: lg_core::durability::Durability + Clone,
    C: lg_core::chunk::Chunker,
{
    let secret = random_secret()?;
    let hash = Blake3::of(secret.as_bytes());
    let event = make_security_event(
        None,
        None,
        None,
        "replication_push_token.minted",
        "replication push token minted",
    )?;
    commit_config_with_event(
        engine,
        format!("{REPLICATION_PUSH_TOKEN_PREFIX}{label}"),
        hash.to_hex(),
        event,
    )?;
    Ok(MintedToken {
        label: label.to_string(),
        secret,
    })
}

/// Mint a token restricted to replication control-plane endpoints.
pub fn mint_replication<D, C>(engine: &mut Engine<D, C>, label: &str) -> Result<MintedToken>
where
    D: lg_core::durability::Durability + Clone,
    C: lg_core::chunk::Chunker,
{
    mint_replication_with_actor(engine, label, None)
}

/// Mint a replication token and record the administrative actor in the audit
/// trail.
pub fn mint_replication_with_actor<D, C>(
    engine: &mut Engine<D, C>,
    label: &str,
    actor_account_id: Option<&str>,
) -> Result<MintedToken>
where
    D: lg_core::durability::Durability + Clone,
    C: lg_core::chunk::Chunker,
{
    let secret = random_secret()?;
    let hash = Blake3::of(secret.as_bytes());
    let event = make_security_event(
        actor_account_id,
        None,
        None,
        "replication_token.minted",
        "replication token minted",
    )?;
    commit_config_with_event(
        engine,
        format!("{REPLICATION_TOKEN_PREFIX}{label}"),
        hash.to_hex(),
        event,
    )?;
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
    let account = create_account_record(
        engine,
        username,
        &temporary_password,
        role,
        quota_bytes,
        true,
        actor_account_id,
    )?;
    Ok((account, temporary_password))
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
    let username = normalize_username(username)?;
    if password.len() < 12 {
        return Err(lg_core::Error::InvalidInput(
            "password must be at least 12 bytes".to_string(),
        ));
    }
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
        password_hash: hash_password(password)?,
        role: role.to_string(),
        enabled: true,
        quota_bytes,
        must_change_password,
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
    mint_user_token_with_actor(engine, account, label, scopes, None)
}

/// Mint a user-scoped token and attribute the operation to an administrator.
pub fn mint_user_token_with_actor<D, C>(
    engine: &mut Engine<D, C>,
    account: &Account,
    label: &str,
    scopes: Vec<String>,
    actor_account_id: Option<&str>,
) -> Result<MintedToken>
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
    Ok(MintedToken {
        label: label.to_string(),
        secret,
    })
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

/// Revoke a token selected by its operator-visible label.
pub fn revoke_token_by_label<D, C>(
    engine: &mut Engine<D, C>,
    label: &str,
    actor_account_id: Option<&str>,
) -> Result<()>
where
    D: lg_core::durability::Durability + Clone,
    C: lg_core::chunk::Chunker,
{
    let store = TokenStore::load(engine)?;
    if let Some(token) = store
        .user_tokens()
        .iter()
        .find(|token| token.label == label && token.enabled)
    {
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
            "user token revoked by label",
        )?;
        commit_config_with_event(
            engine,
            format!("{USER_TOKEN_PREFIX}{}", token.id),
            value,
            event,
        )?;
        return Ok(());
    }
    for (prefix, action) in [
        (TOKEN_PREFIX, "token.revoked"),
        (REPLICATION_TOKEN_PREFIX, "replication_token.revoked"),
        (
            REPLICATION_PUSH_TOKEN_PREFIX,
            "replication_push_token.revoked",
        ),
    ] {
        if engine.config(&format!("{prefix}{label}"))?.is_some() {
            let event = make_security_event(
                actor_account_id,
                None,
                None,
                action,
                "token revoked by label",
            )?;
            commit_config_with_event(engine, format!("{prefix}{label}"), String::new(), event)?;
            return Ok(());
        }
    }
    Err(lg_core::Error::NotFound(format!(
        "token not found: {label}"
    )))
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

/// Tombstone an account and revoke its user-scoped tokens in the same journal
/// commit. The account record remains durable so ownership and audit history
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
    if password.len() < 12 {
        return Err(lg_core::Error::InvalidInput(
            "password must be at least 12 bytes".to_string(),
        ));
    }
    let normalized = normalize_username(username)?;
    let store = TokenStore::load(engine)?;
    let account = store
        .account_by_username(&normalized)
        .cloned()
        .ok_or_else(|| lg_core::Error::NotFound(format!("account not found: {normalized}")))?;
    let updated = Account {
        password_hash: hash_password(password)?,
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
    if password.len() < 12 {
        return Err(lg_core::Error::InvalidInput(
            "password must be at least 12 bytes".to_string(),
        ));
    }
    let store = TokenStore::load(engine)?;
    let account = store
        .accounts()
        .iter()
        .find(|account| account.id == account_id)
        .cloned()
        .ok_or_else(|| lg_core::Error::NotFound("account not found".to_string()))?;
    let updated = Account {
        password_hash: hash_password(password)?,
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

fn hash_password(password: &str) -> Result<String> {
    let mut salt = [0u8; 16];
    getrandom_fill(&mut salt)?;
    let mut digest = [0u8; 32];
    argon2::Argon2::default()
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
    encoded: String,
    principal: Option<Principal>,
}

impl PasswordCheck {
    /// Run Argon2. Expensive by design: call it off the async executor and
    /// without holding the token store lock.
    pub fn verify(&self, password: &str) -> Option<Principal> {
        let matches = verify_password_hash(&self.encoded, password);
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
        let _ = argon2::Argon2::default().hash_password_into(
            b"localgarage-unknown-account",
            &salt,
            &mut digest,
        );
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
    if argon2::Argon2::default()
        .hash_password_into(password.as_bytes(), &salt, &mut actual)
        .is_err()
    {
        return false;
    }
    constant_time_eq(&actual, &expected)
}

fn hex_encode(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn hex_bytes(value: &str) -> Option<Vec<u8>> {
    if !value.len().is_multiple_of(2) {
        return None;
    }
    (0..value.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&value[i..i + 2], 16).ok())
        .collect()
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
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
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64;
    let expires_at_unix_ms = now_ms + (expires_in_secs * 1000);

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
    engine.set_config(&format!("{DROP_TOKEN_PREFIX}{id}"), &serialized)?;

    Ok(token)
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

    #[test]
    fn an_empty_store_verifies_nothing() {
        let store = TokenStore {
            tokens: Vec::new(),
            replication_tokens: Vec::new(),
            accounts: Vec::new(),
            user_tokens: Vec::new(),
            sessions: HashMap::new(),
            drop_tokens: Vec::new(),
            drop_reservations: HashMap::new(),
        };
        assert!(store.is_empty());
        assert_eq!(store.verify("anything"), None);
    }

    #[test]
    fn a_known_token_verifies_and_others_do_not() {
        let store = TokenStore {
            tokens: vec![("primary".to_string(), Blake3::of(b"s3cret"))],
            replication_tokens: Vec::new(),
            accounts: Vec::new(),
            user_tokens: Vec::new(),
            sessions: HashMap::new(),
            drop_tokens: Vec::new(),
            drop_reservations: HashMap::new(),
        };
        assert_eq!(store.verify("s3cret"), Some("primary"));
        assert_eq!(store.verify("s3cre"), None);
        assert_eq!(store.verify(""), None);
    }

    #[test]
    fn drop_reservations_do_not_lower_committed_usage_or_lose_other_requests() {
        let mut store = TokenStore {
            tokens: Vec::new(),
            replication_tokens: Vec::new(),
            accounts: Vec::new(),
            user_tokens: Vec::new(),
            sessions: HashMap::new(),
            drop_reservations: HashMap::new(),
            drop_tokens: vec![DropToken {
                id: "drop".to_string(),
                label: "test".to_string(),
                prefix: String::new(),
                created_at_unix_ms: 0,
                expires_at_unix_ms: u64::MAX,
                max_bytes: Some(100),
                bytes_uploaded: 40,
            }],
        };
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
        TokenStore {
            tokens: Vec::new(),
            replication_tokens: Vec::new(),
            accounts,
            user_tokens: Vec::new(),
            sessions: HashMap::new(),
            drop_tokens: Vec::new(),
            drop_reservations: HashMap::new(),
        }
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
}
