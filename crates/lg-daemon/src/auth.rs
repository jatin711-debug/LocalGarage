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

/// Config key prefix under which token hashes are stored.
pub const TOKEN_PREFIX: &str = "auth.token.";

/// Config key prefix under which drop tokens are stored.
pub const DROP_TOKEN_PREFIX: &str = "drop.token.";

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

        let mut drop_tokens = Vec::new();
        for (_, value) in engine.config_prefix(DROP_TOKEN_PREFIX)? {
            if let Ok(token) = serde_json::from_str::<DropToken>(&value) {
                drop_tokens.push(token);
            }
        }

        Ok(TokenStore {
            tokens,
            drop_tokens,
        })
    }

    pub fn is_empty(&self) -> bool {
        self.tokens.is_empty()
    }

    pub fn len(&self) -> usize {
        self.tokens.len()
    }

    pub fn labels(&self) -> Vec<&str> {
        self.tokens
            .iter()
            .map(|(label, _)| label.as_str())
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
            drop_tokens: Vec::new(),
        };
        assert!(store.is_empty());
        assert_eq!(store.verify("anything"), None);
    }

    #[test]
    fn a_known_token_verifies_and_others_do_not() {
        let store = TokenStore {
            tokens: vec![("primary".to_string(), Blake3::of(b"s3cret"))],
            drop_tokens: Vec::new(),
        };
        assert_eq!(store.verify("s3cret"), Some("primary"));
        assert_eq!(store.verify("s3cre"), None);
        assert_eq!(store.verify(""), None);
    }
}
