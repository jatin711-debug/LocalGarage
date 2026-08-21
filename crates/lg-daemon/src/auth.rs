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
use lg_core::{Blake3, Result};
use serde::{Deserialize, Serialize};
use std::time::{SystemTime, UNIX_EPOCH};

/// Config key prefix under which token hashes are stored.
pub const TOKEN_PREFIX: &str = "auth.token.";
/// Tokens under this prefix may call follower mutation endpoints. They are
/// intentionally separate from ordinary API credentials.
pub const REPLICATION_TOKEN_PREFIX: &str = "auth.replication.";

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
    id_hash: Blake3,
    csrf: String,
    account_id: String,
    expires_at_unix_ms: u64,
}

/// A minted token. The secret half is returned exactly once and never stored.
pub struct MintedToken {
    pub label: String,
    pub secret: String,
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

pub struct TokenStore {
    /// (label, hash of the secret)
    tokens: Vec<(String, Blake3)>,
    replication_tokens: Vec<(String, Blake3)>,
    accounts: Vec<Account>,
    user_tokens: Vec<UserToken>,
    sessions: Vec<Session>,
    /// Active drop tokens
    drop_tokens: Vec<DropToken>,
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
        for (key, value) in engine.config_prefix(REPLICATION_TOKEN_PREFIX)? {
            let label = key.trim_start_matches(REPLICATION_TOKEN_PREFIX).to_string();
            if let Some(hash) = Blake3::from_hex(&value) {
                replication_tokens.push((label, hash));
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
            sessions: Vec::new(),
            drop_tokens,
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

    pub fn add_account(&mut self, account: Account) {
        self.accounts.retain(|existing| existing.id != account.id);
        self.accounts.push(account);
    }

    pub fn verify_password(&self, username: &str, password: &str) -> Option<Principal> {
        let account = self.account_by_username(username)?;
        if !account.enabled || !verify_password_hash(&account.password_hash, password) {
            return None;
        }
        Some(Principal {
            account_id: Some(account.id.clone()),
            username: account.username.clone(),
            role: account.role.clone(),
            scopes: vec!["objects:read".to_string(), "objects:write".to_string()],
            must_change_password: account.must_change_password,
        })
    }

    pub fn create_session(&mut self, principal: &Principal) -> Result<(String, String, u64)> {
        let account_id = principal
            .account_id
            .clone()
            .ok_or_else(|| lg_core::Error::Encode("sessions require an account".to_string()))?;
        let session_secret = random_secret()?;
        let csrf = random_secret()?;
        let expires_at_unix_ms = now_ms().saturating_add(SESSION_TTL_MS);
        self.sessions.push(Session {
            id_hash: Blake3::of(session_secret.as_bytes()),
            csrf: csrf.clone(),
            account_id,
            expires_at_unix_ms,
        });
        Ok((session_secret, csrf, expires_at_unix_ms))
    }

    pub fn session_principal(&mut self, session_secret: &str) -> Option<(Principal, String)> {
        let hash = Blake3::of(session_secret.as_bytes());
        let now = now_ms();
        self.sessions.retain(|s| s.expires_at_unix_ms > now);
        let session = self
            .sessions
            .iter()
            .find(|s| constant_time_eq(hash.as_bytes(), s.id_hash.as_bytes()))?
            .clone();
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
        self.sessions
            .retain(|s| !constant_time_eq(hash.as_bytes(), s.id_hash.as_bytes()));
    }

    /// Invalidate all browser sessions belonging to an account after an
    /// administrative disable or password reset.
    pub fn revoke_account_sessions(&mut self, account_id: &str) {
        self.sessions
            .retain(|session| session.account_id != account_id);
    }

    /// Verify a credential reserved for replication control-plane mutation.
    pub fn verify_replication(&self, presented: &str) -> Option<&str> {
        let presented = Blake3::of(presented.as_bytes());
        let mut found = None;
        for (label, known) in &self.replication_tokens {
            if constant_time_eq(presented.as_bytes(), known.as_bytes()) {
                found = Some(label.as_str());
            }
        }
        found
    }

    /// Reconcile a temporary reservation with the durable journal total.
    pub fn reconcile_quota(&mut self, id: &str, durable_bytes: u64) {
        if let Some(token) = self.drop_tokens.iter_mut().find(|t| t.id == id) {
            token.bytes_uploaded = durable_bytes;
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
            if token.bytes_uploaded.saturating_add(incoming_bytes) > max {
                return Err("drop token storage quota exceeded");
            }
        }
        token.bytes_uploaded = token.bytes_uploaded.saturating_add(incoming_bytes);
        Ok(())
    }

    /// Release previously reserved quota if an upload fails or aborts.
    pub fn release_quota(&mut self, id: &str, bytes: u64) {
        if let Some(token) = self.drop_tokens.iter_mut().find(|t| t.id == id) {
            token.bytes_uploaded = token.bytes_uploaded.saturating_sub(bytes);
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
    let secret = random_secret()?;
    let hash = Blake3::of(secret.as_bytes());
    engine.set_config(&format!("{TOKEN_PREFIX}{label}"), &hash.to_hex())?;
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
    let secret = random_secret()?;
    let hash = Blake3::of(secret.as_bytes());
    engine.set_config(
        &format!("{REPLICATION_TOKEN_PREFIX}{label}"),
        &hash.to_hex(),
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
    create_account_record(engine, username, password, role, quota_bytes, false)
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
    create_account_with_temporary_password(engine, username, role, quota_bytes, None)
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
) -> Result<Account>
where
    D: lg_core::durability::Durability + Clone,
    C: lg_core::chunk::Chunker,
{
    let username = normalize_username(username)?;
    if password.len() < 12 {
        return Err(lg_core::Error::Encode(
            "password must be at least 12 bytes".to_string(),
        ));
    }
    if role != "admin" && role != "member" {
        return Err(lg_core::Error::Encode(
            "account role must be admin or member".to_string(),
        ));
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
    engine.set_config(&format!("{ACCOUNT_PREFIX}{id}"), &value)?;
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
    engine.set_config(&format!("{USER_TOKEN_PREFIX}{id}"), &value)?;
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
    update_account(engine, username, Some(enabled), None)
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
    let normalized = normalize_username(username)?;
    let account = TokenStore::load(engine)?
        .account_by_username(&normalized)
        .cloned()
        .ok_or_else(|| lg_core::Error::Encode(format!("account not found: {normalized}")))?;
    let updated = Account {
        enabled: enabled.unwrap_or(account.enabled),
        quota_bytes: quota_bytes.unwrap_or(account.quota_bytes),
        ..account
    };
    let value = serde_json::to_string(&updated)
        .map_err(|e| lg_core::Error::Encode(format!("failed to serialize account: {e}")))?;
    engine.set_config(&format!("{ACCOUNT_PREFIX}{}", updated.id), &value)?;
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
    if password.len() < 12 {
        return Err(lg_core::Error::Encode(
            "password must be at least 12 bytes".to_string(),
        ));
    }
    let normalized = normalize_username(username)?;
    let account = TokenStore::load(engine)?
        .account_by_username(&normalized)
        .cloned()
        .ok_or_else(|| lg_core::Error::Encode(format!("account not found: {normalized}")))?;
    let updated = Account {
        password_hash: hash_password(password)?,
        must_change_password: false,
        ..account
    };
    let value = serde_json::to_string(&updated)
        .map_err(|e| lg_core::Error::Encode(format!("failed to serialize account: {e}")))?;
    engine.set_config(&format!("{ACCOUNT_PREFIX}{}", updated.id), &value)?;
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
    if password.len() < 12 {
        return Err(lg_core::Error::Encode(
            "password must be at least 12 bytes".to_string(),
        ));
    }
    let account = TokenStore::load(engine)?
        .accounts()
        .iter()
        .find(|account| account.id == account_id)
        .cloned()
        .ok_or_else(|| lg_core::Error::Encode("account not found".to_string()))?;
    let updated = Account {
        password_hash: hash_password(password)?,
        must_change_password: false,
        ..account
    };
    let value = serde_json::to_string(&updated)
        .map_err(|e| lg_core::Error::Encode(format!("failed to serialize account: {e}")))?;
    engine.set_config(&format!("{ACCOUNT_PREFIX}{}", updated.id), &value)?;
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
        return Err(lg_core::Error::Encode(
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

/// Mint a scoped, time-bounded drop token for mobile web uploads ("Magic Drop").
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
        prefix: prefix.trim_matches('/').to_string(),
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
            sessions: Vec::new(),
            drop_tokens: Vec::new(),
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
            sessions: Vec::new(),
            drop_tokens: Vec::new(),
        };
        assert_eq!(store.verify("s3cret"), Some("primary"));
        assert_eq!(store.verify("s3cre"), None);
        assert_eq!(store.verify(""), None);
    }
}
