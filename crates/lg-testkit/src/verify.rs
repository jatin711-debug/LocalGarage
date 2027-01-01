//! The invariant checker.
//!
//! Two assertions, and everything else in this crate exists to make them
//! meaningful:
//!
//! 1. **No acknowledged object is ever missing, partial, or corrupt.** Every
//!    completed operation in the oracle must be reflected in the store, byte for
//!    byte.
//! 2. **No unacknowledged object ever appears half-formed.** Every object the
//!    store does hold must read back in full and hash to the content hash it
//!    recorded for itself, whether or not anybody was told about it.
//!
//! The second is the one that catches the subtle failures. An engine that loses
//! an unacknowledged write is behaving correctly; an engine that surfaces one
//! with three of its four chunks is not.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use lg_core::index::ListCursor;
use lg_core::{Blake3, Result};

use crate::oracle::{AckLog, Op};
use crate::workload;

#[derive(Debug, Clone, Default)]
pub struct Verdict {
    pub attempts: usize,
    pub completed: usize,
    /// Names held to an exact expected state.
    pub enforced: usize,
    pub objects_in_store: usize,
    /// Recovered logical usage, including accounts whose last file was deleted.
    pub account_usage: BTreeMap<String, u64>,
    /// Overwritten versions that can still be read: name, version, and when
    /// each was replaced.
    pub old_versions: BTreeSet<(String, u64, u64)>,
    /// Names of the operations in flight when the process died. Their
    /// outcome is unknowable, so they are exempt from enforcement, though what
    /// the store holds for them must still be whole. A sequential workload
    /// leaves at most one; a group commit leaves every operation of the group.
    pub indeterminate: Vec<String>,
    pub violations: Vec<String>,
}

impl Verdict {
    pub fn is_clean(&self) -> bool {
        self.violations.is_empty()
    }

    /// True when the run actually died mid-operation, rather than finishing.
    pub fn crashed_mid_operation(&self) -> bool {
        !self.indeterminate.is_empty()
    }
}

#[derive(Debug, Clone)]
enum Expected {
    Present { size: u64, hash: Blake3 },
    Absent,
}

/// Open the data directory and hold it to the oracle.
///
/// Opening is itself part of the test: recovery runs here, and a store that
/// cannot be opened has already failed.
pub fn verify(root: &Path, ack_path: &Path) -> Result<Verdict> {
    let attempts = AckLog::read(ack_path).map_err(|e| lg_core::Error::io(ack_path, e))?;
    let mut verdict = Verdict {
        attempts: attempts.len(),
        completed: attempts.iter().filter(|a| a.completed).count(),
        ..Verdict::default()
    };

    // Only a trailing run of operations can be in flight: one for a
    // sequential workload, a whole group for a group commit. Their names are
    // exempt: both outcomes are legitimate. An unfinished operation followed
    // by a finished one means the workload carried on past a failure.
    let in_flight = attempts
        .iter()
        .rev()
        .take_while(|a| !a.completed && !a.abandoned)
        .count();
    let settled = attempts.len() - in_flight;
    for attempt in &attempts[settled..] {
        verdict.indeterminate.push(attempt.op.name().to_string());
    }
    if attempts[..settled]
        .iter()
        .any(|a| !a.completed && !a.abandoned)
    {
        verdict
            .violations
            .push("an operation never completed, yet later ones were attempted".to_string());
    }

    let mut expected: BTreeMap<String, Expected> = BTreeMap::new();
    for attempt in &attempts {
        match &attempt.op {
            op if attempt.abandoned => {
                expected.remove(op.name());
            }
            _ if !attempt.completed => {}
            Op::Put { name, size, hash } => {
                expected.insert(
                    name.clone(),
                    Expected::Present {
                        size: *size,
                        hash: *hash,
                    },
                );
            }
            Op::Delete { name } => {
                expected.insert(name.clone(), Expected::Absent);
            }
        }
    }
    for name in &verdict.indeterminate {
        expected.remove(name);
    }
    verdict.enforced = expected.len();

    let engine = workload::open(root)?;
    let owner = |name: &str| {
        name.strip_prefix("users/")?
            .split_once('/')
            .map(|(id, _)| id.to_owned())
    };
    let mut bytes_by_owner: BTreeMap<String, u64> = attempts
        .iter()
        .filter_map(|attempt| owner(attempt.op.name()))
        .map(|id| (id, 0))
        .collect();

    // 1. Everything acknowledged is exactly where it was left.
    for (name, want) in &expected {
        let mut got = Vec::new();
        let read = engine.get(name, &mut got);

        match (want, read) {
            (Expected::Present { size, hash }, Ok(Some(_))) => {
                if got.len() as u64 != *size {
                    verdict.violations.push(format!(
                        "{name}: acknowledged {size} bytes, read back {}",
                        got.len()
                    ));
                } else if Blake3::of(&got) != *hash {
                    verdict.violations.push(format!(
                        "{name}: content differs from what was acknowledged"
                    ));
                }
            }
            (Expected::Present { .. }, Ok(None)) => {
                verdict
                    .violations
                    .push(format!("{name}: acknowledged, but missing after recovery"));
            }
            (Expected::Present { .. }, Err(e)) => {
                verdict
                    .violations
                    .push(format!("{name}: acknowledged, but unreadable: {e}"));
            }
            (Expected::Absent, Ok(None)) => {}
            (Expected::Absent, Ok(Some(_))) => {
                verdict.violations.push(format!(
                    "{name}: acknowledged as deleted, but still present"
                ));
            }
            (Expected::Absent, Err(e)) => {
                verdict.violations.push(format!(
                    "{name}: acknowledged as deleted, but errors on read: {e}"
                ));
            }
        }
    }

    // 2. Everything the store holds is whole, acknowledged or not.
    let mut cursor: Option<String> = None;
    loop {
        let page = engine.list("", cursor.as_deref(), 256)?;
        if page.is_empty() {
            break;
        }
        for name in &page {
            verdict.objects_in_store += 1;

            let Some(head) = engine.head(name)? else {
                verdict
                    .violations
                    .push(format!("{name}: listed but has no head"));
                continue;
            };

            let mut got = Vec::new();
            match engine.get(name, &mut got) {
                Ok(Some(_)) => {
                    if let Some(id) = owner(name) {
                        *bytes_by_owner.entry(id).or_default() += got.len() as u64;
                    }
                    if got.len() as u64 != head.size {
                        verdict.violations.push(format!(
                            "{name}: manifest says {} bytes, read back {}",
                            head.size,
                            got.len()
                        ));
                    }
                    if Blake3::of(&got) != head.content_hash {
                        verdict.violations.push(format!(
                            "{name}: bytes do not match the content hash it recorded"
                        ));
                    }
                }
                Ok(None) => verdict
                    .violations
                    .push(format!("{name}: has a head but no body")),
                Err(e) => verdict
                    .violations
                    .push(format!("{name}: present but unreadable: {e}")),
            }
            check_old_versions(&engine.reader(), name, &mut verdict)?;
        }
        cursor = page.last().cloned();
    }

    for (id, expected) in bytes_by_owner {
        let actual = engine.index().logical_usage(&format!("users/{id}/"))?;
        if actual != expected {
            verdict.violations.push(format!(
                "{id}: quota counts {actual} bytes, live objects contain {expected}"
            ));
        }
        verdict.account_usage.insert(id, actual);
    }

    // 3. The newest-first listing holds the same objects, in the right order.
    let mut prefixes = vec![String::new()];
    prefixes.extend(
        verdict
            .account_usage
            .keys()
            .map(|id| format!("users/{id}/")),
    );
    for prefix in prefixes {
        check_newest_first(&engine.reader(), &prefix, &mut verdict)?;
    }

    // 4. Nothing on disk is quietly damaged.
    let scrub = engine.scrub()?;
    for hash in &scrub.corrupt {
        verdict
            .violations
            .push(format!("blob {hash} does not match its own name"));
    }
    for hash in &scrub.packed_corrupt {
        verdict
            .violations
            .push(format!("packed blob {hash} failed integrity verification"));
    }
    for (object_id, version) in &scrub.inline_corrupt {
        verdict.violations.push(format!(
            "inline body {object_id:?} v{version} failed integrity verification"
        ));
    }
    for hash in &scrub.missing {
        verdict
            .violations
            .push(format!("referenced chunk {hash} is missing on disk"));
    }

    Ok(verdict)
}

/// What a file used to contain is held to the same standard as what it
/// contains now: readable in full, and exactly what was written.
fn check_old_versions(
    reader: &lg_core::EngineReader,
    name: &str,
    verdict: &mut Verdict,
) -> Result<()> {
    for old in reader.old_versions(name, None, usize::MAX)? {
        let version = old.version.version;
        verdict
            .old_versions
            .insert((name.to_string(), version, old.superseded_at_unix_ms));
        let mut got = Vec::new();
        let read = match reader.read_plan_of(name, version)? {
            Some(plan) => reader.blob_reader().stream(&plan, &mut got).map(drop),
            None => {
                verdict
                    .violations
                    .push(format!("{name} v{version}: listed but not there"));
                continue;
            }
        };
        if let Err(e) = read {
            verdict
                .violations
                .push(format!("{name} v{version}: unreadable: {e}"));
        } else if Blake3::of(&got) != old.version.content_hash {
            verdict
                .violations
                .push(format!("{name} v{version}: not what was written"));
        }
    }
    Ok(())
}

fn check_newest_first(
    reader: &lg_core::EngineReader,
    prefix: &str,
    verdict: &mut Verdict,
) -> Result<()> {
    let live = reader.list_details(prefix, None, usize::MAX)?;
    let hashes: Vec<_> = live.iter().map(|object| object.content_hash).collect();
    let dates = reader.photo_dates(&hashes)?;
    let known: BTreeMap<String, i64> = (0..20).map(workload::photo_date).collect();
    let mut expected: Vec<(i64, String)> = live
        .into_iter()
        .map(|object| {
            let taken = dates.get(&object.content_hash).cloned().flatten();
            let sort_at = taken.map_or(object.created_at_unix_ms as i64, |date| known[&date]);
            (sort_at, object.name)
        })
        .collect();
    expected.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));

    let mut listed = Vec::new();
    let mut cursor = ListCursor::Newest(None);
    loop {
        let page = reader.list_page(prefix, &cursor, 7)?;
        let Some(last) = page.last() else { break };
        cursor = cursor.after(last);
        listed.extend(
            page.into_iter()
                .map(|item| (item.sort_at, item.version.name)),
        );
        if listed.len() > expected.len() {
            break;
        }
    }
    if listed != expected {
        verdict.violations.push(format!(
            "{prefix:?}: newest first is {listed:?}, but should be {expected:?}"
        ));
    }
    Ok(())
}

/// Verify, then prove the store is still usable rather than merely readable.
pub fn verify_and_reuse(root: &Path, ack_path: &Path) -> Result<Verdict> {
    let verdict = verify(root, ack_path)?;
    if !verdict.is_clean() {
        return Ok(verdict);
    }

    let mut engine = workload::open(root)?;
    let data = workload::content(9_999);
    let probe = "after-recovery/probe";
    engine.put(probe, &data[..])?;

    let mut got = Vec::new();
    engine.get(probe, &mut got)?;

    let mut verdict = verdict;
    // On a store used for several rounds the probe replaced an earlier one.
    verdict.old_versions.retain(|(name, ..)| name != probe);
    check_old_versions(&engine.reader(), probe, &mut verdict)?;
    if got != data {
        verdict
            .violations
            .push("the store did not accept a write after recovery".to_string());
    }
    Ok(verdict)
}
