//! Virtual File System (VFS) abstraction over LocalGarage network endpoints.
//!
//! Provides hierarchical directory navigation, streaming byte-range random access,
//! and atomic file writes over the HTTP/HTTPS LocalGarage API.

use reqwest::StatusCode;
use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;
use tokio::sync::RwLock;

use crate::error::{Error, Result};
use crate::types::ObjectMeta;
use crate::Client;

/// A node in the virtual filesystem.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VfsNode {
    Directory {
        name: String,
        path: String,
        entries: Vec<String>,
    },
    File {
        name: String,
        path: String,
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

/// High-level Virtual Filesystem client.
#[derive(Clone)]
pub struct VirtualFileSystem {
    client: Client,
    tree: Arc<RwLock<HashMap<String, VfsNode>>>,
}

impl VirtualFileSystem {
    pub fn new(client: Client) -> Self {
        VirtualFileSystem {
            client,
            tree: Arc::new(RwLock::new(HashMap::new())),
        }
    }

    pub fn client(&self) -> &Client {
        &self.client
    }

    /// Synchronize the VFS directory tree from the LocalGarage remote endpoint.
    pub async fn refresh(&self) -> Result<()> {
        let resp = self.client.list("", None, None).await?;
        let mut new_tree: HashMap<String, VfsNode> = HashMap::new();
        let mut dir_children: HashMap<String, BTreeSet<String>> = HashMap::new();

        // Ensure root directory exists
        dir_children.entry("".to_string()).or_default();

        for name in resp.names {
            if let Some(meta) = self.client.head(&name).await? {
                let clean_path = name.trim_matches('/').to_string();
                let parts: Vec<&str> = clean_path.split('/').collect();

                // Register parent directories
                for i in 0..parts.len().saturating_sub(1) {
                    let dir_path = parts[0..=i].join("/");
                    let parent_path = if i == 0 {
                        "".to_string()
                    } else {
                        parts[0..i].join("/")
                    };
                    dir_children
                        .entry(parent_path)
                        .or_default()
                        .insert(parts[i].to_string());
                    dir_children.entry(dir_path).or_default();
                }

                let parent_path = if parts.len() > 1 {
                    parts[0..parts.len() - 1].join("/")
                } else {
                    "".to_string()
                };

                if let Some(filename) = parts.last() {
                    dir_children
                        .entry(parent_path)
                        .or_default()
                        .insert(filename.to_string());
                }

                let file_name = parts.last().unwrap_or(&name.as_str()).to_string();
                new_tree.insert(
                    clean_path.clone(),
                    VfsNode::File {
                        name: file_name,
                        path: clean_path,
                        meta,
                    },
                );
            }
        }

        // Construct Directory nodes
        for (dir_path, children) in dir_children {
            let dir_name = if dir_path.is_empty() {
                "/".to_string()
            } else {
                dir_path.split('/').next_back().unwrap_or("").to_string()
            };
            new_tree.insert(
                dir_path.clone(),
                VfsNode::Directory {
                    name: dir_name,
                    path: dir_path,
                    entries: children.into_iter().collect(),
                },
            );
        }

        let mut tree_guard = self.tree.write().await;
        *tree_guard = new_tree;
        Ok(())
    }

    /// Lookup metadata for a file or directory path.
    pub async fn lookup(&self, path: &str) -> Result<Option<VfsNode>> {
        let clean = path.trim_matches('/');
        let tree_guard = self.tree.read().await;
        if let Some(node) = tree_guard.get(clean) {
            return Ok(Some(node.clone()));
        }
        drop(tree_guard);

        // Fallback: check remote head if not cached
        if let Some(meta) = self.client.head(clean).await? {
            let filename = clean.split('/').next_back().unwrap_or(clean).to_string();
            let node = VfsNode::File {
                name: filename,
                path: clean.to_string(),
                meta,
            };
            let mut write_guard = self.tree.write().await;
            write_guard.insert(clean.to_string(), node.clone());
            return Ok(Some(node));
        }

        Ok(None)
    }

    /// Read directory entries within `dir_path`.
    pub async fn readdir(&self, dir_path: &str) -> Result<Vec<VfsNode>> {
        let clean = dir_path.trim_matches('/');
        let tree_guard = self.tree.read().await;
        let Some(node) = tree_guard.get(clean) else {
            return Ok(Vec::new());
        };

        match node {
            VfsNode::File { .. } => Err(Error::Api {
                status: StatusCode::BAD_REQUEST,
                kind: "not_a_directory".to_string(),
                message: format!("{dir_path} is a regular file"),
            }),
            VfsNode::Directory { entries, path, .. } => {
                let mut results = Vec::new();
                for child_name in entries {
                    let child_path = if path.is_empty() {
                        child_name.clone()
                    } else {
                        format!("{path}/{child_name}")
                    };
                    if let Some(child_node) = tree_guard.get(&child_path) {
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

    /// Atomically write or overwrite an object in the virtual filesystem.
    pub async fn write(&self, path: &str, data: &[u8]) -> Result<ObjectMeta> {
        let clean = path.trim_matches('/');
        let bytes = bytes::Bytes::copy_from_slice(data);
        let meta = self.client.put(clean, bytes).await?;
        self.refresh().await?;
        Ok(meta)
    }

    /// Delete a file in the virtual filesystem.
    pub async fn remove(&self, path: &str) -> Result<bool> {
        let clean = path.trim_matches('/');
        let deleted = self.client.delete(clean).await?;
        if deleted {
            self.refresh().await?;
        }
        Ok(deleted)
    }
}
