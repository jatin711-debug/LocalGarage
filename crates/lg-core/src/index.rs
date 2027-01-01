//! The derived index.
//!
//! Everything here except upload sessions is a materialized view of the journal.
//! Delete this file and restart, and replay rebuilds it. That is the whole point:
//! it makes the database a performance decision rather than a durability one.
//!
//! Two consequences follow, and both are load-bearing.
//!
//! **Applying a record and advancing the cursor happen in one transaction.** Not
//! as a nicety — it is what makes replay idempotent, which is what lets recovery
//! run on every boot instead of only after a crash. A recovery path that only
//! runs after crashes is a recovery path nobody has tested.
//!
//! **`synchronous = NORMAL` is correct here, not a shortcut.** On power loss WAL
//! at NORMAL may lose recent transactions, but it cannot corrupt the database.
//! Losing them rolls back the data *and* the cursor together, because they were
//! committed together, so replay puts back exactly what was lost. Paying for FULL
//! would buy nothing the journal is not already buying. See DESIGN.md.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use rusqlite::{params, Connection, OptionalExtension, Transaction};

use crate::hash::Blake3;
use crate::journal::{
    Body, ChunkRef, ObjectCommit, ObjectDelete, ObjectId, ObjectPurge, ObjectRestore, Record,
    SecurityEvent, IDEMPOTENCY_META_KEY,
};
use crate::{Error, Lsn, NodeId, Result};

pub const SCHEMA_VERSION: i64 = 5;

const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS meta (
    key   TEXT PRIMARY KEY,
    value TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS object_versions (
    object_id    BLOB    NOT NULL,
    version      INTEGER NOT NULL,
    name         TEXT    NOT NULL,
    size         INTEGER NOT NULL,
    content_hash BLOB    NOT NULL,
    inline_body  BLOB,
    user_meta    BLOB    NOT NULL,
    created_at   INTEGER NOT NULL,
    lsn          INTEGER NOT NULL,
    deleted_at   INTEGER,
    crypto_scheme INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (object_id, version)
);
-- Version order, not journal order, defines "newest": compaction re-appends
-- old commits at new LSNs. The (name, lsn) index this replaces is dropped.
DROP INDEX IF EXISTS idx_versions_name;
CREATE INDEX IF NOT EXISTS idx_versions_name_version ON object_versions(name, version DESC);
CREATE INDEX IF NOT EXISTS idx_versions_lsn  ON object_versions(lsn);
CREATE INDEX IF NOT EXISTS idx_versions_content ON object_versions(content_hash);
CREATE INDEX IF NOT EXISTS idx_versions_deleted_at
    ON object_versions(deleted_at, lsn) WHERE deleted_at IS NOT NULL;
CREATE INDEX IF NOT EXISTS idx_versions_trash_name
    ON object_versions(name, version DESC, deleted_at DESC) WHERE deleted_at IS NOT NULL;

CREATE TABLE IF NOT EXISTS version_chunks (
    object_id BLOB    NOT NULL,
    version   INTEGER NOT NULL,
    seq       INTEGER NOT NULL,
    hash      BLOB    NOT NULL,
    len       INTEGER NOT NULL,
    PRIMARY KEY (object_id, version, seq)
);
CREATE INDEX IF NOT EXISTS idx_version_chunks_hash ON version_chunks(hash);

CREATE TABLE IF NOT EXISTS names (
    name      TEXT PRIMARY KEY,
    object_id BLOB    NOT NULL,
    version   INTEGER NOT NULL,
    size      INTEGER NOT NULL DEFAULT 0
);

-- Versions that were overwritten: not deleted, but not the head either. Derived
-- from object_versions; `names` and this table together hold every version that
-- is not deleted.
CREATE TABLE IF NOT EXISTS old_versions (
    name          TEXT    NOT NULL,
    version       INTEGER NOT NULL,
    object_id     BLOB    NOT NULL,
    -- When the next version replaced it.
    superseded_at INTEGER NOT NULL,
    -- Its size, or 0 if the next version has the same content.
    extra_bytes   INTEGER NOT NULL,
    PRIMARY KEY (name, version)
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS idx_old_versions_age ON old_versions(superseded_at, name, version);

CREATE TABLE IF NOT EXISTS chunk_refs (
    hash          BLOB PRIMARY KEY,
    refcount      INTEGER NOT NULL,
    tombstoned_at INTEGER
);
DROP INDEX IF EXISTS idx_chunk_refs_tombstoned;
CREATE INDEX IF NOT EXISTS idx_chunk_refs_tombstoned_partial
    ON chunk_refs(tombstoned_at, hash) WHERE refcount <= 0 AND tombstoned_at IS NOT NULL;

-- Derived from the reserved meta key on commit records, so a rebuild
-- reconstructs it and a retry after a rebuild still deduplicates.
CREATE TABLE IF NOT EXISTS idempotency (
    key       TEXT PRIMARY KEY,
    object_id BLOB    NOT NULL,
    version   INTEGER NOT NULL,
    lsn       INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_idempotency_object_version ON idempotency(object_id, version);

CREATE TABLE IF NOT EXISTS config (
    key   TEXT PRIMARY KEY,
    value TEXT NOT NULL,
    lsn   INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS quota_usage (
    scope_id TEXT PRIMARY KEY,
    bytes    INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS security_events (
    event_id          TEXT PRIMARY KEY,
    lsn               INTEGER NOT NULL,
    actor_account_id  TEXT,
    target_account_id TEXT,
    target_token_id   TEXT,
    action            TEXT NOT NULL,
    result            TEXT NOT NULL,
    created_at        INTEGER NOT NULL,
    correlation_id    TEXT NOT NULL,
    detail            TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_security_events_lsn ON security_events(lsn);
CREATE INDEX IF NOT EXISTS idx_security_events_target
    ON security_events(target_account_id, lsn);

-- Node-local and never journaled. Rebuilding the index drops these on purpose:
-- an in-flight upload was never acknowledged, so losing it loses nothing.
CREATE TABLE IF NOT EXISTS upload_sessions (
    session_id TEXT PRIMARY KEY,
    name       TEXT    NOT NULL,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    bytes          INTEGER NOT NULL DEFAULT 0,
    crypto_scheme  INTEGER NOT NULL DEFAULT 0
);

CREATE TABLE IF NOT EXISTS session_chunks (
    session_id TEXT    NOT NULL,
    seq        INTEGER NOT NULL,
    hash       BLOB    NOT NULL,
    len        INTEGER NOT NULL,
    PRIMARY KEY (session_id, seq)
);
CREATE INDEX IF NOT EXISTS idx_session_chunks_hash ON session_chunks(hash);

CREATE TABLE IF NOT EXISTS pack_entries (
    hash    BLOB PRIMARY KEY,
    pack_id TEXT    NOT NULL,
    offset  INTEGER NOT NULL,
    len     INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_pack_entries_pack_id ON pack_entries(pack_id);

-- Derived, non-authoritative semantic search metadata populated asynchronously
-- when an external HTTP embedder is configured. Never journaled; deleting
-- index.db safely drops and rebuilds these tables asynchronously.
CREATE TABLE IF NOT EXISTS object_embeddings (
    content_hash BLOB    NOT NULL,
    model        TEXT    NOT NULL,
    dim          INTEGER NOT NULL,
    vec          BLOB    NOT NULL,
    created_at   INTEGER NOT NULL,
    PRIMARY KEY (content_hash, model, dim)
);

CREATE TABLE IF NOT EXISTS object_tags (
    content_hash BLOB    NOT NULL,
    model        TEXT    NOT NULL,
    tag          TEXT    NOT NULL,
    score        REAL    NOT NULL,
    PRIMARY KEY (content_hash, model, tag)
);
CREATE INDEX IF NOT EXISTS idx_object_tags_lookup ON object_tags(model, tag, score DESC);

-- Derived face data, populated asynchronously when a face server is configured.
-- Never journaled. A face_scans row with no faces rows means the photo was
-- scanned and nobody was found, so it is not scanned again.
CREATE TABLE IF NOT EXISTS face_scans (
    content_hash BLOB    NOT NULL,
    model        TEXT    NOT NULL,
    created_at   INTEGER NOT NULL,
    PRIMARY KEY (content_hash, model)
);

CREATE TABLE IF NOT EXISTS faces (
    content_hash BLOB    NOT NULL,
    model        TEXT    NOT NULL,
    seq          INTEGER NOT NULL,
    x            REAL    NOT NULL,
    y            REAL    NOT NULL,
    w            REAL    NOT NULL,
    h            REAL    NOT NULL,
    score        REAL    NOT NULL,
    vec          BLOB    NOT NULL,
    PRIMARY KEY (content_hash, model, seq)
);

-- Derived face-to-person matches. `owner` is the account's object name prefix.
-- A face has one row per person it resembles; the highest score wins, so each
-- person can be recomputed without looking at the others.
CREATE TABLE IF NOT EXISTS face_matches (
    owner        TEXT    NOT NULL,
    model        TEXT    NOT NULL,
    person       TEXT    NOT NULL,
    content_hash BLOB    NOT NULL,
    seq          INTEGER NOT NULL,
    score        REAL    NOT NULL,
    PRIMARY KEY (owner, model, person, content_hash, seq)
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS idx_face_matches_photo
    ON face_matches(content_hash, model, owner, seq);

-- Photos already compared with everyone the account has named.
CREATE TABLE IF NOT EXISTS face_matched_photos (
    owner        TEXT NOT NULL,
    model        TEXT NOT NULL,
    content_hash BLOB NOT NULL,
    PRIMARY KEY (owner, model, content_hash)
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS idx_face_matched_photos_hash
    ON face_matched_photos(content_hash, model);

-- What each person's matches were computed from. A different fingerprint means
-- they are out of date, whatever the reason.
CREATE TABLE IF NOT EXISTS face_people (
    owner       TEXT NOT NULL,
    model       TEXT NOT NULL,
    person      TEXT NOT NULL,
    fingerprint BLOB NOT NULL,
    PRIMARY KEY (owner, model, person)
) WITHOUT ROWID;

-- When each photo was taken, read from the photo itself. Never journaled.
-- `captured_at` is the camera's own clock as YYYY-MM-DDTHH:MM:SS; NULL means
-- the photo was read and has no date, so it is not read again.
CREATE TABLE IF NOT EXISTS photo_dates (
    content_hash BLOB PRIMARY KEY,
    captured_at  TEXT
) WITHOUT ROWID;
"#;

/// A version that was overwritten and can still be read and restored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OldVersion {
    pub version: ObjectVersion,
    pub superseded_at_unix_ms: u64,
}

/// One object version as the index holds it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObjectVersion {
    pub object_id: ObjectId,
    pub version: u64,
    pub name: String,
    pub size: u64,
    pub content_hash: Blake3,
    pub created_at_unix_ms: u64,
    pub lsn: Lsn,
    pub deleted_at_unix_ms: Option<u64>,
    pub crypto_scheme: u8,
}

/// An upload in flight on this node.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Session {
    pub session_id: String,
    pub name: String,
    pub created_at_unix_ms: u64,
    pub updated_at_unix_ms: u64,
    pub bytes: u64,
    pub crypto_scheme: u8,
}

impl Session {
    /// Bytes the client sent for a chunk that takes up `stored` bytes.
    pub fn sent_len(&self, stored: u32) -> u32 {
        match self.crypto_scheme {
            0 => stored,
            _ => stored.saturating_sub(crate::crypto::CRYPTO_OVERHEAD as u32),
        }
    }
}

/// Reference state for one chunk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChunkState {
    pub refcount: i64,
    pub tombstoned_at_unix_ms: Option<u64>,
}

/// An indexed packfile entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackEntry {
    pub pack_id: String,
    pub offset: u64,
    pub len: u32,
}

/// One face found in a photo. Derived data: recomputed by rescanning.
#[derive(Debug, Clone, PartialEq)]
pub struct Face {
    /// Left, top, width, height as fractions of the upright image.
    pub rect: [f32; 4],
    /// Detector confidence in `0.0..=1.0`.
    pub score: f32,
    /// L2-normalized recognition vector.
    pub vec: Vec<f32>,
}

/// How strongly one stored face resembles a person. Derived data.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FaceMatch {
    pub content_hash: Blake3,
    /// Position of the face among the photo's stored faces.
    pub seq: u32,
    pub score: f32,
}

/// How often one person appears in an account's live photos.
#[derive(Debug, Clone, PartialEq)]
pub struct PersonPhotos {
    pub person: String,
    pub count: u64,
    /// Name of the photo that shows the person best: one the user confirmed
    /// if possible, then the one where the face is largest.
    pub cover: String,
    /// Where the face is in it. See [`Face::rect`].
    pub cover_rect: [f32; 4],
}

/// Derived face data whose photo is no longer live.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DeadFaces {
    /// Scanned photos that no account has any more.
    pub photos: Vec<Blake3>,
    /// Photos compared with an account's people that this account, given by its
    /// object name prefix, has no more.
    pub matches: Vec<(String, Blake3)>,
}

/// Node-wide face indexing progress for one model.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FaceStats {
    /// Distinct live photos already scanned.
    pub scanned: u64,
    /// Distinct live photos.
    pub photos: u64,
    /// Faces found in live photos.
    pub faces: u64,
}

/// Live photos, matched by extension case-insensitively. The same types the
/// daemon can decode; anything else is never offered for scanning.
const LIVE_PHOTOS: &str = "FROM names n
     JOIN object_versions v ON v.object_id = n.object_id AND v.version = n.version
     WHERE (n.name LIKE '%.jpg' OR n.name LIKE '%.jpeg'
            OR n.name LIKE '%.png' OR n.name LIKE '%.webp')";

/// When a version `v` belongs in a newest-first listing: when the photo was
/// taken, by the camera's own clock, or else when the version was committed.
const SORT_AT: &str = "COALESCE(
    (SELECT CAST(strftime('%s', d.captured_at) AS INTEGER) * 1000 FROM photo_dates d
     WHERE d.content_hash = v.content_hash),
    v.created_at)";

/// The account folder `users/<id>/` a name is in. For other names it is some
/// other string, which never equals an account folder.
fn owner_sql(name: &str) -> String {
    format!("substr({name}, 1, 6 + instr(substr({name}, 7), '/'))")
}

/// Restricts [`LIVE_PHOTOS`] to one content, given after an `=`. Joining the
/// names by name makes that two index lookups instead of a scan of all names.
const NAMED_AS: &str = "n.name = v.name AND v.content_hash";

/// Restricts live names `n` to those under the owner prefix bound to `?1`.
const OWNED_NAMES: &str = "n.name >= ?1 AND n.name < ?1 || X'FF'";

/// Keeps only the match `m` that decides who a face is shown as. Without the
/// index hint SQLite compares every match with all the others.
const BEST_MATCH: &str = "NOT EXISTS (
    SELECT 1 FROM face_matches o INDEXED BY idx_face_matches_photo
    WHERE o.content_hash = m.content_hash AND o.model = m.model
      AND o.owner = m.owner AND o.seq = m.seq
      AND (o.score > m.score OR (o.score = m.score AND o.person < m.person)))";

fn insert_match(
    tx: &rusqlite::Transaction<'_>,
    owner: &str,
    model: &str,
    person: &str,
    found: &FaceMatch,
) -> Result<()> {
    tx.prepare_cached(
        "INSERT OR REPLACE INTO face_matches (owner, model, person, content_hash, seq, score)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
    )?
    .execute(params![
        owner,
        model,
        person,
        &found.content_hash.as_bytes()[..],
        found.seq,
        f64::from(found.score)
    ])?;
    Ok(())
}

fn vector_from_blob(blob: &[u8]) -> Vec<f32> {
    blob.as_chunks::<4>()
        .0
        .iter()
        .map(|b| f32::from_le_bytes(*b))
        .collect()
}

pub struct Index {
    conn: Connection,
    path: PathBuf,
}

impl Index {
    /// Open or create the index at `path`.
    ///
    /// Use `:memory:` for tests that do not care about persistence.
    pub fn open(path: &Path) -> Result<Self> {
        let mut conn = Connection::open(path)?;

        // WAL returns the resulting mode, so it needs a query rather than a
        // plain execute.
        let _: String = conn.query_row("PRAGMA journal_mode = WAL", [], |row| row.get(0))?;
        #[cfg(target_pointer_width = "64")]
        const WRITER_MMAP_BYTES: &str = "268435456";
        #[cfg(not(target_pointer_width = "64"))]
        const WRITER_MMAP_BYTES: &str = "33554432";
        conn.execute_batch(&format!(
            "PRAGMA synchronous = NORMAL;
             PRAGMA foreign_keys = ON;
             PRAGMA busy_timeout = 5000;
             PRAGMA temp_store = MEMORY;
             PRAGMA mmap_size = {WRITER_MMAP_BYTES};
             PRAGMA cache_size = -64000;"
        ))?;
        conn.execute_batch(SCHEMA)?;
        let _ = conn.execute(
            "ALTER TABLE object_versions ADD COLUMN crypto_scheme INTEGER NOT NULL DEFAULT 0",
            [],
        );
        let _ = conn.execute(
            "ALTER TABLE upload_sessions ADD COLUMN crypto_scheme INTEGER NOT NULL DEFAULT 0",
            [],
        );
        if conn
            .execute(
                "ALTER TABLE names ADD COLUMN size INTEGER NOT NULL DEFAULT 0",
                [],
            )
            .is_ok()
        {
            conn.execute(
                "UPDATE names
                 SET size = COALESCE(
                     (SELECT v.size FROM object_versions v
                      WHERE v.object_id = names.object_id AND v.version = names.version),
                     0
                 )",
                [],
            )?;
        }
        // Created after the column it reads, which older indexes gain above.
        conn.execute_batch(
            "CREATE INDEX IF NOT EXISTS idx_versions_encrypted
                 ON object_versions(size, object_id, version) WHERE crypto_scheme != 0;",
        )?;
        let version: i64 = conn.query_row("PRAGMA user_version", [], |row| row.get(0))?;
        if version != SCHEMA_VERSION {
            upgrade(&mut conn)?;
        }

        Ok(Index {
            conn,
            path: path.to_path_buf(),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Highest LSN materialized so far, or `None` if nothing has been applied.
    pub fn last_applied_lsn(&self) -> Result<Option<Lsn>> {
        let value: Option<i64> = self
            .conn
            .query_row(
                "SELECT CAST(value AS INTEGER) FROM meta WHERE key = 'last_applied_lsn'",
                [],
                |row| row.get(0),
            )
            .optional()?;
        Ok(value.map(|v| v as Lsn))
    }

    /// The LSN replay should resume from. Hand this straight to
    /// `JournalWriter::open_with`.
    pub fn resume_from(&self) -> Result<Lsn> {
        Ok(self.last_applied_lsn()?.map_or(0, |lsn| lsn + 1))
    }

    /// Encrypted object versions, smallest first.
    pub fn smallest_encrypted_versions(&self, limit: u32) -> Result<Vec<(ObjectId, u64)>> {
        let mut statement = self.conn.prepare(
            "SELECT object_id, version FROM object_versions
             WHERE crypto_scheme != 0 ORDER BY size, object_id, version LIMIT ?1",
        )?;
        let rows = statement.query_map([limit], |row| {
            Ok((row.get::<_, Vec<u8>>(0)?, row.get::<_, i64>(1)?))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (id, version) = row?;
            out.push((ObjectId(bytes16(&id)?), version as u64));
        }
        Ok(out)
    }

    /// The LSN replay would resume from according to the index file at `path`,
    /// read without creating, upgrading or otherwise changing it. `None` when
    /// there is no readable index of this node there.
    pub fn peek_resume_from(path: &Path, node_id: NodeId) -> Option<Lsn> {
        let conn = Connection::open_with_flags(
            path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .ok()?;
        let meta = |key: &str| {
            conn.query_row(
                "SELECT CAST(value AS TEXT) FROM meta WHERE key = ?1",
                [key],
                |row| row.get::<_, String>(0),
            )
            .ok()
        };
        if meta("node_id")? != node_id.to_string() {
            return None;
        }
        meta("last_applied_lsn")?
            .parse::<Lsn>()
            .ok()?
            .checked_add(1)
    }

    /// Force every committed index transaction to stable storage and return
    /// the cursor they reach.
    ///
    /// The index runs at `synchronous = NORMAL`: a power loss may roll it back
    /// to an earlier cursor, and replay puts the lost transactions back from
    /// the journal. That only works while the journal still holds the records
    /// they applied. Call this before removing anything an index rolled back
    /// past this point would still need: a compacted journal segment, or a
    /// pack file whose entries the index has just moved elsewhere.
    ///
    /// One transaction is committed at `synchronous = FULL`, which syncs the
    /// WAL and with it every transaction committed before it. It inserts and
    /// removes a placeholder row so that it always writes a page; it stores
    /// nothing.
    pub fn sync_durable(&mut self) -> Result<Option<Lsn>> {
        self.conn.pragma_update(None, "synchronous", "FULL")?;
        let synced = (|| -> Result<Option<Lsn>> {
            let tx = self.conn.transaction()?;
            let cursor = cursor_in(&tx)?;
            tx.execute(
                "INSERT INTO meta (key, value) VALUES ('sync_barrier', '1')
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                [],
            )?;
            tx.execute("DELETE FROM meta WHERE key = 'sync_barrier'", [])?;
            tx.commit()?;
            Ok(cursor.map(|cursor| cursor as Lsn))
        })();
        let restored = self.conn.pragma_update(None, "synchronous", "NORMAL");
        let cursor = synced?;
        restored?;
        Ok(cursor)
    }

    /// Open one write transaction that a group of commits shares.
    ///
    /// Every apply until [`Self::commit_group`] runs in a savepoint inside it,
    /// so each commit in the group sees the ones before it (version numbers,
    /// idempotency keys, quota usage) while no other connection sees any of
    /// them. The engine commits it only after the journal sync that makes the
    /// whole group durable.
    pub fn begin_group(&mut self) -> Result<()> {
        self.conn.execute_batch("BEGIN IMMEDIATE")?;
        Ok(())
    }

    /// Commit the group's transaction. On failure it is rolled back, so the
    /// cursor stays where it was before the group.
    pub fn commit_group(&mut self) -> Result<()> {
        if let Err(error) = self.conn.execute_batch("COMMIT") {
            self.rollback_group();
            return Err(error.into());
        }
        Ok(())
    }

    /// Discard the group's transaction, if one is open.
    pub fn rollback_group(&mut self) {
        if !self.conn.is_autocommit() {
            let _ = self.conn.execute_batch("ROLLBACK");
        }
    }

    /// How many records in the journal before `end` still describe something:
    /// the commits of the versions there, the deletes of those in Trash, and
    /// what has no position in the index (configuration, quota usage, audit
    /// events), all of which is assumed to be there. Never too few, give or
    /// take records that only an operator writes.
    pub fn live_records_before(&self, end: Lsn) -> Result<u64> {
        let live: i64 = self.conn.query_row(
            "SELECT (SELECT COUNT(*) FROM object_versions WHERE lsn < ?1)
                  + (SELECT COUNT(*) FROM object_versions WHERE deleted_at IS NOT NULL AND lsn < ?1)
                  + (SELECT COUNT(*) FROM config)
                  + (SELECT COUNT(*) FROM quota_usage)
                  + (SELECT COUNT(*) FROM security_events)",
            [i64_of(end)],
            |row| row.get(0),
        )?;
        Ok(u64::try_from(live).unwrap_or(0))
    }

    /// LSN of the most recent checkpoint record, which is what journal retention
    /// is measured against.
    pub fn checkpoint_lsn(&self) -> Result<Option<Lsn>> {
        let value: Option<i64> = self
            .conn
            .query_row(
                "SELECT CAST(value AS INTEGER) FROM meta WHERE key = 'checkpoint_lsn'",
                [],
                |row| row.get(0),
            )
            .optional()?;
        Ok(value.map(|v| v as Lsn))
    }

    /// Stamp the owning node. Refuses to adopt an index built by another node.
    pub fn bind_node(&mut self, node_id: NodeId) -> Result<()> {
        let existing: Option<String> = self
            .conn
            .query_row("SELECT value FROM meta WHERE key = 'node_id'", [], |row| {
                row.get(0)
            })
            .optional()?;

        match existing {
            Some(found) if found != node_id.to_string() => Err(Error::ForeignIndex {
                path: self.path.clone(),
                found,
                expected: node_id.to_string(),
            }),
            Some(_) => Ok(()),
            None => {
                self.conn.execute(
                    "INSERT INTO meta (key, value) VALUES ('node_id', ?1)",
                    params![node_id.to_string()],
                )?;
                Ok(())
            }
        }
    }

    /// Apply one record and advance the cursor, atomically.
    ///
    /// Returns `false` when the record is at or below the cursor, which means it
    /// has already been materialized. Callers may replay freely.
    pub fn apply(&mut self, lsn: Lsn, record: &Record) -> Result<bool> {
        crate::failpoint!("index.before_apply");
        record.validate_at(lsn)?;

        let tx = self.conn.savepoint()?;
        let applied = apply_in(&tx, lsn, record)?;
        tx.commit()?;

        crate::failpoint!("index.after_apply");
        Ok(applied)
    }

    /// Apply many records in one transaction.
    ///
    /// Either the whole batch lands with the cursor advanced past it, or none of
    /// it does. This is how replay materializes, and how the commit engine
    /// applies a group commit.
    pub fn apply_all(&mut self, records: &[(Lsn, Record)]) -> Result<u64> {
        crate::failpoint!("index.before_apply");
        let tx = self.conn.savepoint()?;
        let mut cursor = cursor_in(&tx)?.map(|c| c as Lsn);
        let mut cursor_dirty = false;
        let mut applied = 0;
        for (lsn, record) in records {
            record.validate_at(*lsn)?;
            if apply_in_with_cursor(&tx, &mut cursor, *lsn, record)? {
                applied += 1;
                cursor_dirty = true;
            }
        }
        if cursor_dirty {
            if let Some(last) = cursor {
                set_meta(&tx, "last_applied_lsn", &last.to_string())?;
            }
        }
        tx.commit()?;
        crate::failpoint!("index.after_apply");
        Ok(applied)
    }

    /// Apply replayed journal entries in one transaction. `None` marks an
    /// optional record kind this version does not understand: it changes no
    /// state, but the cursor still advances past it in the same transaction,
    /// so the index stays current with the journal and replay stays
    /// idempotent.
    pub fn apply_entries(&mut self, entries: &[(Lsn, Option<Record>)]) -> Result<u64> {
        let tx = self.conn.savepoint()?;
        let mut cursor = cursor_in(&tx)?.map(|c| c as Lsn);
        let mut cursor_dirty = false;
        let mut applied = 0;
        for (lsn, record) in entries {
            match record {
                Some(record) => {
                    record.validate_at(*lsn)?;
                    if apply_in_with_cursor(&tx, &mut cursor, *lsn, record)? {
                        applied += 1;
                        cursor_dirty = true;
                    }
                }
                None => {
                    if advance_cursor(&mut cursor, *lsn)? {
                        cursor_dirty = true;
                    }
                }
            }
        }
        if cursor_dirty {
            if let Some(last) = cursor {
                set_meta(&tx, "last_applied_lsn", &last.to_string())?;
            }
        }
        tx.commit()?;
        Ok(applied)
    }

    /// Apply a slice of decoded `(Lsn, Record)` pairs in one SQLite transaction,
    /// advancing `last_applied_lsn` atomically before commit.
    pub fn apply_record_batch(&mut self, records: &[(Lsn, Record)]) -> Result<u64> {
        let tx = self.conn.savepoint()?;
        let mut cursor = cursor_in(&tx)?.map(|c| c as Lsn);
        let mut cursor_dirty = false;
        let mut applied = 0;
        for (lsn, record) in records {
            record.validate_at(*lsn)?;
            if apply_in_with_cursor(&tx, &mut cursor, *lsn, record)? {
                applied += 1;
                cursor_dirty = true;
            }
        }
        if cursor_dirty {
            if let Some(last) = cursor {
                set_meta(&tx, "last_applied_lsn", &last.to_string())?;
            }
        }
        tx.commit()?;
        Ok(applied)
    }

    /// Live head for a name, or `None` if it never existed or was deleted.
    pub fn head(&self, name: &str) -> Result<Option<ObjectVersion>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT v.object_id, v.version, v.name, v.size, v.content_hash,
                    v.created_at, v.lsn, v.deleted_at, v.crypto_scheme
             FROM names n
             JOIN object_versions v
               ON v.object_id = n.object_id AND v.version = n.version
             WHERE n.name = ?1",
        )?;
        stmt.query_row(params![name], read_version)
            .optional()?
            .transpose()
    }

    pub fn version(&self, object_id: &ObjectId, version: u64) -> Result<Option<ObjectVersion>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT object_id, version, name, size, content_hash,
                    created_at, lsn, deleted_at, crypto_scheme
             FROM object_versions WHERE object_id = ?1 AND version = ?2",
        )?;
        stmt.query_row(params![&object_id.0[..], i64_of(version)], read_version)
            .optional()?
            .transpose()
    }

    /// Highest version ever recorded for `name` (live or deleted), in O(1) index lookup.
    pub fn latest_version_of(&self, name: &str) -> Result<Option<ObjectVersion>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT object_id, version, name, size, content_hash,
                    created_at, lsn, deleted_at, crypto_scheme
             FROM object_versions WHERE name = ?1 ORDER BY version DESC, lsn DESC LIMIT 1",
        )?;
        stmt.query_row(params![name], read_version)
            .optional()?
            .transpose()
    }

    /// Every version of a name, highest version first, including deleted ones.
    pub fn versions_of(&self, name: &str) -> Result<Vec<ObjectVersion>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT object_id, version, name, size, content_hash,
                    created_at, lsn, deleted_at, crypto_scheme
             FROM object_versions WHERE name = ?1 ORDER BY version DESC, lsn DESC",
        )?;
        let rows = stmt.query_map(params![name], read_version)?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
            .into_iter()
            .collect()
    }

    /// Deleted object versions that are still recoverable, ordered by visible
    /// name and newest version. The name is already owner-scoped by callers.
    pub fn list_trash(
        &self,
        prefix: &str,
        after: Option<&str>,
        limit: usize,
    ) -> Result<Vec<ObjectVersion>> {
        let mut stmt = self.conn.prepare_cached(&format!(
            "SELECT object_id, version, name, size, content_hash, created_at, lsn, deleted_at, crypto_scheme
             FROM object_versions
             WHERE deleted_at IS NOT NULL
               AND {lower} AND name < ?1 || X'FF'
               AND NOT EXISTS (
                   SELECT 1 FROM object_versions newer
                   WHERE newer.name = object_versions.name
                     AND newer.deleted_at IS NOT NULL
                     AND newer.version > object_versions.version
               )
             ORDER BY name, version DESC LIMIT ?3",
            lower = cursor_lower("name", prefix, after)
        )
        )?;
        let rows = stmt.query_map(params![prefix, after, i64_of(limit as u64)], read_version)?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
            .into_iter()
            .collect()
    }

    /// Deleted versions whose retention deadline has passed.
    pub fn expired_trash(&self, cutoff_ms: u64, limit: usize) -> Result<Vec<ObjectVersion>> {
        let mut stmt = self.conn.prepare(
            "SELECT object_id, version, name, size, content_hash, created_at, lsn, deleted_at, crypto_scheme
             FROM object_versions
             WHERE deleted_at IS NOT NULL AND deleted_at <= ?1
             ORDER BY deleted_at, lsn LIMIT ?2",
        )?;
        let rows = stmt.query_map(
            params![i64_of(cutoff_ms), i64_of(limit as u64)],
            read_version,
        )?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
            .into_iter()
            .collect()
    }

    /// Overwritten versions replaced at or before `cutoff_ms`, oldest first.
    pub fn expired_old_versions(&self, cutoff_ms: u64, limit: usize) -> Result<Vec<OldVersion>> {
        old_versions_in(
            &self.conn,
            "o.superseded_at <= ?1 ORDER BY o.superseded_at, o.name, o.version LIMIT ?2",
            params![i64_of(cutoff_ms), i64_of(limit as u64)],
        )
    }

    /// The overwritten versions under `prefix`, longest replaced first.
    pub fn oldest_old_versions(&self, prefix: &str, limit: usize) -> Result<Vec<OldVersion>> {
        old_versions_in(
            &self.conn,
            "o.name >= ?1 AND o.name < ?1 || X'FF'
             ORDER BY o.superseded_at, o.name, o.version LIMIT ?2",
            params![prefix, i64_of(limit as u64)],
        )
    }

    /// One overwritten version of `name`, or all of them, oldest first.
    pub fn old_versions_of(&self, name: &str, version: Option<u64>) -> Result<Vec<OldVersion>> {
        match version {
            Some(version) => old_versions_in(
                &self.conn,
                "o.name = ?1 AND o.version = ?2",
                params![name, i64_of(version)],
            ),
            None => old_versions_in(&self.conn, "o.name = ?1 ORDER BY o.version", params![name]),
        }
    }

    /// Bytes staged by open upload sessions under `prefix`, other than `except`.
    pub fn session_usage(&self, prefix: &str, except: &str) -> Result<u64> {
        let bytes: i64 = self
            .conn
            .prepare_cached(
                "SELECT COALESCE(SUM(bytes), 0) FROM upload_sessions
                 WHERE name >= ?1 AND name < ?1 || X'FF' AND session_id != ?2",
            )?
            .query_row(params![prefix, except], |row| row.get(0))?;
        Ok(bytes.max(0) as u64)
    }

    /// Plaintext bytes that overwritten versions under `prefix` hold beyond
    /// what the version after each of them holds.
    pub fn old_version_usage(&self, prefix: &str) -> Result<u64> {
        old_version_usage_in(&self.conn, prefix)
    }

    /// The metadata a version was committed with.
    pub(crate) fn user_meta(
        &self,
        object_id: &ObjectId,
        version: u64,
    ) -> Result<Vec<(String, String)>> {
        let encoded: Vec<u8> = self.conn.query_row(
            "SELECT user_meta FROM object_versions WHERE object_id = ?1 AND version = ?2",
            params![&object_id.0[..], i64_of(version)],
            |row| row.get(0),
        )?;
        postcard::from_bytes(&encoded).map_err(|error| Error::IndexCorrupt {
            detail: format!("unreadable object metadata: {error}"),
        })
    }

    /// Latest deleted version for a visible name, used by restore-by-name.
    pub fn trash_head(&self, name: &str) -> Result<Option<ObjectVersion>> {
        self.conn
            .query_row(
                "SELECT object_id, version, name, size, content_hash,
                        created_at, lsn, deleted_at, crypto_scheme
                 FROM object_versions
                 WHERE name = ?1 AND deleted_at IS NOT NULL
                 ORDER BY deleted_at DESC, version DESC LIMIT 1",
                params![name],
                read_version,
            )
            .optional()?
            .transpose()
    }

    /// Live names under a prefix, ordered, starting after `after`.
    pub fn list(&self, prefix: &str, after: Option<&str>, limit: usize) -> Result<Vec<String>> {
        let mut stmt = self.conn.prepare_cached(&format!(
            "SELECT name FROM names
             WHERE {lower} AND name < ?1 || X'FF'
             ORDER BY name LIMIT ?3",
            lower = cursor_lower("name", prefix, after)
        ))?;
        let rows = stmt.query_map(params![prefix, after, i64_of(limit as u64)], |row| {
            row.get(0)
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<String>>>()?)
    }

    /// Live object versions with full metadata under a prefix, ordered.
    pub fn list_details(
        &self,
        prefix: &str,
        after: Option<&str>,
        limit: usize,
    ) -> Result<Vec<ObjectVersion>> {
        let mut stmt = self.conn.prepare_cached(&format!(
            "SELECT v.object_id, v.version, v.name, v.size, v.content_hash, v.created_at, v.lsn, v.deleted_at, v.crypto_scheme
             FROM names n
             JOIN object_versions v ON n.object_id = v.object_id AND n.version = v.version
             WHERE {lower} AND n.name < ?1 || X'FF'
             ORDER BY n.name LIMIT ?3",
            lower = cursor_lower("n.name", prefix, after)
        )
        )?;
        let rows = stmt.query_map(params![prefix, after, i64_of(limit as u64)], |row| {
            let id: Vec<u8> = row.get(0)?;
            let version: i64 = row.get(1)?;
            let name: String = row.get(2)?;
            let size: i64 = row.get(3)?;
            let hash: Vec<u8> = row.get(4)?;
            let created_at: i64 = row.get(5)?;
            let lsn: i64 = row.get(6)?;
            let deleted_at: Option<i64> = row.get(7)?;
            let crypto_scheme: i64 = row.get(8).unwrap_or(0);
            Ok((
                id,
                version,
                name,
                size,
                hash,
                created_at,
                lsn,
                deleted_at,
                crypto_scheme,
            ))
        })?;
        let mut results = Vec::new();
        for r in rows {
            let (id, version, name, size, hash, created_at, lsn, deleted_at, crypto_scheme) = r?;
            results.push(ObjectVersion {
                object_id: ObjectId(bytes16(&id)?),
                version: version as u64,
                name,
                size: size as u64,
                content_hash: Blake3::from_bytes(bytes32(&hash)?),
                created_at_unix_ms: created_at as u64,
                lsn: lsn as u64,
                deleted_at_unix_ms: deleted_at.map(|v| v as u64),
                crypto_scheme: crypto_scheme as u8,
            });
        }
        Ok(results)
    }

    /// Logical plaintext bytes currently owned below a private namespace.
    /// This is derived from live names, so deleting and rebuilding the index
    /// reconstructs quota state without a second authority.
    pub fn logical_usage(&self, prefix: &str) -> Result<u64> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT COALESCE(SUM(size), 0)
             FROM names
             WHERE name >= ?1 AND name < ?1 || X'FF'",
        )?;
        let value: i64 = stmt.query_row(params![prefix], |row| row.get(0))?;
        if value < 0 {
            return Err(Error::IndexCorrupt {
                detail: "negative logical usage".to_string(),
            });
        }
        Ok(value as u64)
    }

    /// Reassemble the manifest for a version.
    pub fn body(&self, object_id: &ObjectId, version: u64) -> Result<Option<Body>> {
        let inline: Option<Option<Vec<u8>>> = self
            .conn
            .query_row(
                "SELECT inline_body FROM object_versions WHERE object_id = ?1 AND version = ?2",
                params![&object_id.0[..], i64_of(version)],
                |row| row.get(0),
            )
            .optional()?;

        let Some(inline) = inline else {
            return Ok(None);
        };
        if let Some(bytes) = inline {
            return Ok(Some(Body::Inline(bytes)));
        }

        let mut stmt = self.conn.prepare(
            "SELECT hash, len FROM version_chunks
             WHERE object_id = ?1 AND version = ?2 ORDER BY seq",
        )?;
        let rows = stmt.query_map(params![&object_id.0[..], i64_of(version)], |row| {
            Ok((row.get::<_, Vec<u8>>(0)?, row.get::<_, i64>(1)?))
        })?;

        let mut chunks = Vec::new();
        for row in rows {
            let (hash, len) = row?;
            chunks.push(ChunkRef {
                hash: Blake3::from_bytes(bytes32(&hash)?),
                len: len as u32,
            });
        }
        Ok(Some(Body::Chunked(chunks)))
    }

    /// A version's body with packed locations, ready for a read plan.
    pub fn planned_body(&self, object_id: &ObjectId, version: u64) -> Result<Option<PlannedBody>> {
        planned_body_in(&self.conn, object_id, version)
    }

    pub fn chunk_state(&self, hash: &Blake3) -> Result<Option<ChunkState>> {
        Ok(self
            .conn
            .query_row(
                "SELECT refcount, tombstoned_at FROM chunk_refs WHERE hash = ?1",
                params![&hash.as_bytes()[..]],
                |row| {
                    Ok(ChunkState {
                        refcount: row.get(0)?,
                        tombstoned_at_unix_ms: row.get::<_, Option<i64>>(1)?.map(|v| v as u64),
                    })
                },
            )
            .optional()?)
    }

    /// Return every chunk currently referenced by a live object. This is used
    /// by diagnostics to distinguish a missing payload from an unreferenced
    /// orphan that can be reclaimed by GC.
    pub fn active_chunk_hashes(&self) -> Result<Vec<Blake3>> {
        let mut stmt = self
            .conn
            .prepare("SELECT hash FROM chunk_refs WHERE refcount > 0 ORDER BY hash")?;
        let rows = stmt.query_map([], |row| row.get::<_, Vec<u8>>(0))?;
        let mut hashes = Vec::new();
        for row in rows {
            hashes.push(Blake3::from_bytes(bytes32(&row?)?));
        }
        Ok(hashes)
    }

    /// What an earlier request carrying this token produced, if any.
    ///
    /// A retry that finds a hit must return the original result rather than
    /// writing a second version.
    pub fn idempotent_result(&self, token: &str) -> Result<Option<(ObjectId, u64)>> {
        self.conn
            .query_row(
                "SELECT object_id, version FROM idempotency WHERE key = ?1",
                params![token],
                |row| Ok((row.get::<_, Vec<u8>>(0)?, row.get::<_, i64>(1)?)),
            )
            .optional()?
            .map(|(id, version)| Ok((ObjectId(bytes16(&id)?), version as u64)))
            .transpose()
    }

    pub fn config(&self, key: &str) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row(
                "SELECT value FROM config WHERE key = ?1",
                params![key],
                |row| row.get(0),
            )
            .optional()?)
    }

    /// Config entries sharing a prefix, in key order.
    pub fn config_prefix(&self, prefix: &str) -> Result<Vec<(String, String)>> {
        let mut stmt = self.conn.prepare(
            "SELECT key, value FROM config
             WHERE key >= ?1 AND key < ?1 || X'FF'
             ORDER BY key",
        )?;
        let rows = stmt.query_map(params![prefix], |row| Ok((row.get(0)?, row.get(1)?)))?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Return the durable byte total for a journaled quota scope.
    pub fn quota_usage(&self, scope_id: &str) -> Result<u64> {
        let bytes: Option<i64> = self
            .conn
            .query_row(
                "SELECT bytes FROM quota_usage WHERE scope_id = ?1",
                params![scope_id],
                |row| row.get(0),
            )
            .optional()?;
        Ok(bytes.unwrap_or(0).max(0) as u64)
    }

    /// Claim every chunk whose grace period has expired.
    ///
    /// The returned handle holds the index write transaction open. Unlink the
    /// blobs while holding it, then commit. That ordering is what makes the
    /// classic resurrection race impossible: no commit can take a new reference
    /// on a claimed chunk until this transaction resolves.
    ///
    /// If the process dies mid-collection the transaction rolls back, the chunks
    /// stay claimable, and any blob that was already unlinked shows up as a
    /// tombstoned chunk with no blob, which is harmless and nothing references.
    pub fn begin_collection(&mut self, tombstoned_before_ms: u64) -> Result<Collection<'_>> {
        self.begin_collection_with_orphans(tombstoned_before_ms, &std::collections::HashSet::new())
    }

    /// Include distinct disk candidates whose payload files have exceeded the
    /// grace period. Recheck every reference under the claim transaction, without
    /// persisting orphan timestamps or inventing journal-derived reference rows.
    pub(crate) fn begin_collection_with_orphans(
        &mut self,
        tombstoned_before_ms: u64,
        orphans: &std::collections::HashSet<Blake3>,
    ) -> Result<Collection<'_>> {
        let tx = self.conn.transaction()?;

        let mut hashes = {
            let mut stmt = tx.prepare(
                "SELECT hash FROM chunk_refs
                 WHERE refcount <= 0 AND tombstoned_at IS NOT NULL AND tombstoned_at <= ?1
                   AND NOT EXISTS (SELECT 1 FROM session_chunks s WHERE s.hash = chunk_refs.hash)
                   AND NOT EXISTS (SELECT 1 FROM version_chunks v WHERE v.hash = chunk_refs.hash)",
            )?;
            let rows = stmt.query_map(params![i64_of(tombstoned_before_ms)], |row| {
                row.get::<_, Vec<u8>>(0)
            })?;
            let mut out = Vec::new();
            for row in rows {
                out.push(Blake3::from_bytes(bytes32(&row?)?));
            }
            out
        };

        {
            let mut referenced = tx.prepare(
                "SELECT EXISTS (SELECT 1 FROM chunk_refs WHERE hash = ?1)
                     OR EXISTS (SELECT 1 FROM version_chunks WHERE hash = ?1)
                     OR EXISTS (SELECT 1 FROM session_chunks WHERE hash = ?1)",
            )?;
            for hash in orphans {
                let retained: bool =
                    referenced.query_row(params![&hash.as_bytes()[..]], |row| row.get(0))?;
                if !retained {
                    hashes.push(*hash);
                }
            }
        }

        for hash in &hashes {
            tx.execute(
                "DELETE FROM chunk_refs
                 WHERE hash = ?1 AND refcount <= 0 AND tombstoned_at IS NOT NULL",
                params![&hash.as_bytes()[..]],
            )?;
        }

        Ok(Collection { tx, hashes })
    }

    // ---- sessions: node-local, never journaled ----

    pub fn create_session(&mut self, session_id: &str, name: &str, now_ms: u64) -> Result<()> {
        self.conn.execute(
            "INSERT INTO upload_sessions (session_id, name, created_at, updated_at, bytes)
             VALUES (?1, ?2, ?3, ?3, 0)",
            params![session_id, name, i64_of(now_ms)],
        )?;
        Ok(())
    }

    pub fn touch_session(&mut self, session_id: &str, bytes: u64, now_ms: u64) -> Result<()> {
        self.conn.execute(
            "UPDATE upload_sessions SET bytes = ?2, updated_at = ?3 WHERE session_id = ?1",
            params![session_id, i64_of(bytes), i64_of(now_ms)],
        )?;
        Ok(())
    }

    pub fn set_session_crypto_scheme(&mut self, session_id: &str, scheme: u8) -> Result<()> {
        self.conn.execute(
            "UPDATE upload_sessions SET crypto_scheme = ?2 WHERE session_id = ?1",
            params![session_id, scheme as i64],
        )?;
        Ok(())
    }

    pub fn session_crypto_scheme(&self, session_id: &str) -> Result<Option<u8>> {
        let scheme: Option<i64> = self
            .conn
            .query_row(
                "SELECT crypto_scheme FROM upload_sessions WHERE session_id = ?1",
                params![session_id],
                |row| row.get(0),
            )
            .optional()?;
        Ok(scheme.map(|value| value as u8))
    }

    pub fn session(&self, session_id: &str) -> Result<Option<Session>> {
        Ok(self
            .conn
            .query_row(
                "SELECT session_id, name, created_at, updated_at, bytes, crypto_scheme
                 FROM upload_sessions WHERE session_id = ?1",
                params![session_id],
                read_session,
            )
            .optional()?)
    }

    pub fn sessions(&self) -> Result<Vec<Session>> {
        let mut stmt = self.conn.prepare(
            "SELECT session_id, name, created_at, updated_at, bytes, crypto_scheme
             FROM upload_sessions ORDER BY created_at",
        )?;
        let rows = stmt.query_map([], read_session)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Sessions untouched since `cutoff_ms`. The boot sweep drops these and the
    /// staging directories behind them.
    pub fn sessions_idle_since(&self, cutoff_ms: u64) -> Result<Vec<Session>> {
        let mut stmt = self.conn.prepare(
            "SELECT session_id, name, created_at, updated_at, bytes, crypto_scheme
             FROM upload_sessions WHERE updated_at <= ?1 ORDER BY updated_at",
        )?;
        let rows = stmt.query_map(params![i64_of(cutoff_ms)], read_session)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub fn record_session_chunk(
        &mut self,
        session_id: &str,
        seq: u32,
        hash: &Blake3,
        len: u32,
        now_ms: u64,
    ) -> Result<()> {
        let tx = self.conn.savepoint()?;
        let old_len: i64 = {
            let mut stmt = tx.prepare_cached(
                "SELECT len FROM session_chunks WHERE session_id = ?1 AND seq = ?2",
            )?;
            stmt.query_row(params![session_id, seq], |row| row.get(0))
                .optional()?
                .unwrap_or(0)
        };
        {
            let mut stmt = tx.prepare_cached(
                "INSERT OR REPLACE INTO session_chunks (session_id, seq, hash, len)
                 VALUES (?1, ?2, ?3, ?4)",
            )?;
            stmt.execute(params![session_id, seq, &hash.as_bytes()[..], len])?;
        }
        {
            let delta = i64::from(len) - old_len;
            let mut stmt = tx.prepare_cached(
                "UPDATE upload_sessions
                 SET bytes = MAX(0, bytes + ?2),
                     updated_at = ?3
                 WHERE session_id = ?1",
            )?;
            stmt.execute(params![session_id, delta, i64_of(now_ms)])?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Stored length of one session chunk, if staged.
    pub fn session_chunk_len(&self, session_id: &str, seq: u32) -> Result<Option<u32>> {
        Ok(self
            .conn
            .query_row(
                "SELECT len FROM session_chunks WHERE session_id = ?1 AND seq = ?2",
                params![session_id, seq],
                |row| row.get(0),
            )
            .optional()?)
    }

    /// `(chunk count, total stored bytes)` of a session, summed in SQL rather
    /// than materialized, so per-chunk admission stays proportional.
    pub fn session_chunk_totals(&self, session_id: &str) -> Result<(u64, u64)> {
        let (count, total): (i64, i64) = self.conn.query_row(
            "SELECT COUNT(*), COALESCE(SUM(len), 0) FROM session_chunks WHERE session_id = ?1",
            params![session_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        Ok((count as u64, total as u64))
    }

    pub fn session_chunks(&self, session_id: &str) -> Result<Vec<(u32, Blake3, u32)>> {
        let mut stmt = self.conn.prepare(
            "SELECT seq, hash, len FROM session_chunks
             WHERE session_id = ?1 ORDER BY seq",
        )?;
        let rows = stmt.query_map(params![session_id], |row| {
            let seq: u32 = row.get(0)?;
            let hash_bytes: Vec<u8> = row.get(1)?;
            let len: u32 = row.get(2)?;
            Ok((seq, hash_bytes, len))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (seq, hash_bytes, len) = row?;
            out.push((seq, Blake3::from_bytes(bytes32(&hash_bytes)?), len));
        }
        Ok(out)
    }

    pub fn drop_session(&mut self, session_id: &str) -> Result<bool> {
        self.conn.execute(
            "DELETE FROM session_chunks WHERE session_id = ?1",
            params![session_id],
        )?;
        let n = self.conn.execute(
            "DELETE FROM upload_sessions WHERE session_id = ?1",
            params![session_id],
        )?;
        Ok(n > 0)
    }

    /// SQLite self-check. Cheap enough for every boot in `quick` mode.
    pub fn integrity_check(&self, quick: bool) -> Result<String> {
        let pragma = if quick {
            "PRAGMA quick_check"
        } else {
            "PRAGMA integrity_check"
        };
        Ok(self.conn.query_row(pragma, [], |row| row.get(0))?)
    }

    /// Visit each distinct chunk hash referenced by a retained manifest, live
    /// or in Trash, streaming rather than materializing the set.
    pub fn for_each_referenced_chunk<F>(&self, mut visit: F) -> Result<()>
    where
        F: FnMut(Blake3) -> Result<()>,
    {
        referenced_chunks_in(&self.conn, &mut visit)
    }

    /// Visit every inline body with the manifest hash it must match.
    pub fn for_each_inline_body<F>(&self, mut visit: F) -> Result<()>
    where
        F: FnMut(ObjectId, u64, Blake3, u8, &[u8]) -> Result<()>,
    {
        inline_bodies_in(&self.conn, &mut visit)
    }

    /// The writer connection, for read-only helpers shared with readers.
    pub(crate) fn connection(&self) -> &Connection {
        &self.conn
    }

    pub fn pack_entry(&self, hash: &Blake3) -> Result<Option<PackEntry>> {
        pack_entry_in(&self.conn, hash)
    }

    pub fn remove_pack_entry(&mut self, hash: &Blake3) -> Result<bool> {
        let count = self.conn.execute(
            "DELETE FROM pack_entries WHERE hash = ?1",
            params![&hash.as_bytes()[..]],
        )?;
        Ok(count > 0)
    }

    pub fn list_pack_ids(&self) -> Result<Vec<String>> {
        list_pack_ids_in(&self.conn)
    }

    pub fn pack_entries_for_pack(&self, pack_id: &str) -> Result<Vec<(Blake3, u64, u32)>> {
        pack_entries_for_pack_in(&self.conn, pack_id)
    }

    pub fn insert_pack_entries(&mut self, entries: &[(Blake3, String, u64, u32)]) -> Result<()> {
        let tx = self.conn.transaction()?;
        {
            let mut stmt = tx.prepare(
                "INSERT INTO pack_entries (hash, pack_id, offset, len)
                 VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(hash) DO UPDATE SET
                    pack_id = excluded.pack_id,
                    offset = excluded.offset,
                    len = excluded.len",
            )?;
            for (hash, pack_id, offset, len) in entries {
                stmt.execute(params![
                    &hash.as_bytes()[..],
                    pack_id,
                    *offset as i64,
                    *len as i64,
                ])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Record pack locations recovered by a directory scan, without moving
    /// any hash that already has an indexed location. After an interrupted
    /// pack compaction the old and new packs both hold the same payloads; the
    /// indexed copy stays authoritative and the other pack becomes dead space
    /// for the next compaction.
    pub fn insert_pack_entries_if_absent(
        &mut self,
        entries: &[(Blake3, String, u64, u32)],
    ) -> Result<u64> {
        let tx = self.conn.transaction()?;
        let mut inserted = 0u64;
        {
            let mut stmt = tx.prepare(
                "INSERT INTO pack_entries (hash, pack_id, offset, len)
                 VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(hash) DO NOTHING",
            )?;
            for (hash, pack_id, offset, len) in entries {
                inserted += stmt.execute(params![
                    &hash.as_bytes()[..],
                    pack_id,
                    *offset as i64,
                    *len as i64,
                ])? as u64;
            }
        }
        tx.commit()?;
        Ok(inserted)
    }

    /// Store a derived L2-normalized embedding vector and optional zero-shot
    /// category tags for `content_hash`. Never touches the journal.
    pub fn put_embedding(
        &mut self,
        content_hash: Blake3,
        model: &str,
        dim: u32,
        vec: &[f32],
        created_at_unix_ms: u64,
        tags: &[(&str, f32)],
    ) -> Result<()> {
        let mut blob = Vec::with_capacity(vec.len().saturating_mul(4));
        for &v in vec {
            blob.extend_from_slice(&v.to_le_bytes());
        }
        let tx = self.conn.transaction()?;
        tx.execute(
            "INSERT OR REPLACE INTO object_embeddings (content_hash, model, dim, vec, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                &content_hash.as_bytes()[..],
                model,
                i64::from(dim),
                blob,
                i64_of(created_at_unix_ms),
            ],
        )?;
        tx.execute(
            "DELETE FROM object_tags WHERE content_hash = ?1 AND model = ?2",
            params![&content_hash.as_bytes()[..], model],
        )?;
        if !tags.is_empty() {
            let mut stmt = tx.prepare_cached(
                "INSERT OR REPLACE INTO object_tags (content_hash, model, tag, score)
                 VALUES (?1, ?2, ?3, ?4)",
            )?;
            for (tag, score) in tags {
                stmt.execute(params![
                    &content_hash.as_bytes()[..],
                    model,
                    *tag,
                    f64::from(*score),
                ])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Delete derived embeddings and tags (either for one model or all models).
    pub fn clear_embeddings(&mut self, model: Option<&str>) -> Result<u64> {
        let tx = self.conn.transaction()?;
        let removed = match model {
            Some(m) => {
                let n = tx.execute("DELETE FROM object_embeddings WHERE model = ?1", params![m])?
                    as u64;
                tx.execute("DELETE FROM object_tags WHERE model = ?1", params![m])?;
                n
            }
            None => {
                let n = tx.execute("DELETE FROM object_embeddings", [])? as u64;
                tx.execute("DELETE FROM object_tags", [])?;
                n
            }
        };
        tx.commit()?;
        Ok(removed)
    }

    /// Replace the faces recorded for one photo and mark it scanned, in one
    /// transaction. An empty slice records "scanned, nobody found".
    ///
    /// Derived state only: nothing is journaled, and losing it costs a rescan.
    pub fn put_faces(
        &mut self,
        content_hash: Blake3,
        model: &str,
        faces: &[Face],
        created_at_unix_ms: u64,
    ) -> Result<()> {
        let hash = &content_hash.as_bytes()[..];
        let tx = self.conn.transaction()?;
        for table in ["faces", "face_matches", "face_matched_photos"] {
            tx.execute(
                &format!("DELETE FROM {table} WHERE content_hash = ?1 AND model = ?2"),
                params![hash, model],
            )?;
        }
        {
            let mut stmt = tx.prepare_cached(
                "INSERT INTO faces (content_hash, model, seq, x, y, w, h, score, vec)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            )?;
            for (seq, face) in faces.iter().enumerate() {
                let [x, y, w, h] = face.rect.map(f64::from);
                let blob: Vec<u8> = face.vec.iter().flat_map(|v| v.to_le_bytes()).collect();
                stmt.execute(params![
                    hash,
                    model,
                    i64_of(seq as u64),
                    x,
                    y,
                    w,
                    h,
                    f64::from(face.score),
                    blob
                ])?;
            }
        }
        tx.execute(
            "INSERT OR REPLACE INTO face_scans (content_hash, model, created_at)
             VALUES (?1, ?2, ?3)",
            params![hash, model, i64_of(created_at_unix_ms)],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Forget all faces and scan markers for `model`, returning the number of
    /// photos that will be scanned again.
    pub fn clear_faces(&mut self, model: &str) -> Result<u64> {
        let tx = self.conn.transaction()?;
        for table in [
            "faces",
            "face_matches",
            "face_matched_photos",
            "face_people",
        ] {
            tx.execute(
                &format!("DELETE FROM {table} WHERE model = ?1"),
                params![model],
            )?;
        }
        let scans = tx.execute("DELETE FROM face_scans WHERE model = ?1", params![model])?;
        tx.commit()?;
        Ok(scans as u64)
    }

    /// Drop the faces, of every model, of those `photos` that are not live,
    /// returning the number of scans dropped.
    ///
    /// Face vectors are biometric, so they must not outlive the photo. A photo
    /// restored from the trash is simply scanned again. The candidates come
    /// from [`IndexReader::dead_faces`]; each is checked again here, because
    /// the photo may have been uploaded again since.
    pub fn prune_faces(&mut self, photos: &[Blake3]) -> Result<u64> {
        let gone = format!("NOT EXISTS (SELECT 1 {LIVE_PHOTOS} AND {NAMED_AS} = ?1)");
        let mut scans = 0;
        let tx = self.conn.transaction()?;
        for photo in photos {
            let hash = &photo.as_bytes()[..];
            tx.prepare_cached(&format!(
                "DELETE FROM faces WHERE content_hash = ?1 AND {gone}"
            ))?
            .execute(params![hash])?;
            scans += tx
                .prepare_cached(&format!(
                    "DELETE FROM face_scans WHERE content_hash = ?1 AND {gone}"
                ))?
                .execute(params![hash])?;
        }
        tx.commit()?;
        Ok(scans as u64)
    }

    /// Record when photos were taken; `None` means "read, but it has no date".
    ///
    /// Derived state only: nothing is journaled, and losing it costs a reread.
    pub fn put_photo_dates(&mut self, dates: &[(Blake3, Option<String>)]) -> Result<()> {
        let tx = self.conn.transaction()?;
        {
            let mut stmt = tx.prepare_cached(
                "INSERT OR REPLACE INTO photo_dates (content_hash, captured_at) VALUES (?1, ?2)",
            )?;
            for (hash, captured_at) in dates {
                stmt.execute(params![&hash.as_bytes()[..], captured_at])?;
            }
        }
        crate::failpoint!("index.during_photo_dates");
        {
            // Move the live files with this content to where they belong now.
            let mut stmt = tx.prepare_cached(&format!(
                "UPDATE names SET sort_at =
                     (SELECT {SORT_AT} FROM object_versions v
                      WHERE v.object_id = names.object_id AND v.version = names.version)
                 WHERE name IN (SELECT name FROM object_versions WHERE content_hash = ?1)"
            ))?;
            for (hash, _) in dates {
                stmt.execute(params![&hash.as_bytes()[..]])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Drop the dates of those `photos` that no object version has any more.
    ///
    /// The candidates come from [`IndexReader::dead_photo_dates`]; each is
    /// checked again here, because it may have been uploaded again since.
    pub fn prune_photo_dates(&mut self, photos: &[Blake3]) -> Result<()> {
        let tx = self.conn.transaction()?;
        {
            let mut stmt = tx.prepare_cached(
                "DELETE FROM photo_dates WHERE content_hash = ?1
                   AND NOT EXISTS (SELECT 1 FROM object_versions WHERE content_hash = ?1)",
            )?;
            for photo in photos {
                stmt.execute(params![&photo.as_bytes()[..]])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Drop person matches of those `(owner, photo)` pairs that are not live.
    ///
    /// Matches go as soon as their own account drops the photo, even if another
    /// account still has it. Checked again like [`Index::prune_faces`].
    pub fn prune_face_matches(&mut self, photos: &[(String, Blake3)]) -> Result<()> {
        let tx = self.conn.transaction()?;
        for (owner, photo) in photos {
            // Without the index hints SQLite walks all of the owner's rows.
            for table in [
                "face_matches INDEXED BY idx_face_matches_photo",
                "face_matched_photos INDEXED BY idx_face_matched_photos_hash",
            ] {
                tx.prepare_cached(&format!(
                    "DELETE FROM {table} WHERE owner = ?1 AND content_hash = ?2
                       AND NOT EXISTS (SELECT 1 {LIVE_PHOTOS} AND {OWNED_NAMES}
                                         AND {NAMED_AS} = ?2)"
                ))?
                .execute(params![owner, &photo.as_bytes()[..]])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Replace the matches of one account's `photos` and mark them compared
    /// with everyone the account has named.
    pub fn put_photo_matches(
        &mut self,
        owner: &str,
        model: &str,
        photos: &[Blake3],
        matches: &[(String, FaceMatch)],
    ) -> Result<()> {
        let tx = self.conn.transaction()?;
        {
            let mut clear = tx.prepare_cached(
                "DELETE FROM face_matches WHERE content_hash = ?1 AND model = ?2 AND owner = ?3",
            )?;
            let mut mark = tx.prepare_cached(
                "INSERT OR REPLACE INTO face_matched_photos (owner, model, content_hash)
                 VALUES (?1, ?2, ?3)",
            )?;
            for photo in photos {
                let hash = &photo.as_bytes()[..];
                clear.execute(params![hash, model, owner])?;
                mark.execute(params![owner, model, hash])?;
            }
            for (person, found) in matches {
                insert_match(&tx, owner, model, person, found)?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Replace one person's matches, recording what they were computed from.
    pub fn put_person_matches(
        &mut self,
        owner: &str,
        model: &str,
        person: &str,
        fingerprint: Blake3,
        matches: &[FaceMatch],
    ) -> Result<()> {
        let tx = self.conn.transaction()?;
        tx.execute(
            "DELETE FROM face_matches WHERE owner = ?1 AND model = ?2 AND person = ?3",
            params![owner, model, person],
        )?;
        for found in matches {
            insert_match(&tx, owner, model, person, found)?;
        }
        tx.execute(
            "INSERT OR REPLACE INTO face_people (owner, model, person, fingerprint)
             VALUES (?1, ?2, ?3, ?4)",
            params![owner, model, person, &fingerprint.as_bytes()[..]],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Drop everything derived about one person, for every model.
    pub fn forget_person(&mut self, owner: &str, person: &str) -> Result<()> {
        let tx = self.conn.transaction()?;
        for table in ["face_matches", "face_people"] {
            tx.execute(
                &format!("DELETE FROM {table} WHERE owner = ?1 AND person = ?2"),
                params![owner, person],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Open a read-only snapshot reader against the index.
    pub fn reader(&self) -> Result<IndexReader> {
        IndexReader::open(&self.path)
    }
}

/// A set of chunks claimed for collection, holding the index write transaction.
pub struct Collection<'a> {
    tx: Transaction<'a>,
    hashes: Vec<Blake3>,
}

impl Collection<'_> {
    /// Chunks that may now be unlinked from the blob store.
    pub fn hashes(&self) -> &[Blake3] {
        &self.hashes
    }

    pub fn is_empty(&self) -> bool {
        self.hashes.is_empty()
    }

    /// Check if a claimed chunk is resident in a packfile.
    pub fn is_packed(&self, hash: &Blake3) -> Result<bool> {
        let count: i64 = self.tx.query_row(
            "SELECT COUNT(*) FROM pack_entries WHERE hash = ?1",
            params![&hash.as_bytes()[..]],
            |row| row.get(0),
        )?;
        Ok(count > 0)
    }

    /// Remove a pack index entry atomically within the collection transaction.
    pub fn remove_pack_entry(&mut self, hash: &Blake3) -> Result<bool> {
        let count = self.tx.execute(
            "DELETE FROM pack_entries WHERE hash = ?1",
            params![&hash.as_bytes()[..]],
        )?;
        Ok(count > 0)
    }

    /// Give up the claim, leaving every chunk collectable again.
    pub fn abort(self) -> Result<()> {
        self.tx.rollback()?;
        Ok(())
    }

    /// Release the claim, after the blobs are gone.
    pub fn commit(self) -> Result<()> {
        self.tx.commit()?;
        Ok(())
    }
}

/// Lower bound of a paginated prefix range as one indexable predicate:
/// strictly after the cursor when the cursor lies at or beyond the prefix,
/// otherwise the prefix itself. A single bound lets SQLite seek straight to
/// the page instead of scanning from the prefix and filtering.
/// Visit each distinct chunk hash a retained manifest references, live or in
/// Trash, streaming rather than materializing the set.
pub(crate) fn referenced_chunks_in(
    conn: &Connection,
    visit: &mut dyn FnMut(Blake3) -> Result<()>,
) -> Result<()> {
    let mut stmt = conn.prepare("SELECT DISTINCT hash FROM version_chunks ORDER BY hash")?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let bytes: Vec<u8> = row.get(0)?;
        visit(Blake3::from_bytes(bytes32(&bytes)?))?;
    }
    Ok(())
}

fn old_versions_in(
    conn: &Connection,
    filter: &str,
    params: impl rusqlite::Params,
) -> Result<Vec<OldVersion>> {
    let mut stmt = conn.prepare_cached(&format!(
        "SELECT v.object_id, v.version, v.name, v.size, v.content_hash,
                v.created_at, v.lsn, v.deleted_at, v.crypto_scheme, o.superseded_at
         FROM old_versions o
         JOIN object_versions v ON v.object_id = o.object_id AND v.version = o.version
         WHERE {filter}"
    ))?;
    let rows = stmt.query_map(params, |row| {
        Ok((read_version(row)?, row.get::<_, i64>(9)?))
    })?;
    rows.map(|row| {
        let (version, superseded_at) = row?;
        Ok(OldVersion {
            version: version?,
            superseded_at_unix_ms: superseded_at.max(0) as u64,
        })
    })
    .collect()
}

fn old_version_usage_in(conn: &Connection, prefix: &str) -> Result<u64> {
    let mut stmt = conn.prepare_cached(
        "SELECT COALESCE(SUM(extra_bytes), 0) FROM old_versions
         WHERE name >= ?1 AND name < ?1 || X'FF'",
    )?;
    let bytes: i64 = stmt.query_row(params![prefix], |row| row.get(0))?;
    Ok(bytes.max(0) as u64)
}

/// Whether any retained manifest, live or in Trash, names this chunk.
pub(crate) fn is_referenced_in(conn: &Connection, hash: &Blake3) -> Result<bool> {
    let mut stmt =
        conn.prepare_cached("SELECT EXISTS(SELECT 1 FROM version_chunks WHERE hash = ?1)")?;
    Ok(stmt.query_row(params![&hash.as_bytes()[..]], |row| row.get(0))?)
}

/// Receives one inline body: its version, the manifest hash it must match,
/// its crypto scheme, and the stored bytes.
pub(crate) type InlineBodyVisitor<'a> =
    dyn FnMut(ObjectId, u64, Blake3, u8, &[u8]) -> Result<()> + 'a;

/// Visit every inline body with the manifest hash it must match.
pub(crate) fn inline_bodies_in(conn: &Connection, visit: &mut InlineBodyVisitor<'_>) -> Result<()> {
    let mut stmt = conn.prepare(
        "SELECT object_id, version, content_hash, crypto_scheme, inline_body
         FROM object_versions WHERE inline_body IS NOT NULL",
    )?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let object_id: Vec<u8> = row.get(0)?;
        let version: i64 = row.get(1)?;
        let hash: Vec<u8> = row.get(2)?;
        let scheme: i64 = row.get(3)?;
        let body: Vec<u8> = row.get(4)?;
        visit(
            ObjectId(bytes16(&object_id)?),
            version as u64,
            Blake3::from_bytes(bytes32(&hash)?),
            scheme as u8,
            &body,
        )?;
    }
    Ok(())
}

pub(crate) fn pack_entry_in(conn: &Connection, hash: &Blake3) -> Result<Option<PackEntry>> {
    let mut stmt =
        conn.prepare_cached("SELECT pack_id, offset, len FROM pack_entries WHERE hash = ?1")?;
    let entry = stmt
        .query_row(params![&hash.as_bytes()[..]], |row| {
            Ok(PackEntry {
                pack_id: row.get(0)?,
                offset: row.get::<_, i64>(1)? as u64,
                len: row.get::<_, i64>(2)? as u32,
            })
        })
        .optional()?;
    Ok(entry)
}

pub(crate) fn list_pack_ids_in(conn: &Connection) -> Result<Vec<String>> {
    let mut stmt = conn.prepare("SELECT DISTINCT pack_id FROM pack_entries")?;
    let rows = stmt.query_map([], |row| row.get(0))?;
    let mut ids = Vec::new();
    for r in rows {
        ids.push(r?);
    }
    Ok(ids)
}

pub(crate) fn pack_entries_for_pack_in(
    conn: &Connection,
    pack_id: &str,
) -> Result<Vec<(Blake3, u64, u32)>> {
    let mut stmt = conn.prepare(
        "SELECT hash, offset, len FROM pack_entries WHERE pack_id = ?1 ORDER BY offset ASC",
    )?;
    let mut rows = stmt.query(params![pack_id])?;
    let mut entries = Vec::new();
    while let Some(row) = rows.next()? {
        let hash: Vec<u8> = row.get(0)?;
        let offset: i64 = row.get(1)?;
        let len: i64 = row.get(2)?;
        // A malformed hash is index damage to report, not a reason to panic.
        entries.push((
            Blake3::from_bytes(bytes32(&hash)?),
            offset as u64,
            len as u32,
        ));
    }
    Ok(entries)
}

/// The order of a listing, and the object it continues after.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ListCursor {
    Name(Option<String>),
    /// Newest first by [`Listed::sort_at`], and by name within one instant.
    Newest(Option<(i64, String)>),
}

/// One object of a listing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Listed {
    pub version: ObjectVersion,
    /// When the photo was taken, by the camera's own clock read as UTC, or else
    /// when the version was committed. Unix milliseconds.
    pub sort_at: i64,
}

impl ListCursor {
    /// The same order, continuing after `last`.
    pub fn after(&self, last: &Listed) -> Self {
        let name = last.version.name.clone();
        match self {
            Self::Name(_) => Self::Name(Some(name)),
            Self::Newest(_) => Self::Newest(Some((last.sort_at, name))),
        }
    }

    /// The condition and `ORDER BY` terms on `names n`, for the prefix bound to
    /// `?1`, [`ListCursor::name`] to `?2` and [`ListCursor::sort_at`] to `?3`.
    fn sql(&self, prefix: &str) -> (String, &'static str) {
        let end = "AND n.name < ?1 || X'FF'";
        match self {
            Self::Name(after) => (
                format!("{} {end}", cursor_lower("n.name", prefix, after.as_deref())),
                "n.name",
            ),
            Self::Newest(_) => (
                format!(
                    "n.sort_at <= ?3 AND (n.sort_at < ?3 OR n.name > ?2) AND n.name >= ?1 {end}"
                ),
                "n.sort_at DESC, n.name",
            ),
        }
    }

    fn name(&self) -> &str {
        match self {
            Self::Name(after) => after.as_deref().unwrap_or_default(),
            Self::Newest(after) => after.as_ref().map_or("", |(_, name)| name),
        }
    }

    fn sort_at(&self) -> i64 {
        match self {
            Self::Newest(Some((sort_at, _))) => *sort_at,
            _ => i64::MAX,
        }
    }
}

fn read_listed(row: &rusqlite::Row) -> rusqlite::Result<Result<Listed>> {
    let sort_at = row.get(9)?;
    Ok(read_version(row)?.map(|version| Listed { version, sort_at }))
}

fn cursor_lower(column: &str, prefix: &str, after: Option<&str>) -> String {
    match after {
        Some(after) if after >= prefix => format!("{column} > ?2"),
        _ => format!("{column} >= ?1"),
    }
}

/// What a read needs to stream a version: its inline bytes, or every chunk in
/// order with its packed location when it has one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlannedBody {
    Inline(Vec<u8>),
    Chunked(Vec<(Blake3, u32, Option<PackEntry>)>),
}

/// Resolve a version's body and pack locations in two statements, however
/// many chunks it has, instead of one pack lookup per chunk.
fn planned_body_in(
    conn: &Connection,
    object_id: &ObjectId,
    version: u64,
) -> Result<Option<PlannedBody>> {
    let inline: Option<Option<Vec<u8>>> = conn
        .query_row(
            "SELECT inline_body FROM object_versions WHERE object_id = ?1 AND version = ?2",
            params![&object_id.0[..], i64_of(version)],
            |row| row.get(0),
        )
        .optional()?;
    let Some(inline) = inline else {
        return Ok(None);
    };
    if let Some(bytes) = inline {
        return Ok(Some(PlannedBody::Inline(bytes)));
    }

    let mut stmt = conn.prepare_cached(
        "SELECT c.hash, c.len, p.pack_id, p.offset, p.len
         FROM version_chunks c
         LEFT JOIN pack_entries p ON p.hash = c.hash
         WHERE c.object_id = ?1 AND c.version = ?2
         ORDER BY c.seq",
    )?;
    let mut rows = stmt.query(params![&object_id.0[..], i64_of(version)])?;
    let mut chunks = Vec::new();
    while let Some(row) = rows.next()? {
        let hash: Vec<u8> = row.get(0)?;
        let len: i64 = row.get(1)?;
        let pack_id: Option<String> = row.get(2)?;
        let pack_entry = match pack_id {
            Some(pack_id) => Some(PackEntry {
                pack_id,
                offset: row.get::<_, i64>(3)? as u64,
                len: row.get::<_, i64>(4)? as u32,
            }),
            None => None,
        };
        chunks.push((Blake3::from_bytes(bytes32(&hash)?), len as u32, pack_entry));
    }
    Ok(Some(PlannedBody::Chunked(chunks)))
}

// ---- record application ----

fn cursor_in(tx: &Connection) -> Result<Option<i64>> {
    let mut stmt = tx
        .prepare_cached("SELECT CAST(value AS INTEGER) FROM meta WHERE key = 'last_applied_lsn'")?;
    Ok(stmt.query_row([], |row| row.get(0)).optional()?)
}

/// Validate and advance an in-memory cursor for `lsn`.
///
/// Records at or below the cursor are already materialized. Above it, only the
/// very next LSN may be applied: a gap means a durable record was never
/// materialized, and moving the cursor past it would hide that record from
/// every later replay.
fn advance_cursor(cursor: &mut Option<Lsn>, lsn: Lsn) -> Result<bool> {
    if let Some(current) = *cursor {
        if lsn <= current {
            return Ok(false);
        }
        if lsn != current + 1 {
            return Err(Error::IndexGap {
                cursor: current,
                lsn,
            });
        }
    }
    *cursor = Some(lsn);
    Ok(true)
}

fn apply_in(tx: &Connection, lsn: Lsn, record: &Record) -> Result<bool> {
    let mut cursor = cursor_in(tx)?.map(|c| c as Lsn);
    if !apply_in_with_cursor(tx, &mut cursor, lsn, record)? {
        return Ok(false);
    }
    set_meta(tx, "last_applied_lsn", &lsn.to_string())?;
    Ok(true)
}

fn apply_in_with_cursor(
    tx: &Connection,
    cursor: &mut Option<Lsn>,
    lsn: Lsn,
    record: &Record,
) -> Result<bool> {
    if !advance_cursor(cursor, lsn)? {
        return Ok(false);
    }

    match record {
        Record::ObjectCommit(commit) => apply_commit(tx, lsn, commit)?,
        Record::ObjectDelete(delete) => apply_delete(tx, delete)?,
        Record::ObjectRestore(restore) => apply_restore(tx, restore)?,
        Record::ObjectPurge(purge) => apply_purge(tx, purge)?,
        Record::ConfigSet(set) => {
            let mut stmt = tx.prepare_cached(
                "INSERT INTO config (key, value, lsn) VALUES (?1, ?2, ?3)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value, lsn = excluded.lsn",
            )?;
            stmt.execute(params![set.key, set.value, i64_of(lsn)])?;
        }
        Record::Checkpoint(checkpoint) => {
            set_meta(tx, "checkpoint_lsn", &checkpoint.up_to_lsn.to_string())?;
        }
        Record::QuotaUsage(usage) => {
            let mut stmt = tx.prepare_cached(
                "INSERT INTO quota_usage (scope_id, bytes) VALUES (?1, ?2)
                 ON CONFLICT(scope_id) DO UPDATE SET
                    bytes = excluded.bytes",
            )?;
            stmt.execute(params![usage.scope_id, i64_of(usage.bytes)])?;
        }
        Record::SecurityEvent(event) => {
            let mut stmt = tx.prepare_cached(
                "INSERT INTO security_events
                    (event_id, lsn, actor_account_id, target_account_id, target_token_id,
                     action, result, created_at, correlation_id, detail)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
                 ON CONFLICT(event_id) DO UPDATE SET
                    lsn = MIN(security_events.lsn, excluded.lsn),
                    actor_account_id = excluded.actor_account_id,
                    target_account_id = excluded.target_account_id,
                    target_token_id = excluded.target_token_id,
                    action = excluded.action,
                    result = excluded.result,
                    created_at = excluded.created_at,
                    correlation_id = excluded.correlation_id,
                    detail = excluded.detail",
            )?;
            stmt.execute(params![
                event.event_id,
                i64_of(lsn),
                event.actor_account_id,
                event.target_account_id,
                event.target_token_id,
                event.action,
                event.result,
                i64_of(event.created_at_unix_ms),
                event.correlation_id,
                event.detail,
            ])?;
        }
        Record::Annotation(_) => {}
    }

    Ok(true)
}

fn apply_commit(tx: &Connection, lsn: Lsn, commit: &ObjectCommit) -> Result<()> {
    let inline = match &commit.body {
        Body::Inline(bytes) => Some(bytes.as_slice()),
        Body::Chunked(_) => None,
    };
    let user_meta =
        postcard::to_stdvec(&commit.user_meta).map_err(|e| Error::Encode(e.to_string()))?;
    let already_existed: bool = {
        let mut stmt = tx.prepare_cached(
            "SELECT 1 FROM object_versions WHERE object_id = ?1 AND version = ?2",
        )?;
        stmt.query_row(
            params![&commit.object_id.0[..], i64_of(commit.version)],
            |_| Ok(true),
        )
        .optional()?
        .unwrap_or(false)
    };

    {
        let mut stmt = tx.prepare_cached(
            "INSERT INTO object_versions
                (object_id, version, name, size, content_hash, inline_body, user_meta,
                 created_at, lsn, deleted_at, crypto_scheme)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, NULL, ?10)
             ON CONFLICT(object_id, version) DO UPDATE SET
                name = excluded.name, size = excluded.size,
                content_hash = excluded.content_hash, inline_body = excluded.inline_body,
                user_meta = excluded.user_meta, created_at = excluded.created_at,
                lsn = excluded.lsn, deleted_at = object_versions.deleted_at,
                crypto_scheme = excluded.crypto_scheme",
        )?;
        stmt.execute(params![
            &commit.object_id.0[..],
            i64_of(commit.version),
            commit.name,
            i64_of(commit.size),
            &commit.content_hash.as_bytes()[..],
            inline,
            user_meta,
            i64_of(commit.created_at_unix_ms),
            i64_of(lsn),
            commit.crypto_scheme as i64,
        ])?;
    }

    if let Body::Chunked(chunks) = &commit.body {
        if !already_existed {
            {
                let mut del_stmt = tx.prepare_cached(
                    "DELETE FROM version_chunks WHERE object_id = ?1 AND version = ?2",
                )?;
                del_stmt.execute(params![&commit.object_id.0[..], i64_of(commit.version)])?;
            }
            for (seq, chunk) in chunks.iter().enumerate() {
                {
                    let mut ins_stmt = tx.prepare_cached(
                        "INSERT INTO version_chunks (object_id, version, seq, hash, len)
                         VALUES (?1, ?2, ?3, ?4, ?5)",
                    )?;
                    ins_stmt.execute(params![
                        &commit.object_id.0[..],
                        i64_of(commit.version),
                        seq as i64,
                        &chunk.hash.as_bytes()[..],
                        chunk.len as i64,
                    ])?;
                }
                take_reference(tx, &chunk.hash)?;
            }
        }
    }

    if let Some((_, token)) = commit
        .user_meta
        .iter()
        .find(|(key, _)| key == IDEMPOTENCY_META_KEY)
    {
        let mut stmt = tx.prepare_cached(
            "INSERT INTO idempotency (key, object_id, version, lsn) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(key) DO UPDATE SET
                object_id = excluded.object_id, version = excluded.version, lsn = excluded.lsn",
        )?;
        stmt.execute(params![
            token,
            &commit.object_id.0[..],
            i64_of(commit.version),
            i64_of(lsn)
        ])?;
    }

    link_version(tx, &commit.name, i64_of(commit.version))?;
    refresh_head(tx, &commit.name)?;
    Ok(())
}

fn apply_delete(tx: &Connection, delete: &ObjectDelete) -> Result<()> {
    // A delete naming no version tombstones every live version of the object.
    let versions: Vec<i64> = match delete.version {
        Some(version) => {
            let mut stmt = tx.prepare_cached(
                "SELECT version FROM object_versions
                 WHERE object_id = ?1 AND version = ?2 AND deleted_at IS NULL",
            )?;
            let rows = stmt
                .query_map(params![&delete.object_id.0[..], i64_of(version)], |row| {
                    row.get(0)
                })?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        }
        None => {
            let mut stmt = tx.prepare_cached(
                "SELECT version FROM object_versions
                 WHERE object_id = ?1 AND deleted_at IS NULL",
            )?;
            let rows = stmt.query_map(params![&delete.object_id.0[..]], |row| row.get(0))?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        }
    };

    for version in versions {
        // Only the transition from live to deleted releases references, so a
        // repeated delete cannot drive a refcount negative.
        let changed = {
            let mut stmt = tx.prepare_cached(
                "UPDATE object_versions SET deleted_at = ?3
                 WHERE object_id = ?1 AND version = ?2 AND deleted_at IS NULL",
            )?;
            stmt.execute(params![
                &delete.object_id.0[..],
                version,
                i64_of(delete.deleted_at_unix_ms)
            ])?
        };
        if changed == 0 {
            continue;
        }

        let hashes: Vec<Vec<u8>> = {
            let mut stmt = tx.prepare_cached(
                "SELECT hash FROM version_chunks WHERE object_id = ?1 AND version = ?2",
            )?;
            let rows =
                stmt.query_map(params![&delete.object_id.0[..], version], |row| row.get(0))?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        };
        for hash in hashes {
            release_reference(
                tx,
                &Blake3::from_bytes(bytes32(&hash)?),
                delete.deleted_at_unix_ms,
            )?;
        }
    }

    match delete.version {
        Some(version) => link_version(tx, &delete.name, i64_of(version))?,
        None => link_all_versions(tx, Some(&delete.name))?,
    }
    refresh_head(tx, &delete.name)?;
    Ok(())
}

fn apply_restore(tx: &Connection, restore: &ObjectRestore) -> Result<()> {
    let changed = {
        let mut stmt = tx.prepare_cached(
            "UPDATE object_versions SET deleted_at = NULL
             WHERE object_id = ?1 AND version = ?2 AND deleted_at IS NOT NULL",
        )?;
        stmt.execute(params![&restore.object_id.0[..], i64_of(restore.version)])?
    };
    if changed == 0 {
        return Ok(());
    }

    let hashes: Vec<Vec<u8>> = {
        let mut stmt = tx.prepare_cached(
            "SELECT hash FROM version_chunks WHERE object_id = ?1 AND version = ?2",
        )?;
        let rows = stmt.query_map(
            params![&restore.object_id.0[..], i64_of(restore.version)],
            |row| row.get(0),
        )?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };
    for hash in hashes {
        take_reference(tx, &Blake3::from_bytes(bytes32(&hash)?))?;
    }
    link_version(tx, &restore.name, i64_of(restore.version))?;
    refresh_head(tx, &restore.name)?;
    Ok(())
}

fn apply_purge(tx: &Connection, purge: &ObjectPurge) -> Result<()> {
    let deleted_at: Option<Option<i64>> = {
        let mut stmt = tx.prepare_cached(
            "SELECT deleted_at FROM object_versions
             WHERE object_id = ?1 AND version = ?2",
        )?;
        stmt.query_row(
            params![&purge.object_id.0[..], i64_of(purge.version)],
            |row| row.get(0),
        )
        .optional()?
    };
    if deleted_at.flatten().is_none() {
        return Ok(());
    }

    // ObjectDelete already released this version's chunk references and
    // started their grace period. Purging removes the historical manifest;
    // releasing again would under-count shared chunks.
    {
        let mut stmt =
            tx.prepare_cached("DELETE FROM version_chunks WHERE object_id = ?1 AND version = ?2")?;
        stmt.execute(params![&purge.object_id.0[..], i64_of(purge.version)])?;
    }
    {
        let mut stmt =
            tx.prepare_cached("DELETE FROM idempotency WHERE object_id = ?1 AND version = ?2")?;
        stmt.execute(params![&purge.object_id.0[..], i64_of(purge.version)])?;
    }
    {
        let mut stmt = tx.prepare_cached(
            "DELETE FROM object_versions WHERE object_id = ?1 AND version = ?2 AND deleted_at IS NOT NULL",
        )?;
        stmt.execute(params![&purge.object_id.0[..], i64_of(purge.version)])?;
    }
    refresh_head(tx, &purge.name)?;
    Ok(())
}

/// Take a reference, clearing any tombstone in the same statement.
///
/// This is the atomic resurrection rule: a chunk cannot be both referenced and
/// awaiting collection, and the transition happens without a window.
fn take_reference(tx: &Connection, hash: &Blake3) -> Result<()> {
    let mut stmt = tx.prepare_cached(
        "INSERT INTO chunk_refs (hash, refcount, tombstoned_at) VALUES (?1, 1, NULL)
         ON CONFLICT(hash) DO UPDATE SET
            refcount = chunk_refs.refcount + 1,
            tombstoned_at = NULL",
    )?;
    stmt.execute(params![&hash.as_bytes()[..]])?;
    Ok(())
}

/// Release a reference, starting the grace period if it was the last one.
fn release_reference(tx: &Connection, hash: &Blake3, now_ms: u64) -> Result<()> {
    let mut stmt = tx.prepare_cached(
        "UPDATE chunk_refs
         SET refcount = refcount - 1,
             tombstoned_at = CASE
                 WHEN refcount - 1 <= 0 AND tombstoned_at IS NULL THEN ?2
                 ELSE tombstoned_at
             END
         WHERE hash = ?1",
    )?;
    stmt.execute(params![&hash.as_bytes()[..], i64_of(now_ms)])?;
    Ok(())
}

/// Bring an index written by another version up to date, all or nothing.
///
/// An older version keeps `names` without filling in `sort_at`, does not know
/// `old_versions`, and marks the index with its own version. So this also repairs an index that went back to
/// an older version for a while.
fn upgrade(conn: &mut Connection) -> Result<()> {
    let tx = conn.transaction()?;
    let has_column = tx
        .query_row(
            "SELECT 1 FROM pragma_table_info('names') WHERE name = 'sort_at'",
            [],
            |_| Ok(()),
        )
        .optional()?
        .is_some();
    if !has_column {
        tx.execute(
            "ALTER TABLE names ADD COLUMN sort_at INTEGER NOT NULL DEFAULT 0",
            [],
        )?;
    }
    crate::failpoint!("index.during_upgrade");
    tx.execute_batch(&format!(
        "DROP INDEX IF EXISTS idx_names_newest;
         UPDATE names SET sort_at = COALESCE(
             (SELECT {SORT_AT} FROM object_versions v
              WHERE v.object_id = names.object_id AND v.version = names.version), 0);
         CREATE INDEX idx_names_newest ON names({owner}, sort_at DESC, name);",
        owner = owner_sql("name")
    ))?;
    link_all_versions(&tx, None)?;
    tx.pragma_update(None, "user_version", SCHEMA_VERSION)?;
    tx.commit()?;
    Ok(())
}

/// Update `old_versions` after one version of a name was added, deleted or
/// restored. Call it before [`refresh_head`]: until then `names` and
/// `old_versions` still describe every other live version, which is what makes
/// this a few index lookups however many versions the name has.
fn link_version(tx: &Connection, name: &str, version: i64) -> Result<()> {
    let live: bool = tx
        .prepare_cached(
            "SELECT EXISTS(SELECT 1 FROM object_versions
             WHERE name = ?1 AND version = ?2 AND deleted_at IS NULL)",
        )?
        .query_row(params![name, version], |row| row.get(0))?;
    let below: Option<i64> = tx
        .prepare_cached(
            "SELECT MAX(version) FROM (
                 SELECT MAX(version) AS version FROM old_versions
                 WHERE name = ?1 AND version < ?2
                 UNION ALL
                 SELECT version FROM names WHERE name = ?1 AND version < ?2)",
        )?
        .query_row(params![name, version], |row| row.get(0))?;
    let above: Option<i64> = tx
        .prepare_cached(
            "SELECT MIN(version) FROM (
                 SELECT MIN(version) AS version FROM old_versions
                 WHERE name = ?1 AND version > ?2
                 UNION ALL
                 SELECT version FROM names WHERE name = ?1 AND version > ?2)",
        )?
        .query_row(params![name, version], |row| row.get(0))?;

    let set_next = |version: i64, next: Option<i64>| -> Result<()> {
        let Some(next) = next else {
            tx.prepare_cached("DELETE FROM old_versions WHERE name = ?1 AND version = ?2")?
                .execute(params![name, version])?;
            return Ok(());
        };
        tx.prepare_cached(
            "INSERT OR REPLACE INTO old_versions
                 (name, version, object_id, superseded_at, extra_bytes)
             SELECT v.name, v.version, v.object_id, MAX(v.created_at, n.created_at),
                    CASE WHEN v.content_hash = n.content_hash THEN 0 ELSE v.size END
             FROM object_versions v
             JOIN object_versions n ON n.name = v.name AND n.version = ?3
             WHERE v.name = ?1 AND v.version = ?2",
        )?
        .execute(params![name, version, next])?;
        Ok(())
    };
    set_next(version, above.filter(|_| live))?;
    if let Some(below) = below {
        set_next(below, if live { Some(version) } else { above })?;
    }
    Ok(())
}

/// Recompute `old_versions` from scratch, for one name or for all of them.
fn link_all_versions(tx: &Connection, name: Option<&str>) -> Result<()> {
    let only = if name.is_some() {
        "name = ?1"
    } else {
        "?1 IS NULL"
    };
    tx.prepare_cached(&format!("DELETE FROM old_versions WHERE {only}"))?
        .execute(params![name])?;
    tx.prepare_cached(&format!(
        "INSERT OR REPLACE INTO old_versions
             (name, version, object_id, superseded_at, extra_bytes)
         SELECT name, version, object_id, MAX(created_at, next_created_at),
                CASE WHEN content_hash = next_hash THEN 0 ELSE size END
         FROM (SELECT name, version, object_id, size, content_hash, created_at,
                      LEAD(created_at) OVER following AS next_created_at,
                      LEAD(content_hash) OVER following AS next_hash
               FROM object_versions
               WHERE deleted_at IS NULL AND {only}
               WINDOW following AS (PARTITION BY name ORDER BY version))
         WHERE next_created_at IS NOT NULL"
    ))?
    .execute(params![name])?;
    Ok(())
}

/// Recompute the live head for a name: its highest live version.
///
/// Derived rather than tracked incrementally, so a commit and a delete cannot
/// leave the head disagreeing with the versions behind it. Ordered by version,
/// never by LSN: compaction re-appends old commits at new LSNs, and a rebuilt
/// index must choose the same head as the live one.
fn refresh_head(tx: &Connection, name: &str) -> Result<()> {
    {
        let mut del = tx.prepare_cached("DELETE FROM names WHERE name = ?1")?;
        del.execute(params![name])?;
    }
    {
        let mut ins = tx.prepare_cached(&format!(
            "INSERT INTO names (name, object_id, version, size, sort_at)
             SELECT v.name, v.object_id, v.version, v.size, {SORT_AT} FROM object_versions v
             WHERE v.name = ?1 AND v.deleted_at IS NULL
             ORDER BY v.version DESC, v.lsn DESC LIMIT 1"
        ))?;
        ins.execute(params![name])?;
    }
    Ok(())
}

fn set_meta(tx: &Connection, key: &str, value: &str) -> Result<()> {
    let mut stmt = tx.prepare_cached(
        "INSERT INTO meta (key, value) VALUES (?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
    )?;
    stmt.execute(params![key, value])?;
    Ok(())
}

// ---- row decoding ----

fn read_version(row: &rusqlite::Row) -> rusqlite::Result<Result<ObjectVersion>> {
    let object_id: Vec<u8> = row.get(0)?;
    let version: i64 = row.get(1)?;
    let name: String = row.get(2)?;
    let size: i64 = row.get(3)?;
    let content_hash: Vec<u8> = row.get(4)?;
    let created_at: i64 = row.get(5)?;
    let lsn: i64 = row.get(6)?;
    let deleted_at: Option<i64> = row.get(7)?;
    let crypto_scheme: i64 = row.get(8).unwrap_or(0);

    Ok((|| {
        Ok(ObjectVersion {
            object_id: ObjectId(bytes16(&object_id)?),
            version: version as u64,
            name,
            size: size as u64,
            content_hash: Blake3::from_bytes(bytes32(&content_hash)?),
            created_at_unix_ms: created_at as u64,
            lsn: lsn as Lsn,
            deleted_at_unix_ms: deleted_at.map(|v| v as u64),
            crypto_scheme: crypto_scheme as u8,
        })
    })())
}

fn read_session(row: &rusqlite::Row) -> rusqlite::Result<Session> {
    Ok(Session {
        session_id: row.get(0)?,
        name: row.get(1)?,
        created_at_unix_ms: row.get::<_, i64>(2)? as u64,
        updated_at_unix_ms: row.get::<_, i64>(3)? as u64,
        bytes: row.get::<_, i64>(4)? as u64,
        crypto_scheme: row.get::<_, i64>(5)? as u8,
    })
}

/// SQLite stores signed 64-bit integers.
///
/// Saturate rather than wrap. A caller passing `u64::MAX` as "no cutoff" is a
/// reasonable idiom, and wrapping would turn it into -1, which matches nothing
/// and would quietly make a collection sweep do nothing at all.
fn i64_of(value: u64) -> i64 {
    value.min(i64::MAX as u64) as i64
}

fn bytes16(raw: &[u8]) -> Result<[u8; 16]> {
    raw.try_into().map_err(|_| Error::IndexCorrupt {
        detail: format!("expected a 16 byte id, found {} bytes", raw.len()),
    })
}

fn bytes32(raw: &[u8]) -> Result<[u8; 32]> {
    raw.try_into().map_err(|_| Error::IndexCorrupt {
        detail: format!("expected a 32 byte hash, found {} bytes", raw.len()),
    })
}

/// Summary telemetry statistics from index metadata.
#[derive(Debug, Clone, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
pub struct IndexStats {
    pub live_objects: u64,
    pub total_versions: u64,
    pub active_chunks: u64,
    pub tombstoned_chunks: u64,
    pub logical_bytes: u64,
    pub active_sessions: u64,
    pub security_events: u64,
}

/// A journal-backed audit event with its authoritative LSN.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct AuditEvent {
    pub lsn: Lsn,
    pub event: SecurityEvent,
}

/// Read-only snapshot connection to index.db.
///
/// In SQLite WAL mode, any number of readers can query concurrently alongside
/// the single writer without holding locks or blocking writers.
pub struct IndexReader {
    conn: Connection,
    path: PathBuf,
}

impl IndexReader {
    /// A version's body with packed locations, ready for a read plan.
    pub fn planned_body(&self, object_id: &ObjectId, version: u64) -> Result<Option<PlannedBody>> {
        planned_body_in(&self.conn, object_id, version)
    }

    /// The reader connection, for read-only helpers shared with the writer.
    pub(crate) fn connection(&self) -> &Connection {
        &self.conn
    }

    /// Upload sessions currently open. A single indexed count, for health
    /// checks that must stay cheap however large the catalog grows.
    pub fn active_session_count(&self) -> Result<u64> {
        let count: i64 =
            self.conn
                .query_row("SELECT COUNT(*) FROM upload_sessions", [], |row| row.get(0))?;
        Ok(count as u64)
    }

    /// Open a read-only reader connection to `index.db`.
    pub fn open(path: &Path) -> Result<Self> {
        let conn = Connection::open_with_flags(
            path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        #[cfg(target_pointer_width = "64")]
        const READER_MMAP_BYTES: &str = "134217728";
        #[cfg(not(target_pointer_width = "64"))]
        const READER_MMAP_BYTES: &str = "16777216";
        conn.execute_batch(&format!(
            "PRAGMA busy_timeout = 5000;
             PRAGMA query_only = ON;
             PRAGMA temp_store = MEMORY;
             PRAGMA mmap_size = {READER_MMAP_BYTES};
             PRAGMA cache_size = -8000;"
        ))?;
        Ok(IndexReader {
            conn,
            path: path.to_path_buf(),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn last_applied_lsn(&self) -> Result<Option<Lsn>> {
        let value: Option<i64> = self
            .conn
            .query_row(
                "SELECT CAST(value AS INTEGER) FROM meta WHERE key = 'last_applied_lsn'",
                [],
                |row| row.get(0),
            )
            .optional()?;
        Ok(value.map(|v| v as Lsn))
    }

    pub fn next_lsn(&self) -> Result<Lsn> {
        Ok(self.last_applied_lsn()?.map_or(0, |lsn| lsn + 1))
    }

    pub fn checkpoint_lsn(&self) -> Result<Option<Lsn>> {
        let value: Option<i64> = self
            .conn
            .query_row(
                "SELECT CAST(value AS INTEGER) FROM meta WHERE key = 'checkpoint_lsn'",
                [],
                |row| row.get(0),
            )
            .optional()?;
        Ok(value.map(|v| v as Lsn))
    }

    /// Return redacted security events after a journal LSN using keyset
    /// pagination. The caller is responsible for enforcing administrator scope.
    pub fn security_events_after(
        &self,
        after_lsn: Option<Lsn>,
        limit: usize,
    ) -> Result<Vec<AuditEvent>> {
        let mut stmt = self.conn.prepare(
            "SELECT lsn, event_id, actor_account_id, target_account_id,
                    target_token_id, action, result, created_at, correlation_id, detail
             FROM security_events
             WHERE (?1 IS NULL OR lsn > ?1)
             ORDER BY lsn ASC
             LIMIT ?2",
        )?;
        let rows = stmt.query_map(
            params![after_lsn.map(i64_of), i64_of(limit as u64)],
            |row| {
                Ok(AuditEvent {
                    lsn: row.get::<_, i64>(0)? as u64,
                    event: SecurityEvent {
                        event_id: row.get(1)?,
                        actor_account_id: row.get(2)?,
                        target_account_id: row.get(3)?,
                        target_token_id: row.get(4)?,
                        action: row.get(5)?,
                        result: row.get(6)?,
                        created_at_unix_ms: row.get::<_, i64>(7)? as u64,
                        correlation_id: row.get(8)?,
                        detail: row.get(9)?,
                    },
                })
            },
        )?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub fn head(&self, name: &str) -> Result<Option<ObjectVersion>> {
        self.conn
            .query_row(
                "SELECT v.object_id, v.version, v.name, v.size, v.content_hash,
                        v.created_at, v.lsn, v.deleted_at, v.crypto_scheme
                 FROM names n
                 JOIN object_versions v
                   ON v.object_id = n.object_id AND v.version = n.version
                 WHERE n.name = ?1",
                params![name],
                read_version,
            )
            .optional()?
            .transpose()
    }

    pub fn version(&self, object_id: &ObjectId, version: u64) -> Result<Option<ObjectVersion>> {
        self.conn
            .query_row(
                "SELECT object_id, version, name, size, content_hash,
                        created_at, lsn, deleted_at, crypto_scheme
                 FROM object_versions WHERE object_id = ?1 AND version = ?2",
                params![&object_id.0[..], i64_of(version)],
                read_version,
            )
            .optional()?
            .transpose()
    }

    pub fn versions_of(&self, name: &str) -> Result<Vec<ObjectVersion>> {
        let mut stmt = self.conn.prepare(
            "SELECT object_id, version, name, size, content_hash,
                    created_at, lsn, deleted_at, crypto_scheme
             FROM object_versions WHERE name = ?1 ORDER BY version DESC, lsn DESC",
        )?;
        let rows = stmt.query_map(params![name], read_version)?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
            .into_iter()
            .collect()
    }

    pub fn list_trash(
        &self,
        prefix: &str,
        after: Option<&str>,
        limit: usize,
    ) -> Result<Vec<ObjectVersion>> {
        let mut stmt = self.conn.prepare_cached(&format!(
            "SELECT object_id, version, name, size, content_hash, created_at, lsn, deleted_at, crypto_scheme
             FROM object_versions
             WHERE deleted_at IS NOT NULL
               AND {lower} AND name < ?1 || X'FF'
               AND NOT EXISTS (
                   SELECT 1 FROM object_versions newer
                   WHERE newer.name = object_versions.name
                     AND newer.deleted_at IS NOT NULL
                     AND newer.version > object_versions.version
               )
             ORDER BY name, version DESC LIMIT ?3",
            lower = cursor_lower("name", prefix, after)
        )
        )?;
        let rows = stmt.query_map(params![prefix, after, i64_of(limit as u64)], read_version)?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
            .into_iter()
            .collect()
    }

    pub fn trash_head(&self, name: &str) -> Result<Option<ObjectVersion>> {
        self.conn
            .query_row(
                "SELECT object_id, version, name, size, content_hash,
                        created_at, lsn, deleted_at, crypto_scheme
                 FROM object_versions
                 WHERE name = ?1 AND deleted_at IS NOT NULL
                 ORDER BY deleted_at DESC, version DESC LIMIT 1",
                params![name],
                read_version,
            )
            .optional()?
            .transpose()
    }

    pub fn list(&self, prefix: &str, after: Option<&str>, limit: usize) -> Result<Vec<String>> {
        let mut stmt = self.conn.prepare_cached(&format!(
            "SELECT name FROM names
             WHERE {lower} AND name < ?1 || X'FF'
             ORDER BY name LIMIT ?3",
            lower = cursor_lower("name", prefix, after)
        ))?;
        let rows = stmt.query_map(params![prefix, after, i64_of(limit as u64)], |row| {
            row.get(0)
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<String>>>()?)
    }

    pub fn list_details(
        &self,
        prefix: &str,
        after: Option<&str>,
        limit: usize,
    ) -> Result<Vec<ObjectVersion>> {
        let mut stmt = self.conn.prepare_cached(&format!(
            "SELECT v.object_id, v.version, v.name, v.size, v.content_hash,
                    v.created_at, v.lsn, v.deleted_at, v.crypto_scheme
             FROM names n
             JOIN object_versions v
               ON v.object_id = n.object_id AND v.version = n.version
             WHERE {lower} AND n.name < ?1 || X'FF'
             ORDER BY n.name LIMIT ?3",
            lower = cursor_lower("n.name", prefix, after)
        ))?;
        let rows = stmt.query_map(params![prefix, after, i64_of(limit as u64)], read_version)?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
            .into_iter()
            .collect()
    }

    /// A version of `name` that is not deleted: the head or an older one.
    pub fn live_version(&self, name: &str, version: u64) -> Result<Option<ObjectVersion>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT object_id, version, name, size, content_hash,
                    created_at, lsn, deleted_at, crypto_scheme
             FROM object_versions
             WHERE name = ?1 AND version = ?2 AND deleted_at IS NULL
             ORDER BY lsn DESC LIMIT 1",
        )?;
        stmt.query_row(params![name, i64_of(version)], read_version)
            .optional()?
            .transpose()
    }

    /// Overwritten versions of `name`, newest first, below `before` if given.
    pub fn old_versions(
        &self,
        name: &str,
        before: Option<u64>,
        limit: usize,
    ) -> Result<Vec<OldVersion>> {
        old_versions_in(
            &self.conn,
            "o.name = ?1 AND o.version < ?2 ORDER BY o.version DESC LIMIT ?3",
            params![name, before.map_or(i64::MAX, i64_of), i64_of(limit as u64)],
        )
    }

    /// See [`Index::old_version_usage`].
    pub fn old_version_usage(&self, prefix: &str) -> Result<u64> {
        old_version_usage_in(&self.conn, prefix)
    }

    pub fn logical_usage(&self, prefix: &str) -> Result<u64> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT COALESCE(SUM(size), 0)
             FROM names
             WHERE name >= ?1 AND name < ?1 || X'FF'",
        )?;
        let value: i64 = stmt.query_row(params![prefix], |row| row.get(0))?;
        if value < 0 {
            return Err(Error::IndexCorrupt {
                detail: "negative logical usage".to_string(),
            });
        }
        Ok(value as u64)
    }

    pub fn body(&self, object_id: &ObjectId, version: u64) -> Result<Option<Body>> {
        let inline: Option<Option<Vec<u8>>> = self
            .conn
            .query_row(
                "SELECT inline_body FROM object_versions WHERE object_id = ?1 AND version = ?2",
                params![&object_id.0[..], i64_of(version)],
                |row| row.get(0),
            )
            .optional()?;

        let Some(inline) = inline else {
            return Ok(None);
        };

        if let Some(bytes) = inline {
            return Ok(Some(Body::Inline(bytes)));
        }

        let chunks = self.chunks_of(object_id, version)?;
        Ok(Some(Body::Chunked(chunks)))
    }

    pub fn chunks_of(&self, object_id: &ObjectId, version: u64) -> Result<Vec<ChunkRef>> {
        let mut stmt = self.conn.prepare(
            "SELECT hash, len FROM version_chunks
             WHERE object_id = ?1 AND version = ?2
             ORDER BY seq ASC",
        )?;
        let rows = stmt.query_map(params![&object_id.0[..], i64_of(version)], |row| {
            let hash_bytes: Vec<u8> = row.get(0)?;
            let len: i64 = row.get(1)?;
            Ok((hash_bytes, len))
        })?;

        let mut out = Vec::new();
        for row in rows {
            let (hash_bytes, len) = row?;
            out.push(ChunkRef {
                hash: Blake3::from_bytes(bytes32(&hash_bytes)?),
                len: len as u32,
            });
        }
        Ok(out)
    }

    pub fn chunk_state(&self, hash: &Blake3) -> Result<Option<ChunkState>> {
        Ok(self
            .conn
            .query_row(
                "SELECT refcount, tombstoned_at FROM chunk_refs WHERE hash = ?1",
                params![&hash.as_bytes()[..]],
                |row| {
                    Ok(ChunkState {
                        refcount: row.get(0)?,
                        tombstoned_at_unix_ms: row.get::<_, Option<i64>>(1)?.map(|v| v as u64),
                    })
                },
            )
            .optional()?)
    }

    /// Return every chunk currently referenced by a live object.
    pub fn active_chunk_hashes(&self) -> Result<Vec<Blake3>> {
        let mut stmt = self
            .conn
            .prepare("SELECT hash FROM chunk_refs WHERE refcount > 0 ORDER BY hash")?;
        let rows = stmt.query_map([], |row| row.get::<_, Vec<u8>>(0))?;
        let mut hashes = Vec::new();
        for row in rows {
            hashes.push(Blake3::from_bytes(bytes32(&row?)?));
        }
        Ok(hashes)
    }

    pub fn idempotent_result(&self, token: &str) -> Result<Option<(ObjectId, u64)>> {
        self.conn
            .query_row(
                "SELECT object_id, version FROM idempotency WHERE key = ?1",
                params![token],
                |row| Ok((row.get::<_, Vec<u8>>(0)?, row.get::<_, i64>(1)?)),
            )
            .optional()?
            .map(|(id, version)| Ok((ObjectId(bytes16(&id)?), version as u64)))
            .transpose()
    }

    pub fn config(&self, key: &str) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row(
                "SELECT value FROM config WHERE key = ?1",
                params![key],
                |row| row.get(0),
            )
            .optional()?)
    }

    pub fn config_prefix(&self, prefix: &str) -> Result<Vec<(String, String)>> {
        let mut stmt = self.conn.prepare(
            "SELECT key, value FROM config
             WHERE key >= ?1 AND key < ?1 || X'FF'
             ORDER BY key",
        )?;
        let rows = stmt.query_map(params![prefix], |row| Ok((row.get(0)?, row.get(1)?)))?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub fn session(&self, session_id: &str) -> Result<Option<Session>> {
        self.conn
            .query_row(
                "SELECT session_id, name, created_at, updated_at, bytes, crypto_scheme
                 FROM upload_sessions WHERE session_id = ?1",
                params![session_id],
                read_session,
            )
            .optional()
            .map_err(Error::from)
    }

    pub fn session_chunks(&self, session_id: &str) -> Result<Vec<(u32, Blake3, u32)>> {
        let mut stmt = self.conn.prepare(
            "SELECT seq, hash, len FROM session_chunks
             WHERE session_id = ?1 ORDER BY seq",
        )?;
        let rows = stmt.query_map(params![session_id], |row| {
            let seq: u32 = row.get(0)?;
            let hash_bytes: Vec<u8> = row.get(1)?;
            let len: u32 = row.get(2)?;
            Ok((seq, hash_bytes, len))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (seq, hash_bytes, len) = row?;
            out.push((seq, Blake3::from_bytes(bytes32(&hash_bytes)?), len));
        }
        Ok(out)
    }

    pub fn integrity_check(&self, quick: bool) -> Result<String> {
        let pragma = if quick {
            "PRAGMA quick_check"
        } else {
            "PRAGMA integrity_check"
        };
        Ok(self.conn.query_row(pragma, [], |row| row.get(0))?)
    }

    pub fn pack_entry(&self, hash: &Blake3) -> Result<Option<PackEntry>> {
        pack_entry_in(&self.conn, hash)
    }

    pub fn list_pack_ids(&self) -> Result<Vec<String>> {
        list_pack_ids_in(&self.conn)
    }

    pub fn pack_entries_for_pack(&self, pack_id: &str) -> Result<Vec<(Blake3, u64, u32)>> {
        pack_entries_for_pack_in(&self.conn, pack_id)
    }

    pub fn stats(&self) -> Result<IndexStats> {
        let tx = self.conn.unchecked_transaction()?;
        let (live_objects, logical_bytes): (i64, i64) = tx.query_row(
            "SELECT COUNT(*), COALESCE(SUM(size), 0) FROM names",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        let total_versions: i64 =
            tx.query_row("SELECT COUNT(*) FROM object_versions", [], |row| row.get(0))?;
        let active_chunks: i64 = tx.query_row(
            "SELECT COUNT(*) FROM chunk_refs WHERE refcount > 0",
            [],
            |row| row.get(0),
        )?;
        let tombstoned_chunks: i64 = tx.query_row(
            "SELECT COUNT(*) FROM chunk_refs WHERE tombstoned_at IS NOT NULL AND refcount <= 0",
            [],
            |row| row.get(0),
        )?;
        let active_sessions: i64 =
            tx.query_row("SELECT COUNT(*) FROM upload_sessions", [], |row| row.get(0))?;
        let security_events: i64 =
            tx.query_row("SELECT COUNT(*) FROM security_events", [], |row| row.get(0))?;
        tx.commit()?;

        Ok(IndexStats {
            live_objects: live_objects as u64,
            total_versions: total_versions as u64,
            active_chunks: active_chunks as u64,
            tombstoned_chunks: tombstoned_chunks as u64,
            logical_bytes: logical_bytes as u64,
            active_sessions: active_sessions as u64,
            security_events: security_events as u64,
        })
    }

    /// Load derived embedding vectors for the given content hashes.
    pub fn embeddings_for_hashes(
        &self,
        hashes: &[Blake3],
        model: &str,
        dim: u32,
    ) -> Result<HashMap<Blake3, Vec<f32>>> {
        let mut out = HashMap::new();
        if hashes.is_empty() {
            return Ok(out);
        }
        let expected_bytes = (dim as usize).saturating_mul(4);
        for chunk in hashes.chunks(200) {
            let placeholders = std::iter::repeat_n("?", chunk.len())
                .collect::<Vec<_>>()
                .join(",");
            let sql = format!(
                "SELECT content_hash, vec FROM object_embeddings
                 WHERE model = ?1 AND dim = ?2 AND content_hash IN ({placeholders})"
            );
            let mut stmt = self.conn.prepare(&sql)?;
            let mut bound: Vec<rusqlite::types::Value> = Vec::with_capacity(chunk.len() + 2);
            bound.push(rusqlite::types::Value::Text(model.to_string()));
            bound.push(rusqlite::types::Value::Integer(i64::from(dim)));
            for hash in chunk {
                bound.push(rusqlite::types::Value::Blob(hash.as_bytes().to_vec()));
            }
            let rows = stmt.query_map(rusqlite::params_from_iter(bound), |row| {
                let hash_bytes: Vec<u8> = row.get(0)?;
                let vec_bytes: Vec<u8> = row.get(1)?;
                Ok((hash_bytes, vec_bytes))
            })?;
            for row in rows {
                let (hash_bytes, vec_bytes) = row?;
                if vec_bytes.len() != expected_bytes {
                    continue;
                }
                let hash = Blake3::from_bytes(bytes32(&hash_bytes)?);
                let mut vec = Vec::with_capacity(dim as usize);
                for &bytes in vec_bytes.as_chunks::<4>().0 {
                    vec.push(f32::from_le_bytes(bytes));
                }
                out.insert(hash, vec);
            }
        }
        Ok(out)
    }

    /// Load derived zero-shot tags (ordered by descending score) for the given content hashes.
    /// Visit every vector of `model` with `dim` dimensions, whoever owns the
    /// content. Reading them in stored order is several times faster than
    /// looking each one up, so this is how a large library is searched.
    pub fn for_each_embedding(
        &self,
        model: &str,
        dim: u32,
        mut visit: impl FnMut(Blake3, &[f32]),
    ) -> Result<()> {
        let blob_error = rusqlite::Error::from;
        let mut stmt = self.conn.prepare_cached(
            "SELECT content_hash, vec FROM object_embeddings WHERE model = ?1 AND dim = ?2",
        )?;
        let mut rows = stmt.query(params![model, i64::from(dim)])?;
        let mut vec = Vec::with_capacity(dim as usize);
        while let Some(row) = rows.next()? {
            let bytes = row.get_ref(1)?.as_blob().map_err(blob_error)?;
            // An empty vector marks content that has nothing to embed.
            if bytes.len() != dim as usize * 4 {
                continue;
            }
            let hash = bytes32(row.get_ref(0)?.as_blob().map_err(blob_error)?)?;
            vec.clear();
            vec.extend(
                bytes
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .map(|b| f32::from_le_bytes(*b)),
            );
            visit(Blake3::from_bytes(hash), &vec);
        }
        Ok(())
    }

    /// Every content that `model` gave this smart tag, whoever owns it.
    pub fn hashes_with_tag(&self, model: &str, tag: &str) -> Result<HashSet<Blake3>> {
        let mut stmt = self
            .conn
            .prepare_cached("SELECT content_hash FROM object_tags WHERE model = ?1 AND tag = ?2")?;
        let rows = stmt.query_map(params![model, tag], |row| row.get::<_, Vec<u8>>(0))?;
        let mut out = HashSet::new();
        for row in rows {
            out.insert(Blake3::from_bytes(bytes32(&row?)?));
        }
        Ok(out)
    }

    pub fn tags_for_hashes(
        &self,
        hashes: &[Blake3],
        model: &str,
    ) -> Result<HashMap<Blake3, Vec<String>>> {
        let mut out: HashMap<Blake3, Vec<String>> = HashMap::new();
        if hashes.is_empty() {
            return Ok(out);
        }
        for chunk in hashes.chunks(200) {
            let placeholders = std::iter::repeat_n("?", chunk.len())
                .collect::<Vec<_>>()
                .join(",");
            let sql = format!(
                "SELECT content_hash, tag FROM object_tags
                 WHERE model = ?1 AND content_hash IN ({placeholders})
                 ORDER BY score DESC"
            );
            let mut stmt = self.conn.prepare(&sql)?;
            let mut bound: Vec<rusqlite::types::Value> = Vec::with_capacity(chunk.len() + 1);
            bound.push(rusqlite::types::Value::Text(model.to_string()));
            for hash in chunk {
                bound.push(rusqlite::types::Value::Blob(hash.as_bytes().to_vec()));
            }
            let rows = stmt.query_map(rusqlite::params_from_iter(bound), |row| {
                let hash_bytes: Vec<u8> = row.get(0)?;
                let tag: String = row.get(1)?;
                Ok((hash_bytes, tag))
            })?;
            for row in rows {
                let (hash_bytes, tag) = row?;
                let hash = Blake3::from_bytes(bytes32(&hash_bytes)?);
                out.entry(hash).or_default().push(tag);
            }
        }
        Ok(out)
    }

    /// Return up to `limit` live objects whose `content_hash` does not yet have
    /// an embedding row for `(model, dim)`.
    pub fn unindexed_live_objects(
        &self,
        model: &str,
        dim: u32,
        limit: usize,
    ) -> Result<Vec<ObjectVersion>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT v.object_id, v.version, v.name, v.size, v.content_hash,
                    v.created_at, v.lsn, v.deleted_at, v.crypto_scheme
             FROM names n
             JOIN object_versions v ON v.object_id = n.object_id AND v.version = n.version
             LEFT JOIN object_embeddings e
               ON e.content_hash = v.content_hash AND e.model = ?1 AND e.dim = ?2
             WHERE e.content_hash IS NULL
             GROUP BY v.content_hash
             ORDER BY v.created_at DESC
             LIMIT ?3",
        )?;
        let rows = stmt.query_map(
            params![model, i64::from(dim), limit.min(i64::MAX as usize) as i64],
            read_version,
        )?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row??);
        }
        Ok(out)
    }

    /// Up to `limit` distinct live photos not yet scanned for faces by `model`,
    /// newest first.
    pub fn unscanned_live_photos(&self, model: &str, limit: usize) -> Result<Vec<ObjectVersion>> {
        let mut stmt = self.conn.prepare_cached(&format!(
            "SELECT v.object_id, v.version, v.name, v.size, v.content_hash,
                    v.created_at, v.lsn, v.deleted_at, v.crypto_scheme
             {LIVE_PHOTOS}
               AND NOT EXISTS (SELECT 1 FROM face_scans s
                               WHERE s.content_hash = v.content_hash AND s.model = ?1)
             GROUP BY v.content_hash
             ORDER BY MAX(v.created_at) DESC
             LIMIT ?2"
        ))?;
        let rows = stmt.query_map(params![model, i64_of(limit as u64)], read_version)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row??);
        }
        Ok(out)
    }

    /// Up to `limit` photos committed at `from_lsn` or later whose date has not
    /// been read yet, in journal order. Copies and superseded versions are
    /// listed too.
    ///
    /// The cost follows what was committed since `from_lsn` and not the size of
    /// the library, because this is asked after every upload.
    pub fn undated_photos(&self, from_lsn: Lsn, limit: usize) -> Result<Vec<ObjectVersion>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT v.object_id, v.version, v.name, v.size, v.content_hash,
                    v.created_at, v.lsn, v.deleted_at, v.crypto_scheme
             FROM object_versions v INDEXED BY idx_versions_lsn
             WHERE v.lsn >= ?1 AND v.deleted_at IS NULL
               AND (v.name LIKE '%.jpg' OR v.name LIKE '%.jpeg'
                    OR v.name LIKE '%.png' OR v.name LIKE '%.webp')
               AND NOT EXISTS (SELECT 1 FROM photo_dates d
                               WHERE d.content_hash = v.content_hash)
             ORDER BY v.lsn
             LIMIT ?2",
        )?;
        let rows = stmt.query_map(
            params![i64_of(from_lsn), i64_of(limit as u64)],
            read_version,
        )?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row??);
        }
        Ok(out)
    }

    /// When each of `hashes` was taken. A photo without a date maps to `None`;
    /// one that has not been read yet is missing.
    pub fn photo_dates(&self, hashes: &[Blake3]) -> Result<HashMap<Blake3, Option<String>>> {
        let mut stmt = self
            .conn
            .prepare_cached("SELECT captured_at FROM photo_dates WHERE content_hash = ?1")?;
        let mut out = HashMap::with_capacity(hashes.len());
        for hash in hashes {
            let found = stmt
                .query_row(params![&hash.as_bytes()[..]], |row| row.get(0))
                .optional()?;
            if let Some(captured_at) = found {
                out.insert(*hash, captured_at);
            }
        }
        Ok(out)
    }

    /// Whether any version of any object, in Trash too, has this content.
    pub fn is_content_known(&self, content_hash: &Blake3) -> Result<bool> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT EXISTS (SELECT 1 FROM object_versions WHERE content_hash = ?1)",
        )?;
        Ok(stmt.query_row([&content_hash.as_bytes()[..]], |row| row.get(0))?)
    }

    /// Photos to give to [`Index::prune_photo_dates`]. This visits every date,
    /// so it is done here, where it holds up no writes.
    pub fn dead_photo_dates(&self) -> Result<Vec<Blake3>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT d.content_hash FROM photo_dates d
             WHERE NOT EXISTS (SELECT 1 FROM object_versions v
                               WHERE v.content_hash = d.content_hash)",
        )?;
        let rows = stmt.query_map([], |row| row.get::<_, Vec<u8>>(0))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(Blake3::from_bytes(bytes32(&row?)?));
        }
        Ok(out)
    }

    /// Face data to give to [`Index::prune_faces`] and
    /// [`Index::prune_face_matches`]. This visits all face data, so it is done
    /// here, where it holds up no writes.
    pub fn dead_faces(&self) -> Result<DeadFaces> {
        let mut stmt = self.conn.prepare_cached(&format!(
            "SELECT DISTINCT f.content_hash FROM face_scans f
             WHERE NOT EXISTS (SELECT 1 {LIVE_PHOTOS} AND {NAMED_AS} = f.content_hash)"
        ))?;
        let rows = stmt.query_map([], |row| row.get::<_, Vec<u8>>(0))?;
        let mut dead = DeadFaces::default();
        for row in rows {
            dead.photos.push(Blake3::from_bytes(bytes32(&row?)?));
        }

        let gone = format!(
            "NOT EXISTS (SELECT 1 {LIVE_PHOTOS} AND {NAMED_AS} = m.content_hash
                           AND n.name >= m.owner AND n.name < m.owner || X'FF')"
        );
        let mut stmt = self.conn.prepare_cached(&format!(
            "SELECT m.owner, m.content_hash FROM face_matched_photos m WHERE {gone}
             UNION
             SELECT m.owner, m.content_hash FROM face_matches m WHERE {gone}"
        ))?;
        let rows = stmt.query_map([], |row| Ok((row.get(0)?, row.get::<_, Vec<u8>>(1)?)))?;
        for row in rows {
            let (owner, hash) = row?;
            dead.matches
                .push((owner, Blake3::from_bytes(bytes32(&hash)?)));
        }
        Ok(dead)
    }

    /// Faces recorded for one photo, or `None` if `model` has not scanned it.
    pub fn faces_for_hash(&self, content_hash: Blake3, model: &str) -> Result<Option<Vec<Face>>> {
        let hash = &content_hash.as_bytes()[..];
        let scanned: bool = self.conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM face_scans WHERE content_hash = ?1 AND model = ?2)",
            params![hash, model],
            |row| row.get(0),
        )?;
        if !scanned {
            return Ok(None);
        }
        let mut stmt = self.conn.prepare_cached(
            "SELECT x, y, w, h, score, vec FROM faces
             WHERE content_hash = ?1 AND model = ?2 ORDER BY seq",
        )?;
        let rows = stmt.query_map(params![hash, model], |row| {
            let vec: Vec<u8> = row.get(5)?;
            Ok(Face {
                rect: [row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?],
                score: row.get(4)?,
                vec: vector_from_blob(&vec),
            })
        })?;
        Ok(Some(rows.collect::<std::result::Result<_, _>>()?))
    }

    /// One account's live photos that `model` has scanned but that have not
    /// been compared with the people it has named.
    pub fn unmatched_photos(&self, owner: &str, model: &str) -> Result<Vec<Blake3>> {
        let mut stmt = self.conn.prepare_cached(&format!(
            "SELECT DISTINCT v.content_hash {LIVE_PHOTOS} AND {OWNED_NAMES}
               AND EXISTS (SELECT 1 FROM face_scans s
                           WHERE s.content_hash = v.content_hash AND s.model = ?2)
               AND NOT EXISTS (SELECT 1 FROM face_matched_photos p
                               WHERE p.owner = ?1 AND p.model = ?2
                                 AND p.content_hash = v.content_hash)"
        ))?;
        let rows = stmt.query_map(params![owner, model], |row| row.get::<_, Vec<u8>>(0))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(Blake3::from_bytes(bytes32(&row?)?));
        }
        Ok(out)
    }

    /// Visit every face in the photos [`Index::put_photo_matches`] has marked
    /// for this account, without holding them all in memory.
    pub fn for_each_matched_face(
        &self,
        owner: &str,
        model: &str,
        mut visit: impl FnMut(Blake3, u32, &[f32]),
    ) -> Result<()> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT f.content_hash, f.seq, f.vec FROM face_matched_photos p
             JOIN faces f ON f.content_hash = p.content_hash AND f.model = p.model
             WHERE p.owner = ?1 AND p.model = ?2",
        )?;
        let mut rows = stmt.query(params![owner, model])?;
        while let Some(row) = rows.next()? {
            let hash = Blake3::from_bytes(bytes32(&row.get::<_, Vec<u8>>(0)?)?);
            let vec = vector_from_blob(&row.get::<_, Vec<u8>>(2)?);
            visit(hash, row.get(1)?, &vec);
        }
        Ok(())
    }

    /// The fingerprints last given to [`Index::put_person_matches`].
    pub fn matched_people(&self, owner: &str, model: &str) -> Result<Vec<(String, Blake3)>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT person, fingerprint FROM face_people WHERE owner = ?1 AND model = ?2",
        )?;
        let rows = stmt.query_map(params![owner, model], |row| {
            Ok((row.get(0)?, row.get::<_, Vec<u8>>(1)?))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (person, fingerprint) = row?;
            out.push((person, Blake3::from_bytes(bytes32(&fingerprint)?)));
        }
        Ok(out)
    }

    /// Every match currently recorded for one person.
    pub fn person_matches(&self, owner: &str, model: &str, person: &str) -> Result<Vec<FaceMatch>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT content_hash, seq, score FROM face_matches
             WHERE owner = ?1 AND model = ?2 AND person = ?3",
        )?;
        let rows = stmt.query_map(params![owner, model, person], |row| {
            Ok((row.get::<_, Vec<u8>>(0)?, row.get(1)?, row.get(2)?))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (hash, seq, score) = row?;
            out.push(FaceMatch {
                content_hash: Blake3::from_bytes(bytes32(&hash)?),
                seq,
                score,
            });
        }
        Ok(out)
    }

    /// `(face seq, person, score)` for one photo, best match first.
    pub fn photo_matches(
        &self,
        owner: &str,
        model: &str,
        content_hash: Blake3,
    ) -> Result<Vec<(u32, String, f32)>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT seq, person, score FROM face_matches
             WHERE content_hash = ?1 AND model = ?2 AND owner = ?3
             ORDER BY score DESC, person",
        )?;
        let rows = stmt.query_map(params![&content_hash.as_bytes()[..], model, owner], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// One entry per person with at least one live photo in the account.
    pub fn people_photos(&self, owner: &str, model: &str) -> Result<Vec<PersonPhotos>> {
        // SQLite takes the other columns from the row that has the MAX().
        let mut stmt = self.conn.prepare_cached(&format!(
            "WITH live(hash, name) AS MATERIALIZED (
                 SELECT v.content_hash, MIN(n.name) {LIVE_PHOTOS} AND {OWNED_NAMES}
                 GROUP BY v.content_hash)
             SELECT m.person, COUNT(DISTINCT m.content_hash), live.name, f.x, f.y, f.w, f.h,
                    MAX((m.score > 1.0) * 2.0 + f.w * f.h)
             FROM face_matches m
             JOIN live ON live.hash = m.content_hash
             JOIN faces f ON f.content_hash = m.content_hash AND f.model = m.model
                         AND f.seq = m.seq
             WHERE m.owner = ?1 AND m.model = ?2 AND {BEST_MATCH}
             GROUP BY m.person"
        ))?;
        let rows = stmt.query_map(params![owner, model], |row| {
            Ok(PersonPhotos {
                person: row.get(0)?,
                count: row.get::<_, i64>(1)?.max(0) as u64,
                cover: row.get(2)?,
                cover_rect: [row.get(3)?, row.get(4)?, row.get(5)?, row.get(6)?],
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// One page of the live objects under `prefix`, in either order.
    ///
    /// Newest first costs the same however many objects there are, as long as
    /// `prefix` is within an account folder. Otherwise it looks at every name.
    pub fn list_page(
        &self,
        prefix: &str,
        cursor: &ListCursor,
        limit: usize,
    ) -> Result<Vec<Listed>> {
        let (page, order) = cursor.sql(prefix);
        let one_owner = prefix
            .strip_prefix("users/")
            .is_some_and(|rest| rest.contains('/'));
        let (index, owner) = match cursor {
            ListCursor::Newest(_) if one_owner => (
                "INDEXED BY idx_names_newest",
                format!("{} = {} AND", owner_sql("n.name"), owner_sql("?1")),
            ),
            _ => ("", String::new()),
        };
        // The names first, so that only one page of versions is looked up.
        let mut stmt = self.conn.prepare_cached(&format!(
            "SELECT v.object_id, v.version, v.name, v.size, v.content_hash,
                    v.created_at, v.lsn, v.deleted_at, v.crypto_scheme, n.sort_at
             FROM (SELECT n.name, n.object_id, n.version, n.sort_at FROM names n {index}
                   WHERE {owner} {page} ORDER BY {order} LIMIT ?4) n
             CROSS JOIN object_versions v
                     ON v.object_id = n.object_id AND v.version = n.version
             ORDER BY {order}"
        ))?;
        let rows = stmt.query_map(
            params![
                prefix,
                cursor.name(),
                cursor.sort_at(),
                i64_of(limit as u64)
            ],
            read_listed,
        )?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
            .into_iter()
            .collect()
    }

    /// Like [`IndexReader::list_page`], with only the photos `person` is in.
    /// `prefix` must lie within `owner`.
    pub fn list_person_page(
        &self,
        (owner, model, person): (&str, &str, &str),
        prefix: &str,
        cursor: &ListCursor,
        limit: usize,
    ) -> Result<Vec<Listed>> {
        let (page, order) = cursor.sql(prefix);
        // Starting from the person's photos keeps the cost independent of the
        // size of the library.
        let mut stmt = self.conn.prepare_cached(&format!(
            "WITH photos(hash) AS MATERIALIZED (
                 SELECT DISTINCT m.content_hash FROM face_matches m
                 WHERE m.owner = ?5 AND m.model = ?6 AND m.person = ?7 AND {BEST_MATCH})
             SELECT v.object_id, v.version, v.name, v.size, v.content_hash,
                    v.created_at, v.lsn, v.deleted_at, v.crypto_scheme, n.sort_at
             FROM photos
             CROSS JOIN object_versions v INDEXED BY idx_versions_content
                     ON v.content_hash = photos.hash
             CROSS JOIN names n
                     ON n.name = v.name AND n.object_id = v.object_id AND n.version = v.version
             WHERE {page}
             ORDER BY {order} LIMIT ?4"
        ))?;
        let rows = stmt.query_map(
            params![
                prefix,
                cursor.name(),
                cursor.sort_at(),
                i64_of(limit as u64),
                owner,
                model,
                person
            ],
            read_listed,
        )?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
            .into_iter()
            .collect()
    }

    /// Node-wide face indexing progress for `model`.
    pub fn face_stats(&self, model: &str) -> Result<FaceStats> {
        let live = format!("SELECT DISTINCT v.content_hash {LIVE_PHOTOS}");
        let (photos, scanned, faces): (i64, i64, i64) = self.conn.query_row(
            &format!(
                "WITH live(hash) AS MATERIALIZED ({live})
                 SELECT (SELECT COUNT(*) FROM live),
                        (SELECT COUNT(*) FROM live JOIN face_scans s
                           ON s.content_hash = live.hash AND s.model = ?1),
                        (SELECT COUNT(*) FROM live JOIN faces f
                           ON f.content_hash = live.hash AND f.model = ?1)"
            ),
            params![model],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?;
        Ok(FaceStats {
            scanned: scanned as u64,
            photos: photos as u64,
            faces: faces as u64,
        })
    }

    /// Return `(indexed_live_distinct, total_live_distinct, available_tags)` for
    /// live objects whose name starts with `prefix`, under `(model, dim)`.
    pub fn embedding_stats(
        &self,
        prefix: &str,
        model: &str,
        dim: u32,
    ) -> Result<(u64, u64, Vec<String>)> {
        let total_live: i64 = self.conn.query_row(
            &format!(
                "SELECT COUNT(DISTINCT v.content_hash)
                 FROM names n
                 JOIN object_versions v ON v.object_id = n.object_id AND v.version = n.version
                 WHERE {OWNED_NAMES}"
            ),
            params![prefix],
            |row| row.get(0),
        )?;
        let indexed_live: i64 = self.conn.query_row(
            &format!(
                "SELECT COUNT(DISTINCT v.content_hash)
                 FROM names n
                 JOIN object_versions v ON v.object_id = n.object_id AND v.version = n.version
                 JOIN object_embeddings e
                   ON e.content_hash = v.content_hash AND e.model = ?2 AND e.dim = ?3
                 WHERE {OWNED_NAMES}"
            ),
            params![prefix, model, i64::from(dim)],
            |row| row.get(0),
        )?;
        // CROSS JOIN makes SQLite start from the names. Left to choose, it
        // reads every name again for each tag.
        let mut stmt = self.conn.prepare_cached(&format!(
            "SELECT DISTINCT t.tag
             FROM names n
             CROSS JOIN object_versions v ON v.object_id = n.object_id AND v.version = n.version
             CROSS JOIN object_tags t ON t.content_hash = v.content_hash AND t.model = ?2
             WHERE {OWNED_NAMES}
             ORDER BY t.tag ASC"
        ))?;
        let rows = stmt.query_map(params![prefix, model], |row| row.get::<_, String>(0))?;
        let mut tags = Vec::new();
        for row in rows {
            tags.push(row?);
        }
        Ok((indexed_live as u64, total_live as u64, tags))
    }
}
