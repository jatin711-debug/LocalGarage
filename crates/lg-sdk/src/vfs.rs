//! Virtual File System (VFS) abstraction over LocalGarage network endpoints.
//!
//! Provides hierarchical directory navigation, streaming byte-range random access,
//! and atomic file writes over the HTTP/HTTPS LocalGarage API.
//!
//! The directory tree is a client-side cache built from the paginated object
//! listing. It is never authoritative: writes and deletes made through this
//! type update it in place, and changes made by other clients appear on the
//! next [`VirtualFileSystem::refresh`] (or [`VirtualFileSystem::refresh_if_stale`]
//! once the cached listing has aged out).

use bytes::Bytes;
use reqwest::StatusCode;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{Mutex, RwLock};

use crate::error::{Error, Result};
use crate::types::{ListedObject, ObjectMeta};
use crate::Client;

/// Page size used when walking the object listing.
const LIST_PAGE_SIZE: usize = 1000;

/// A node in the virtual filesystem.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VfsNode {
    Directory {
        name: String,
        path: String,
        /// Direct children, sorted and unique.
        entries: Vec<String>,
    },
    File {
        name: String,
        path: String,
        /// Object metadata. Nodes built from a directory listing carry no
        /// `object_id` (empty) or `lsn` (0); the listing does not return them.
        meta: ObjectMeta,
    },
}

impl VfsNode {
    pub fn name(&self) -> &str {
        match self {
            VfsNode::Directory { name, .. } => name,
            VfsNode::File { name, .. } => name,
        }
    }

    pub fn path(&self) -> &str {
        match self {
            VfsNode::Directory { path, .. } => path,
            VfsNode::File { path, .. } => path,
        }
    }

    pub fn is_dir(&self) -> bool {
        matches!(self, VfsNode::Directory { .. })
    }

    pub fn is_file(&self) -> bool {
        matches!(self, VfsNode::File { .. })
    }

    pub fn size(&self) -> u64 {
        match self {
            VfsNode::Directory { .. } => 0,
            VfsNode::File { meta, .. } => meta.size,
        }
    }
}

/// How long a negative lookup (404) stays cached before re-probing the daemon.
const NEGATIVE_CACHE_TTL: Duration = Duration::from_secs(3);
const NEGATIVE_CACHE_MAX: usize = 1024;

#[derive(Default)]
struct TreeState {
    nodes: HashMap<String, VfsNode>,
    /// When the last complete listing was installed; `None` until the first.
    listed_at: Option<Instant>,
    /// Daemon `next_lsn` observed at the start of the last complete listing,
    /// used to skip full re-listings when no writes have landed.
    last_next_lsn: Option<u64>,
    /// Short-lived negative lookup cache to avoid HEAD storms for desktop.ini,
    /// .DS_Store, and similar OS metadata probes.
    negative: HashMap<String, Instant>,
}

/// High-level Virtual Filesystem client.
#[derive(Clone)]
pub struct VirtualFileSystem {
    client: Client,
    tree: Arc<RwLock<TreeState>>,
    /// Serializes full listings with each other and with incremental cache
    /// updates, so concurrent callers share one listing and an update made
    /// after a write can never be overwritten by an older listing.
    refresh_gate: Arc<Mutex<()>>,
}

impl VirtualFileSystem {
    pub fn new(client: Client) -> Self {
        VirtualFileSystem {
            client,
            tree: Arc::new(RwLock::new(TreeState::default())),
            refresh_gate: Arc::new(Mutex::new(())),
        }
    }

    pub fn client(&self) -> &Client {
        &self.client
    }

    /// Synchronize the VFS directory tree from the LocalGarage remote endpoint.
    ///
    /// Walks every page of the object listing and builds the tree from the
    /// metadata it returns, without a request per object.
    pub async fn refresh(&self) -> Result<()> {
        let _gate = self.refresh_gate.lock().await;
        self.refresh_locked().await
    }

    /// Refresh only if the cached listing is older than `max_age` (or there
    /// is none). Concurrent callers that find the cache stale wait for one
    /// listing instead of each issuing their own. When a listing already
    /// exists, probes `/v1/health` first and skips re-listing if `next_lsn` is
    /// unchanged.
    pub async fn refresh_if_stale(&self, max_age: Duration) -> Result<()> {
        if self.listing_is_fresh(max_age).await {
            return Ok(());
        }
        let _gate = self.refresh_gate.lock().await;
        if self.listing_is_fresh(max_age).await {
            return Ok(());
        }
        let cached_lsn = {
            let tree = self.tree.read().await;
            tree.listed_at.and(tree.last_next_lsn)
        };
        if let Some(prev_lsn) = cached_lsn {
            if let Ok(health) = self.client.health().await {
                if health.next_lsn == prev_lsn {
                    let mut tree = self.tree.write().await;
                    tree.listed_at = Some(Instant::now());
                    return Ok(());
                }
            }
        }
        self.refresh_locked().await
    }

    async fn listing_is_fresh(&self, max_age: Duration) -> bool {
        self.tree
            .read()
            .await
            .listed_at
            .is_some_and(|at| at.elapsed() < max_age)
    }

    /// Full listing. The caller must hold `refresh_gate`.
    async fn refresh_locked(&self) -> Result<()> {
        // Observe `next_lsn` *before* walking pages so any write landing during
        // the walk advances the daemon past `snapshot_lsn` and triggers a real
        // refresh on the next check.
        let snapshot_lsn = self.client.health().await.ok().map(|h| h.next_lsn);
        let mut nodes = HashMap::new();
        ensure_dir(&mut nodes, "");
        let mut after: Option<String> = None;
        loop {
            let page = self
                .client
                .list("", after.as_deref(), Some(LIST_PAGE_SIZE))
                .await?;
            if page.objects.is_empty() && !page.names.is_empty() {
                // Daemons that predate list metadata return names only.
                for name in &page.names {
                    if let Some(meta) = self.client.head(name).await? {
                        insert_file_unsorted(&mut nodes, name, meta);
                    }
                }
            } else {
                for object in page.objects {
                    let name = object.name.clone();
                    insert_file_unsorted(&mut nodes, &name, listed_meta(object));
                }
            }
            match page.next_after {
                Some(next) if after.as_deref() == Some(next.as_str()) => {
                    return Err(Error::Api {
                        status: StatusCode::BAD_GATEWAY,
                        kind: "invalid_cursor".to_string(),
                        message: "object listing cursor did not advance".to_string(),
                    });
                }
                Some(next) => after = Some(next),
                None => break,
            }
        }

        // Sort & deduplicate every directory's entry list once in O(M log M).
        for node in nodes.values_mut() {
            if let VfsNode::Directory { entries, .. } = node {
                entries.sort_unstable();
                entries.dedup();
            }
        }

        let mut tree = self.tree.write().await;
        tree.nodes = nodes;
        tree.listed_at = Some(Instant::now());
        tree.last_next_lsn = snapshot_lsn;
        tree.negative.clear();
        Ok(())
    }

    /// Lookup metadata for a file or directory path.
    pub async fn lookup(&self, path: &str) -> Result<Option<VfsNode>> {
        let clean = path.trim_matches('/');
        {
            let tree_guard = self.tree.read().await;
            if let Some(node) = tree_guard.nodes.get(clean) {
                return Ok(Some(node.clone()));
            }
            if clean.is_empty() {
                return Ok(None);
            }
            if tree_guard
                .negative
                .get(clean)
                .is_some_and(|at| at.elapsed() < NEGATIVE_CACHE_TTL)
            {
                return Ok(None);
            }
        }

        // Fallback: check remote head if not cached
        if let Some(meta) = self.client.head(clean).await? {
            let filename = clean.split('/').next_back().unwrap_or(clean).to_string();
            let node = VfsNode::File {
                name: filename,
                path: clean.to_string(),
                meta,
            };
            let mut write_guard = self.tree.write().await;
            write_guard.negative.remove(clean);
            write_guard.nodes.insert(clean.to_string(), node.clone());
            return Ok(Some(node));
        }

        let mut write_guard = self.tree.write().await;
        if write_guard.negative.len() >= NEGATIVE_CACHE_MAX {
            write_guard
                .negative
                .retain(|_, at| at.elapsed() < NEGATIVE_CACHE_TTL);
            if write_guard.negative.len() >= NEGATIVE_CACHE_MAX {
                write_guard.negative.clear();
            }
        }
        write_guard
            .negative
            .insert(clean.to_string(), Instant::now());
        Ok(None)
    }

    /// Read directory entries within `dir_path`.
    pub async fn readdir(&self, dir_path: &str) -> Result<Vec<VfsNode>> {
        let clean = dir_path.trim_matches('/');
        let tree_guard = self.tree.read().await;
        let Some(node) = tree_guard.nodes.get(clean) else {
            return Ok(Vec::new());
        };

        match node {
            VfsNode::File { .. } => Err(Error::Api {
                status: StatusCode::BAD_REQUEST,
                kind: "not_a_directory".to_string(),
                message: format!("{dir_path} is a regular file"),
            }),
            VfsNode::Directory { entries, path, .. } => {
                let mut results = Vec::with_capacity(entries.len());
                for child_name in entries {
                    let child_path = join_path(path, child_name);
                    if let Some(child_node) = tree_guard.nodes.get(&child_path) {
                        results.push(child_node.clone());
                    }
                }
                Ok(results)
            }
        }
    }

    /// Stream a byte range from a remote object using HTTP 206 Partial Content.
    pub async fn read(&self, path: &str, offset: u64, size: usize) -> Result<Vec<u8>> {
        let clean = path.trim_matches('/');
        let end = offset + size as u64 - 1;
        self.client.get_range(clean, offset, Some(end)).await
    }

    /// Read the entire contents of a remote object.
    pub async fn read_all(&self, path: &str) -> Result<Vec<u8>> {
        let clean = path.trim_matches('/');
        self.client.get(clean).await
    }

    /// Atomically write or overwrite an object from a borrowed buffer.
    ///
    /// The slice is copied once into an owned buffer for the request; use
    /// [`VirtualFileSystem::write_bytes`] to hand over an owned buffer
    /// without that copy.
    pub async fn write(&self, path: &str, data: &[u8]) -> Result<ObjectMeta> {
        self.write_bytes(path, Bytes::copy_from_slice(data)).await
    }

    /// Atomically write or overwrite an object from an owned buffer.
    pub async fn write_bytes(&self, path: &str, data: impl Into<Bytes>) -> Result<ObjectMeta> {
        let clean = path.trim_matches('/');
        let meta = self.client.put(clean, data).await?;
        self.record_write(clean, meta.clone()).await;
        Ok(meta)
    }

    /// Atomically write or overwrite an object from a byte stream.
    ///
    /// With `len` set, the upload declares Content-Length (required by
    /// bounded-quota accounts) and fails unless exactly `len` bytes arrive.
    pub async fn write_stream<S>(
        &self,
        path: &str,
        stream: S,
        len: Option<u64>,
    ) -> Result<ObjectMeta>
    where
        S: futures_util::Stream<Item = std::result::Result<Bytes, std::io::Error>> + Send + 'static,
    {
        let clean = path.trim_matches('/');
        let meta = match len {
            Some(len) => {
                self.client
                    .put_stream_sized(clean, stream, len, None)
                    .await?
            }
            None => self.client.put_stream(clean, stream, None).await?,
        };
        self.record_write(clean, meta.clone()).await;
        Ok(meta)
    }

    /// Delete a file in the virtual filesystem.
    pub async fn remove(&self, path: &str) -> Result<bool> {
        let clean = path.trim_matches('/');
        let deleted = self.client.delete(clean).await?;
        if deleted {
            self.record_remove(clean).await;
        }
        Ok(deleted)
    }

    /// Reflect a committed write in the cached tree. The write is already
    /// durable, so a failure to populate the cache is not reported: the next
    /// refresh retries the listing.
    async fn record_write(&self, clean: &str, mut meta: ObjectMeta) {
        if meta.created_at_unix_ms == 0 {
            // The write committed just now; an upload receipt carries no
            // timestamp.
            meta.created_at_unix_ms = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|elapsed| elapsed.as_millis().min(u128::from(u64::MAX)) as u64)
                .unwrap_or(0);
        }
        let _gate = self.refresh_gate.lock().await;
        if self.tree.read().await.listed_at.is_none() {
            let _ = self.refresh_locked().await;
        }
        let mut tree = self.tree.write().await;
        tree.negative.remove(clean);
        // Any ancestor directory created by this write should also be cleared
        // from the negative cache.
        let mut prefix = clean;
        while let Some((parent, _)) = prefix.rsplit_once('/') {
            tree.negative.remove(parent);
            prefix = parent;
        }
        ensure_dir(&mut tree.nodes, "");
        insert_file(&mut tree.nodes, clean, meta);
        tree.last_next_lsn = None;
    }

    async fn record_remove(&self, clean: &str) {
        let _gate = self.refresh_gate.lock().await;
        if self.tree.read().await.listed_at.is_none() {
            let _ = self.refresh_locked().await;
        }
        let mut tree = self.tree.write().await;
        remove_file(&mut tree.nodes, clean);
        tree.last_next_lsn = None;
    }
}

fn listed_meta(object: ListedObject) -> ObjectMeta {
    ObjectMeta {
        name: object.name,
        object_id: String::new(),
        version: object.version,
        size: object.size,
        content_hash: object.content_hash,
        mime_type: object.mime_type,
        lsn: 0,
        deduplicated: false,
        created_at_unix_ms: object.created_at_unix_ms,
    }
}

fn join_path(parent: &str, child: &str) -> String {
    if parent.is_empty() {
        child.to_string()
    } else {
        format!("{parent}/{child}")
    }
}

/// Make `path` a directory node. A directory replaces a file of the same
/// path: when both `a` and `a/b` exist, `a` is presented as a directory.
fn ensure_dir(nodes: &mut HashMap<String, VfsNode>, path: &str) {
    if matches!(nodes.get(path), Some(VfsNode::Directory { .. })) {
        return;
    }
    let name = if path.is_empty() {
        "/".to_string()
    } else {
        path.rsplit('/').next().unwrap_or(path).to_string()
    };
    nodes.insert(
        path.to_string(),
        VfsNode::Directory {
            name,
            path: path.to_string(),
            entries: Vec::new(),
        },
    );
}

fn add_entry(nodes: &mut HashMap<String, VfsNode>, dir: &str, child: &str) {
    if let Some(VfsNode::Directory { entries, .. }) = nodes.get_mut(dir) {
        if let Err(position) = entries.binary_search_by(|entry| entry.as_str().cmp(child)) {
            entries.insert(position, child.to_string());
        }
    }
}

fn add_entry_unsorted(nodes: &mut HashMap<String, VfsNode>, dir: &str, child: &str) {
    if let Some(VfsNode::Directory { entries, .. }) = nodes.get_mut(dir) {
        entries.push(child.to_string());
    }
}

fn insert_file_unsorted(nodes: &mut HashMap<String, VfsNode>, name: &str, meta: ObjectMeta) {
    let clean = name.trim_matches('/');
    if clean.is_empty() {
        return;
    }
    let parts: Vec<&str> = clean.split('/').collect();
    let Some((file_name, dirs)) = parts.split_last() else {
        return;
    };

    let mut parent = String::new();
    for dir in dirs {
        let dir_path = join_path(&parent, dir);
        ensure_dir(nodes, &dir_path);
        add_entry_unsorted(nodes, &parent, dir);
        parent = dir_path;
    }
    add_entry_unsorted(nodes, &parent, file_name);
    if matches!(nodes.get(clean), Some(VfsNode::Directory { .. })) {
        return;
    }
    nodes.insert(
        clean.to_string(),
        VfsNode::File {
            name: (*file_name).to_string(),
            path: clean.to_string(),
            meta,
        },
    );
}

fn insert_file(nodes: &mut HashMap<String, VfsNode>, name: &str, meta: ObjectMeta) {
    let clean = name.trim_matches('/');
    let parts: Vec<&str> = clean.split('/').collect();
    let Some((file_name, dirs)) = parts.split_last() else {
        return;
    };
    if clean.is_empty() {
        return;
    }

    let mut parent = String::new();
    for dir in dirs {
        let dir_path = join_path(&parent, dir);
        ensure_dir(nodes, &dir_path);
        add_entry(nodes, &parent, dir);
        parent = dir_path;
    }
    add_entry(nodes, &parent, file_name);
    if matches!(nodes.get(clean), Some(VfsNode::Directory { .. })) {
        return;
    }
    nodes.insert(
        clean.to_string(),
        VfsNode::File {
            name: (*file_name).to_string(),
            path: clean.to_string(),
            meta,
        },
    );
}

/// Remove a file node, unlink it from its parent, and drop ancestor
/// directories that no longer contain anything (they only existed as
/// prefixes of the removed name).
fn remove_file(nodes: &mut HashMap<String, VfsNode>, clean: &str) {
    if !matches!(nodes.get(clean), Some(VfsNode::File { .. })) {
        return;
    }
    nodes.remove(clean);
    let mut child = clean.to_string();
    loop {
        let (parent, leaf) = match child.rsplit_once('/') {
            Some((parent, leaf)) => (parent.to_string(), leaf.to_string()),
            None => (String::new(), child.clone()),
        };
        let parent_now_empty = match nodes.get_mut(&parent) {
            Some(VfsNode::Directory { entries, .. }) => {
                if let Ok(position) = entries.binary_search(&leaf) {
                    entries.remove(position);
                }
                entries.is_empty()
            }
            _ => false,
        };
        if parent.is_empty() || !parent_now_empty {
            break;
        }
        nodes.remove(&parent);
        child = parent;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn meta(name: &str) -> ObjectMeta {
        ObjectMeta {
            name: name.to_string(),
            object_id: String::new(),
            version: 1,
            size: 1,
            content_hash: String::new(),
            mime_type: String::new(),
            lsn: 0,
            deduplicated: false,
            created_at_unix_ms: 0,
        }
    }

    fn entries(nodes: &HashMap<String, VfsNode>, dir: &str) -> Vec<String> {
        match nodes.get(dir) {
            Some(VfsNode::Directory { entries, .. }) => entries.clone(),
            other => panic!("{dir:?} is not a directory: {other:?}"),
        }
    }

    #[test]
    fn incremental_insert_and_remove_keep_the_tree_consistent() {
        let mut nodes = HashMap::new();
        ensure_dir(&mut nodes, "");
        insert_file(&mut nodes, "a/b/c.txt", meta("a/b/c.txt"));
        insert_file(&mut nodes, "a/d.txt", meta("a/d.txt"));
        insert_file(&mut nodes, "z.txt", meta("z.txt"));
        assert_eq!(entries(&nodes, ""), vec!["a", "z.txt"]);
        assert_eq!(entries(&nodes, "a"), vec!["b", "d.txt"]);
        assert_eq!(entries(&nodes, "a/b"), vec!["c.txt"]);

        remove_file(&mut nodes, "a/b/c.txt");
        assert!(!nodes.contains_key("a/b"));
        assert_eq!(entries(&nodes, "a"), vec!["d.txt"]);

        remove_file(&mut nodes, "a/d.txt");
        assert!(!nodes.contains_key("a"));
        assert_eq!(entries(&nodes, ""), vec!["z.txt"]);

        remove_file(&mut nodes, "z.txt");
        assert!(entries(&nodes, "").is_empty());
    }

    #[test]
    fn directory_wins_over_file_with_the_same_path() {
        let mut first_file = HashMap::new();
        ensure_dir(&mut first_file, "");
        insert_file(&mut first_file, "a", meta("a"));
        insert_file(&mut first_file, "a/b", meta("a/b"));

        let mut first_dir = HashMap::new();
        ensure_dir(&mut first_dir, "");
        insert_file(&mut first_dir, "a/b", meta("a/b"));
        insert_file(&mut first_dir, "a", meta("a"));

        assert_eq!(first_file, first_dir);
        assert!(matches!(
            first_file.get("a"),
            Some(VfsNode::Directory { .. })
        ));
    }
}
