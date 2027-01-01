//! Typed journal records.
//!
//! Kinds below [`crate::journal::frame::FIRST_OPTIONAL_KIND`] are critical: a
//! build that does not understand one must refuse to replay rather than skip it.
//! Kinds at or above it are safely ignorable.

use serde::{Deserialize, Serialize};

use crate::hash::Blake3;
use crate::journal::frame::is_critical;
use crate::{Error, Lsn, Result};

pub const KIND_OBJECT_COMMIT: u8 = 1;
pub const KIND_OBJECT_DELETE: u8 = 2;
pub const KIND_CONFIG_SET: u8 = 3;
pub const KIND_CHECKPOINT: u8 = 4;
pub const KIND_QUOTA_USAGE: u8 = 5;
pub const KIND_SECURITY_EVENT: u8 = 6;
pub const KIND_OBJECT_RESTORE: u8 = 7;
pub const KIND_OBJECT_PURGE: u8 = 8;
pub const KIND_ANNOTATION: u8 = 128;

/// Bodies at or below this go inline in the journal rather than to the blob
/// store. Kept small on purpose: compaction copies live records forward, so
/// every inline byte is rewritten on every compaction pass. See DESIGN.md.
pub const INLINE_MAX: usize = 4096;

/// Reserved user-meta key carrying a client idempotency token.
///
/// It rides in the commit record rather than in a node-local table so that a
/// rebuilt index still recognises a retried request. Clients may not set it
/// themselves; the commit engine owns this key.
pub const IDEMPOTENCY_META_KEY: &str = "lg:idempotency-key";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ObjectId(pub [u8; 16]);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChunkRef {
    pub hash: Blake3,
    pub len: u32,
}

/// The most chunks one object may have, about 109 GiB in 4 MiB chunks. Its
/// commit record has to fit in [`MAX_RECORD_LEN`](super::MAX_RECORD_LEN) with
/// room left for the name and the user's metadata. Checked while an upload is
/// arriving: finding out at the commit would be after all of it was stored.
pub const MAX_OBJECT_CHUNKS: u32 = 27_900;

/// Where the bytes of an object version live.
///
/// Chunk offsets are deliberately absent: they are implied by order and length.
/// Storing them invites a manifest whose offsets disagree with its lengths.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Body {
    Inline(Vec<u8>),
    Chunked(Vec<ChunkRef>),
}

/// The only record that creates data.
///
/// Layouts are append-only: a newer build may add fields only at the end, and
/// [`decode_object_commit`] reads every layout ever written. Postcard is not
/// self-describing, so `#[serde(default)]` alone does not make a shorter
/// payload decode.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ObjectCommit {
    pub object_id: ObjectId,
    pub name: String,
    pub version: u64,
    pub size: u64,
    pub content_hash: Blake3,
    pub body: Body,
    pub user_meta: Vec<(String, String)>,
    pub created_at_unix_ms: u64,
    /// Absent from layout 1 (the first release), which only stored plaintext.
    #[serde(default)]
    pub crypto_scheme: u8,
}

/// Layout 1 of [`ObjectCommit`], as the first release wrote it. Every later
/// layout extends this one, so it is also the common prefix every commit
/// payload starts with.
#[derive(Deserialize)]
struct ObjectCommitLayout1 {
    object_id: ObjectId,
    name: String,
    version: u64,
    size: u64,
    content_hash: Blake3,
    body: Body,
    user_meta: Vec<(String, String)>,
    created_at_unix_ms: u64,
}

/// Decode any [`ObjectCommit`] layout.
///
/// The layout 1 prefix is read first. Nothing after it means a payload from
/// before encryption existed, whose bodies are plaintext (scheme 0).
/// Otherwise the next byte is `crypto_scheme` (layout 2). Bytes after the
/// newest known field are ignored, as plain postcard decoding always did.
fn decode_object_commit(payload: &[u8]) -> postcard::Result<ObjectCommit> {
    let (prefix, rest): (ObjectCommitLayout1, &[u8]) = postcard::take_from_bytes(payload)?;
    let crypto_scheme = if rest.is_empty() {
        0
    } else {
        postcard::take_from_bytes::<u8>(rest)?.0
    };
    Ok(ObjectCommit {
        object_id: prefix.object_id,
        name: prefix.name,
        version: prefix.version,
        size: prefix.size,
        content_hash: prefix.content_hash,
        body: prefix.body,
        user_meta: prefix.user_meta,
        created_at_unix_ms: prefix.created_at_unix_ms,
        crypto_scheme,
    })
}

impl ObjectCommit {
    /// Reject a manifest that contradicts itself before it can reach the disk.
    ///
    /// This is cheap and it runs on the write path on purpose: a manifest whose
    /// lengths do not sum to its size is a bug that would otherwise only surface
    /// as a short read months later.
    pub fn validate(&self) -> Result<()> {
        let crypto_overhead = match self.crypto_scheme {
            0 => 0u64,
            1 => crate::crypto::CRYPTO_OVERHEAD as u64,
            s => return Err(Error::Encode(format!("unknown crypto scheme {s}"))),
        };
        match &self.body {
            Body::Inline(bytes) => {
                let byte_len = bytes.len() as u64;
                let expected_len = self.size + crypto_overhead;
                if byte_len != expected_len {
                    return Err(Error::Encode(format!(
                        "inline body is {} bytes but scheme {} expects {}",
                        bytes.len(),
                        self.crypto_scheme,
                        expected_len,
                    )));
                }
                if self.size as usize > INLINE_MAX {
                    return Err(Error::InlineTooLarge {
                        len: self.size as usize,
                        max: INLINE_MAX,
                    });
                }
            }
            Body::Chunked(chunks) => {
                let total: u64 = chunks.iter().map(|c| u64::from(c.len)).sum();
                let expected_total = self.size + (chunks.len() as u64 * crypto_overhead);
                if total != expected_total {
                    return Err(Error::Encode(format!(
                        "chunk lengths sum to {} but scheme {} expects {}",
                        total, self.crypto_scheme, expected_total,
                    )));
                }
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ObjectDelete {
    pub object_id: ObjectId,
    pub name: String,
    /// `None` tombstones every version of the object.
    pub version: Option<u64>,
    pub deleted_at_unix_ms: u64,
}

/// Makes one deleted object version live again before its trash retention
/// deadline. The payload is intentionally a journal record rather than an
/// index-only mutation so restore survives rebuild and replication.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ObjectRestore {
    pub object_id: ObjectId,
    pub name: String,
    pub version: u64,
    pub restored_at_unix_ms: u64,
}

/// Permanently removes one deleted object version from the derived index.
/// Chunk references are released while applying this record and normal GC
/// reclaims their payloads after the configured grace period.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ObjectPurge {
    pub object_id: ObjectId,
    pub name: String,
    pub version: u64,
    pub purged_at_unix_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfigSet {
    pub key: String,
    pub value: String,
    pub set_at_unix_ms: u64,
}

/// Marks that the index has been durably materialized through `up_to_lsn`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Checkpoint {
    pub up_to_lsn: Lsn,
    pub created_at_unix_ms: u64,
}

/// A durable delta to a node-local quota counter.
///
/// The delta is journaled beside the object commit that caused it. The index
/// sums these records, so deleting and rebuilding `index.db` cannot reset a
/// Drop token's usage or make a retry under-count bytes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuotaUsage {
    pub scope_id: String,
    pub bytes: u64,
    pub committed_at_unix_ms: u64,
}

/// A durable, redacted security/audit event.
///
/// This record deliberately contains identifiers and bounded descriptive
/// fields only. Passwords, bearer tokens, encryption keys, object bytes, and
/// raw request bodies must never be placed here.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SecurityEvent {
    pub event_id: String,
    pub actor_account_id: Option<String>,
    pub target_account_id: Option<String>,
    pub target_token_id: Option<String>,
    pub action: String,
    pub result: String,
    pub created_at_unix_ms: u64,
    pub correlation_id: String,
    pub detail: String,
}

impl SecurityEvent {
    pub fn validate(&self) -> Result<()> {
        let fields = [
            ("event_id", self.event_id.as_str(), 128usize),
            ("action", self.action.as_str(), 64usize),
            ("result", self.result.as_str(), 32usize),
            ("correlation_id", self.correlation_id.as_str(), 128usize),
            ("detail", self.detail.as_str(), 512usize),
        ];
        for (name, value, max) in fields {
            if value.is_empty() || value.len() > max || value.bytes().any(|b| b == 0) {
                return Err(Error::Encode(format!(
                    "security event {name} is empty, contains nul, or exceeds {max} bytes"
                )));
            }
        }
        for (name, value) in [
            ("actor_account_id", self.actor_account_id.as_deref()),
            ("target_account_id", self.target_account_id.as_deref()),
            ("target_token_id", self.target_token_id.as_deref()),
        ] {
            if let Some(value) = value {
                if value.is_empty() || value.len() > 128 || value.bytes().any(|b| b == 0) {
                    return Err(Error::Encode(format!(
                        "security event {name} is empty, contains nul, or exceeds 128 bytes"
                    )));
                }
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Annotation {
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Record {
    ObjectCommit(ObjectCommit),
    ObjectDelete(ObjectDelete),
    ObjectRestore(ObjectRestore),
    ObjectPurge(ObjectPurge),
    ConfigSet(ConfigSet),
    Checkpoint(Checkpoint),
    QuotaUsage(QuotaUsage),
    SecurityEvent(SecurityEvent),
    Annotation(Annotation),
}

impl Record {
    pub fn kind(&self) -> u8 {
        match self {
            Record::ObjectCommit(_) => KIND_OBJECT_COMMIT,
            Record::ObjectDelete(_) => KIND_OBJECT_DELETE,
            Record::ObjectRestore(_) => KIND_OBJECT_RESTORE,
            Record::ObjectPurge(_) => KIND_OBJECT_PURGE,
            Record::ConfigSet(_) => KIND_CONFIG_SET,
            Record::Checkpoint(_) => KIND_CHECKPOINT,
            Record::QuotaUsage(_) => KIND_QUOTA_USAGE,
            Record::SecurityEvent(_) => KIND_SECURITY_EVENT,
            Record::Annotation(_) => KIND_ANNOTATION,
        }
    }

    pub fn encode(&self) -> Result<Vec<u8>> {
        self.validate_at(0)?;
        let encoded = match self {
            Record::ObjectCommit(r) => postcard::to_stdvec(r),
            Record::ObjectDelete(r) => postcard::to_stdvec(r),
            Record::ObjectRestore(r) => postcard::to_stdvec(r),
            Record::ObjectPurge(r) => postcard::to_stdvec(r),
            Record::ConfigSet(r) => postcard::to_stdvec(r),
            Record::Checkpoint(r) => postcard::to_stdvec(r),
            Record::QuotaUsage(r) => postcard::to_stdvec(r),
            Record::SecurityEvent(r) => postcard::to_stdvec(r),
            Record::Annotation(r) => postcard::to_stdvec(r),
        };
        encoded.map_err(|e| Error::Encode(e.to_string()))
    }

    /// Decode a framed payload.
    ///
    /// Returns `Ok(None)` for an unknown optional kind, which replay skips.
    /// Returns an error for an unknown critical kind, which aborts replay: a
    /// newer build wrote state this one cannot represent, and continuing would
    /// silently drop it.
    pub fn decode(kind: u8, payload: &[u8], lsn: Lsn) -> Result<Option<Record>> {
        let decode_error = |e: postcard::Error| Error::Decode {
            lsn,
            reason: e.to_string(),
        };

        let record = match kind {
            KIND_OBJECT_COMMIT => {
                Record::ObjectCommit(decode_object_commit(payload).map_err(decode_error)?)
            }
            KIND_OBJECT_DELETE => {
                Record::ObjectDelete(postcard::from_bytes(payload).map_err(decode_error)?)
            }
            KIND_OBJECT_RESTORE => {
                Record::ObjectRestore(postcard::from_bytes(payload).map_err(decode_error)?)
            }
            KIND_OBJECT_PURGE => {
                Record::ObjectPurge(postcard::from_bytes(payload).map_err(decode_error)?)
            }
            KIND_CONFIG_SET => {
                Record::ConfigSet(postcard::from_bytes(payload).map_err(decode_error)?)
            }
            KIND_CHECKPOINT => {
                Record::Checkpoint(postcard::from_bytes(payload).map_err(decode_error)?)
            }
            KIND_QUOTA_USAGE => {
                Record::QuotaUsage(postcard::from_bytes(payload).map_err(decode_error)?)
            }
            KIND_SECURITY_EVENT => {
                Record::SecurityEvent(postcard::from_bytes(payload).map_err(decode_error)?)
            }
            KIND_ANNOTATION => {
                Record::Annotation(postcard::from_bytes(payload).map_err(decode_error)?)
            }
            unknown if is_critical(unknown) => {
                return Err(Error::UnknownCriticalKind { kind: unknown, lsn })
            }
            _ => return Ok(None),
        };
        record.validate_at(lsn)?;
        Ok(Some(record))
    }

    /// Validate the logical shape of a record before it is persisted or
    /// applied. Replication uses the same check as local replay.
    pub fn validate_at(&self, lsn: Lsn) -> Result<()> {
        match self {
            Record::ObjectCommit(commit) => commit.validate(),
            Record::QuotaUsage(usage) if usage.scope_id.is_empty() => Err(Error::Decode {
                lsn,
                reason: "quota usage has an empty scope id".to_string(),
            }),
            Record::QuotaUsage(_) => Ok(()),
            Record::SecurityEvent(event) => event.validate(),
            _ => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        Body, ObjectCommit, ObjectId, Record, SecurityEvent, KIND_OBJECT_COMMIT,
        KIND_SECURITY_EVENT,
    };
    use crate::hash::Blake3;

    /// An inline `ObjectCommit` in layout 1, the first release's format
    /// (commit 1ff30fe), encoded byte by byte rather than through serde so
    /// the fixture cannot drift with the current struct.
    pub(crate) fn layout1_commit(name: &str, body: &[u8], created_at: u8) -> Vec<u8> {
        assert!(name.len() < 128 && body.len() < 128 && created_at < 128);
        let mut out = Vec::new();
        out.extend_from_slice(&[0x11; 16]); // object_id: [u8; 16]
        out.push(name.len() as u8); // name: varint length, then UTF-8
        out.extend_from_slice(name.as_bytes());
        out.push(1); // version: varint
        out.push(body.len() as u8); // size: varint
        out.extend_from_slice(Blake3::of(body).as_bytes()); // content_hash: [u8; 32]
        out.push(0); // body: Body::Inline variant
        out.push(body.len() as u8); // inline bytes: varint length, then bytes
        out.extend_from_slice(body);
        out.push(0); // user_meta: empty
        out.push(created_at); // created_at_unix_ms: varint; no crypto_scheme
        out
    }

    #[test]
    fn layout1_commit_decodes_as_plaintext() {
        let payload = layout1_commit("legacy.txt", b"legacy", 42);
        let decoded = Record::decode(KIND_OBJECT_COMMIT, &payload, 0)
            .expect("decode layout 1")
            .expect("critical record");
        assert_eq!(
            decoded,
            Record::ObjectCommit(ObjectCommit {
                object_id: ObjectId([0x11; 16]),
                name: "legacy.txt".to_string(),
                version: 1,
                size: 6,
                content_hash: Blake3::of(b"legacy"),
                body: Body::Inline(b"legacy".to_vec()),
                user_meta: Vec::new(),
                created_at_unix_ms: 42,
                crypto_scheme: 0,
            })
        );
    }

    #[test]
    fn current_commit_layout_round_trips_and_extends_layout1() {
        let commit = ObjectCommit {
            object_id: ObjectId([0x11; 16]),
            name: "legacy.txt".to_string(),
            version: 1,
            size: 6,
            content_hash: Blake3::of(b"legacy"),
            body: Body::Inline(b"legacy".to_vec()),
            user_meta: Vec::new(),
            created_at_unix_ms: 42,
            crypto_scheme: 0,
        };
        let encoded = Record::ObjectCommit(commit.clone())
            .encode()
            .expect("encode");
        // The current layout is layout 1 plus one trailing scheme byte.
        let layout1 = layout1_commit("legacy.txt", b"legacy", 42);
        assert_eq!(&encoded[..layout1.len()], layout1.as_slice());
        assert_eq!(&encoded[layout1.len()..], &[0]);
        let decoded = Record::decode(KIND_OBJECT_COMMIT, &encoded, 0)
            .expect("decode")
            .expect("critical record");
        assert_eq!(decoded, Record::ObjectCommit(commit));
    }

    #[test]
    fn truncated_commit_is_still_refused() {
        let payload = layout1_commit("legacy.txt", b"legacy", 42);
        let error = Record::decode(KIND_OBJECT_COMMIT, &payload[..payload.len() - 2], 0)
            .expect_err("a commit cut inside layout 1 is not a valid record");
        assert!(matches!(error, crate::Error::Decode { .. }));
    }

    #[test]
    fn security_event_round_trips_and_rejects_unbounded_detail() {
        let event = SecurityEvent {
            event_id: "evt_1".to_string(),
            actor_account_id: Some("usr_admin".to_string()),
            target_account_id: Some("usr_member".to_string()),
            target_token_id: None,
            action: "account.disabled".to_string(),
            result: "success".to_string(),
            created_at_unix_ms: 42,
            correlation_id: "op_1".to_string(),
            detail: "account disabled".to_string(),
        };
        let encoded = Record::SecurityEvent(event.clone())
            .encode()
            .expect("encode");
        let decoded = Record::decode(KIND_SECURITY_EVENT, &encoded, 7)
            .expect("decode")
            .expect("critical record");
        assert_eq!(decoded, Record::SecurityEvent(event));

        let mut invalid = match decoded {
            Record::SecurityEvent(event) => event,
            _ => unreachable!(),
        };
        invalid.detail = "x".repeat(513);
        assert!(Record::SecurityEvent(invalid).encode().is_err());
    }

    #[test]
    fn unknown_critical_security_kind_is_not_skipped() {
        let error = Record::decode(9, &[], 9).expect_err("unknown critical kind");
        assert!(error.to_string().contains("unknown critical"));
    }
}
