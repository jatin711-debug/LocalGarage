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

/// A minted token. The secret half is returned exactly once and never stored.
pub struct MintedToken {
    pub label: String,
    pub secret: String,
}

pub struct TokenStore {
    /// (label, hash of the secret)
    tokens: Vec<(String, Blake3)>,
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
        Ok(TokenStore { tokens })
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
    ///
    /// Compares in constant time. The presented secret is hashed first, so an
    /// attacker cannot steer the comparison, but a variable-time compare would
    /// still leak how many leading bytes matched.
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
        let store = TokenStore { tokens: Vec::new() };
        assert!(store.is_empty());
        assert_eq!(store.verify("anything"), None);
    }

    #[test]
    fn a_known_token_verifies_and_others_do_not() {
        let store = TokenStore {
            tokens: vec![("primary".to_string(), Blake3::of(b"s3cret"))],
        };
        assert_eq!(store.verify("s3cret"), Some("primary"));
        assert_eq!(store.verify("s3cre"), None);
        assert_eq!(store.verify(""), None);
    }
}
