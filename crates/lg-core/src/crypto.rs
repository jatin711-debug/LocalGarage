//! Encryption of chunks at rest. It is convergent: the same bytes under the
//! same key give the same ciphertext, so they are stored once.
//!
//! Provides authenticated encryption using **AEAD ChaCha20-Poly1305** combined with
//! deterministic convergent nonce derivation via **BLAKE3 keyed hashing**.
//!
//! ### Key Properties:
//! 1. **Deduplication Preserved (Convergent)**: Identical plaintext chunks under the same
//!    master key produce identical 12-byte nonces, ciphertexts, and disk blob hashes.
//! 2. **Self-Contained Chunks**: Every chunk on disk stores `[12-byte Nonce] + [Ciphertext + 16-byte Tag]`,
//!    allowing arbitrary range reads and independent $O(1)$ chunk decryption.
//! 3. **Untrusted / Blind Server Verification**: The daemon verifies disk integrity
//!    via `BLAKE3(stored_payload)` without needing the master key.
//! 4. **AEAD Tamper Detection**: Any modified byte in the ciphertext immediately fails
//!    Poly1305 MAC authentication upon decryption.

use std::sync::Arc;

use argon2::{Algorithm, Argon2, Params, Version};
use chacha20poly1305::aead::{AeadInPlace, KeyInit};
use chacha20poly1305::{ChaCha20Poly1305, Key, Nonce, Tag};
use zeroize::{Zeroize, ZeroizeOnDrop};

use crate::hash::Blake3;
use crate::{Error, Result};

/// Nonce length for ChaCha20-Poly1305 (96 bits / 12 bytes).
pub const NONCE_LEN: usize = 12;

/// Poly1305 MAC tag length (128 bits / 16 bytes).
pub const TAG_LEN: usize = 16;

/// Total cryptographic overhead per chunk (28 bytes).
pub const CRYPTO_OVERHEAD: usize = NONCE_LEN + TAG_LEN;

/// Default salt used for passphrase key derivation if no custom salt is supplied.
pub const DEFAULT_KDF_SALT: &[u8] = b"LocalGarage.MasterKey.Salt.v1";

/// Pinned Argon2id parameters matching `argon2 0.5` defaults (19 MiB, 2 iterations, 1 lane).
/// Pinning explicitly ensures future crate upgrades can never silently change vault key derivation.
const KDF_MEMORY_KIB: u32 = 19_456;
const KDF_ITERATIONS: u32 = 2;
const KDF_PARALLELISM: u32 = 1;

/// A 256-bit cryptographic master key that is automatically wiped from memory on drop.
#[derive(Clone, Zeroize, ZeroizeOnDrop)]
pub struct MasterKey {
    bytes: [u8; 32],
}

impl std::fmt::Debug for MasterKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "MasterKey([REDACTED])")
    }
}

impl MasterKey {
    /// Create a master key directly from raw 32 bytes.
    pub const fn from_raw(bytes: [u8; 32]) -> Self {
        Self { bytes }
    }

    /// Access the raw key bytes.
    pub fn as_bytes(&self) -> &[u8; 32] {
        &self.bytes
    }

    /// Derive a 256-bit master key from a user passphrase using pinned Argon2id parameters.
    pub fn from_passphrase(passphrase: &str, salt: Option<&[u8]>) -> Result<Self> {
        let salt_bytes = salt.unwrap_or(DEFAULT_KDF_SALT);
        if salt_bytes.len() < 8 {
            return Err(Error::Crypto(
                "KDF salt must be at least 8 bytes long".into(),
            ));
        }

        let mut key_bytes = [0u8; 32];
        let params = Params::new(KDF_MEMORY_KIB, KDF_ITERATIONS, KDF_PARALLELISM, None)
            .map_err(|e| Error::Crypto(format!("Invalid Argon2 parameters: {e}")))?;
        let argon = Argon2::new(Algorithm::Argon2id, Version::V0x13, params);
        argon
            .hash_password_into(passphrase.as_bytes(), salt_bytes, &mut key_bytes)
            .map_err(|e| Error::Crypto(format!("Argon2 key derivation failed: {e}")))?;

        Ok(Self { bytes: key_bytes })
    }

    /// Parse a 64-character hexadecimal string into a 32-byte master key.
    pub fn from_hex(hex_str: &str) -> Result<Self> {
        let clean = hex_str.trim();
        if clean.len() != 64 {
            return Err(Error::Crypto(format!(
                "Master key hex must be exactly 64 characters (got {})",
                clean.len()
            )));
        }

        let mut bytes = [0u8; 32];
        for i in 0..32 {
            let byte_hex = &clean[i * 2..i * 2 + 2];
            bytes[i] = u8::from_str_radix(byte_hex, 16)
                .map_err(|e| Error::Crypto(format!("Invalid hex character in master key: {e}")))?;
        }
        Ok(Self { bytes })
    }

    /// Format the master key as a 64-character lowercase hex string.
    pub fn to_hex(&self) -> String {
        let mut s = String::with_capacity(64);
        for byte in &self.bytes {
            use std::fmt::Write;
            let _ = write!(s, "{:02x}", byte);
        }
        s
    }

    /// Generate a cryptographically secure random 256-bit master key.
    pub fn generate() -> Result<Self> {
        let mut bytes = [0u8; 32];
        getrandom::fill(&mut bytes).map_err(|e| Error::Entropy {
            detail: format!("Failed to generate secure random master key: {e}"),
        })?;
        Ok(Self { bytes })
    }
}

/// Cryptographic suite executing convergent ChaCha20-Poly1305 AEAD chunk encryption.
#[derive(Debug, Clone)]
pub struct CryptoSuite {
    master_key: Arc<MasterKey>,
}

impl CryptoSuite {
    /// Instantiate a new cryptographic suite bound to a master key.
    pub fn new(master_key: MasterKey) -> Self {
        Self {
            master_key: Arc::new(master_key),
        }
    }

    /// Retrieve reference to master key.
    pub fn master_key(&self) -> &MasterKey {
        &self.master_key
    }

    /// A value that identifies this key without revealing it.
    ///
    /// Recorded in the journal when a vault is first encrypted, so that a
    /// mistyped passphrase is noticed at startup rather than after files have
    /// been written that the right one cannot read. It gives someone holding
    /// the disk nothing new: any encrypted chunk already tells them whether a
    /// guessed passphrase is right.
    pub fn key_check(&self) -> String {
        let mut hasher = blake3::Hasher::new_keyed(self.master_key.as_bytes());
        hasher.update(b"LocalGarage.VaultKeyCheck.v1");
        hasher.finalize().to_hex().to_string()
    }

    /// Deterministically derive a 96-bit (12-byte) convergent nonce from (master_key, plain_chunk).
    pub fn derive_chunk_nonce(&self, plain_bytes: &[u8]) -> [u8; NONCE_LEN] {
        let mut hasher = blake3::Hasher::new_keyed(self.master_key.as_bytes());
        hasher.update(b"LocalGarage.ChunkNonce.v1:");
        hasher.update(plain_bytes);
        let hash = hasher.finalize();
        let mut nonce = [0u8; NONCE_LEN];
        nonce.copy_from_slice(&hash.as_bytes()[..NONCE_LEN]);
        nonce
    }

    /// Encrypt a chunk payload using convergent ChaCha20-Poly1305 AEAD without hashing the output.
    fn encrypt_chunk_raw(&self, plain_bytes: &[u8]) -> Result<Vec<u8>> {
        let nonce_bytes = self.derive_chunk_nonce(plain_bytes);
        let cipher = ChaCha20Poly1305::new(Key::from_slice(self.master_key.as_bytes()));
        let nonce = Nonce::from_slice(&nonce_bytes);

        // Pre-allocate single contiguous payload: [12-byte Nonce] + [Plaintext] + [16-byte Tag]
        let mut payload = Vec::with_capacity(NONCE_LEN + plain_bytes.len() + TAG_LEN);
        payload.extend_from_slice(&nonce_bytes);
        payload.extend_from_slice(plain_bytes);

        // Perform zero-copy in-place encryption over the plaintext segment
        let tag = cipher
            .encrypt_in_place_detached(nonce, b"", &mut payload[NONCE_LEN..])
            .map_err(|e| {
                Error::Crypto(format!("ChaCha20-Poly1305 in-place encryption failed: {e}"))
            })?;

        payload.extend_from_slice(tag.as_slice());
        Ok(payload)
    }

    /// Encrypt a chunk payload using convergent ChaCha20-Poly1305 AEAD in-place.
    ///
    /// Encrypted envelope structure: `[12-byte Nonce] + [Ciphertext + 16-byte Poly1305 Tag]`.
    /// Returns: `(encrypted_payload, cipher_hash)`
    pub fn encrypt_chunk(&self, plain_bytes: &[u8]) -> Result<(Vec<u8>, Blake3)> {
        let payload = self.encrypt_chunk_raw(plain_bytes)?;
        let cipher_hash = Blake3::of(&payload);
        Ok((payload, cipher_hash))
    }

    /// Decrypt a chunk payload and verify the Poly1305 MAC tag.
    ///
    /// Input: `[12-byte Nonce] + [Ciphertext + 16-byte Poly1305 Tag]`.
    pub fn decrypt_chunk(&self, encrypted_payload: &[u8]) -> Result<Vec<u8>> {
        if encrypted_payload.len() < CRYPTO_OVERHEAD {
            return Err(Error::Crypto(format!(
                "Encrypted chunk payload is too short (got {} bytes, minimum is {CRYPTO_OVERHEAD})",
                encrypted_payload.len()
            )));
        }

        let nonce_bytes = &encrypted_payload[..NONCE_LEN];
        let tag_start = encrypted_payload.len() - TAG_LEN;
        let ciphertext = &encrypted_payload[NONCE_LEN..tag_start];
        let tag_bytes = &encrypted_payload[tag_start..];

        let cipher = ChaCha20Poly1305::new(Key::from_slice(self.master_key.as_bytes()));
        let nonce = Nonce::from_slice(nonce_bytes);
        let tag = Tag::from_slice(tag_bytes);

        let mut decrypted = ciphertext.to_vec();
        cipher
            .decrypt_in_place_detached(nonce, b"", &mut decrypted, tag)
            .map_err(|_| Error::WrongKey)?;

        Ok(decrypted)
    }

    /// Decrypt an owned chunk payload in place without allocating a second buffer.
    ///
    /// On success, the plaintext occupies `buf[..plain_len]` (`buf` is truncated to `plain_len`).
    pub fn decrypt_chunk_in_place(&self, mut encrypted_payload: Vec<u8>) -> Result<Vec<u8>> {
        if encrypted_payload.len() < CRYPTO_OVERHEAD {
            return Err(Error::Crypto(format!(
                "Encrypted chunk payload is too short (got {} bytes, minimum is {CRYPTO_OVERHEAD})",
                encrypted_payload.len()
            )));
        }

        let mut nonce_bytes = [0u8; NONCE_LEN];
        nonce_bytes.copy_from_slice(&encrypted_payload[..NONCE_LEN]);
        let tag_start = encrypted_payload.len() - TAG_LEN;
        let mut tag_bytes = [0u8; TAG_LEN];
        tag_bytes.copy_from_slice(&encrypted_payload[tag_start..]);
        let plain_len = tag_start - NONCE_LEN;

        let cipher = ChaCha20Poly1305::new(Key::from_slice(self.master_key.as_bytes()));
        let nonce = Nonce::from_slice(&nonce_bytes);
        let tag = Tag::from_slice(&tag_bytes);

        cipher
            .decrypt_in_place_detached(
                nonce,
                b"",
                &mut encrypted_payload[NONCE_LEN..tag_start],
                tag,
            )
            .map_err(|_| Error::WrongKey)?;

        encrypted_payload.copy_within(NONCE_LEN..tag_start, 0);
        encrypted_payload.truncate(plain_len);
        Ok(encrypted_payload)
    }

    /// Encrypt an inline payload without computing a discarded ciphertext hash.
    pub fn encrypt_inline(&self, plain_bytes: &[u8]) -> Result<Vec<u8>> {
        self.encrypt_chunk_raw(plain_bytes)
    }

    /// Decrypt an inline payload.
    pub fn decrypt_inline(&self, encrypted_payload: &[u8]) -> Result<Vec<u8>> {
        self.decrypt_chunk(encrypted_payload)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_master_key_passphrase_derivation() {
        let key1 = MasterKey::from_passphrase("super-secret-passphrase", None).unwrap();
        let key2 = MasterKey::from_passphrase("super-secret-passphrase", None).unwrap();
        let key3 = MasterKey::from_passphrase("different-passphrase", None).unwrap();

        assert_eq!(key1.as_bytes(), key2.as_bytes());
        assert_ne!(key1.as_bytes(), key3.as_bytes());
    }

    #[test]
    fn test_master_key_hex_round_trip() {
        let original = MasterKey::generate().unwrap();
        let hex = original.to_hex();
        assert_eq!(hex.len(), 64);

        let restored = MasterKey::from_hex(&hex).unwrap();
        assert_eq!(original.as_bytes(), restored.as_bytes());
    }

    #[test]
    fn test_convergent_encryption_deduplication() {
        let master_key = MasterKey::from_passphrase("vault-password", None).unwrap();
        let suite = CryptoSuite::new(master_key);

        let data = b"Hello, LocalGarage zero-knowledge encrypted world!";
        let (c1, c_hash1) = suite.encrypt_chunk(data).unwrap();
        let (c2, c_hash2) = suite.encrypt_chunk(data).unwrap();

        // Must be deterministic for deduplication
        assert_eq!(c1, c2);
        assert_eq!(c_hash1, c_hash2);
        assert_ne!(&c1[..], data); // Must not be plaintext

        let decrypted = suite.decrypt_chunk(&c1).unwrap();
        assert_eq!(decrypted, data);
    }

    #[test]
    fn test_corrupt_ciphertext_fails_aead_tag() {
        let master_key = MasterKey::from_passphrase("vault-password", None).unwrap();
        let suite = CryptoSuite::new(master_key);

        let data = b"Sensitive payload needing cryptographic protection";
        let (mut payload, _) = suite.encrypt_chunk(data).unwrap();

        // Flip a single bit in the ciphertext portion
        payload[15] ^= 0x01;

        let result = suite.decrypt_chunk(&payload);
        assert!(matches!(result, Err(Error::WrongKey)));
    }

    #[test]
    fn test_wrong_key_fails_decryption() {
        let key_a = MasterKey::from_passphrase("password-alpha", None).unwrap();
        let key_b = MasterKey::from_passphrase("password-beta", None).unwrap();

        let suite_a = CryptoSuite::new(key_a);
        let suite_b = CryptoSuite::new(key_b);

        let data = b"Classified document";
        let (payload, _) = suite_a.encrypt_chunk(data).unwrap();

        let result = suite_b.decrypt_chunk(&payload);
        assert!(result.is_err());
    }

    #[test]
    fn test_unique_vault_salt_derives_distinct_keys() {
        let salt1 = b"unique_salt_1234";
        let salt2 = b"unique_salt_5678";
        let key_default = MasterKey::from_passphrase("same_password", None).unwrap();
        let key_1 = MasterKey::from_passphrase("same_password", Some(salt1)).unwrap();
        let key_2 = MasterKey::from_passphrase("same_password", Some(salt2)).unwrap();

        assert_ne!(key_default.as_bytes(), key_1.as_bytes());
        assert_ne!(key_1.as_bytes(), key_2.as_bytes());
    }
}
