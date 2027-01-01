//! A disk that loses power.
//!
//! Killing the process is not enough to test a durability claim: the page cache
//! outlives it, so a store that never called `fsync` would pass every other test
//! in this crate. [`PowerLoss`] sits between the engine and the filesystem,
//! remembers what has actually been flushed, and at every flush writes out what
//! a power cut at that moment could leave behind:
//!
//! - **a file's bytes** survive once that file was synced;
//! - **a name** (a new, renamed or removed file or directory) survives once the
//!   directory holding it was synced, and is reachable only if every directory
//!   above it is;
//! - anything else may or may not have reached the disk, in any order.
//!
//! That is what POSIX promises. Real filesystems keep more, which is why a
//! missing `fsync` can go unnoticed for years.
//!
//! `index.db` is the exception. SQLite flushes it by itself, out of sight, so
//! an [`Image`] holds no index at all, the index as it was, or an older one:
//! with `synchronous = NORMAL` a power cut may roll it back.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ffi::OsString;
use std::fs::File;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::UNIX_EPOCH;

/// Identifies a file across renames. The birth time tells a new file apart from
/// a removed one whose inode number it got.
type FileId = (u64, u128);

fn file_id(meta: &std::fs::Metadata) -> FileId {
    let born = meta.created().ok();
    let born = born.and_then(|at| at.duration_since(UNIX_EPOCH).ok());
    (meta.ino(), born.map_or(0, |since| since.as_nanos()))
}

const INDEX: [&str; 2] = ["index.db", "index.db-wal"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Entry {
    id: FileId,
    is_dir: bool,
}

type Entries = BTreeMap<OsString, Entry>;

/// A whole directory tree, by identity rather than by path.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Tree {
    dirs: HashMap<FileId, Entries>,
    files: HashMap<FileId, Arc<Vec<u8>>>,
}

impl Tree {
    fn read(root: &Path) -> io::Result<(FileId, Tree)> {
        let mut tree = Tree::default();
        let id = tree.read_dir(root)?;
        Ok((id, tree))
    }

    fn read_dir(&mut self, dir: &Path) -> io::Result<FileId> {
        let id = file_id(&std::fs::metadata(dir)?);
        let mut entries = Entries::new();
        for entry in std::fs::read_dir(dir)? {
            let entry = entry?;
            let name = entry.file_name();
            if name.to_string_lossy().starts_with("index.db") {
                continue;
            }
            let meta = entry.metadata()?;
            let entry_id = if meta.is_dir() {
                self.read_dir(&entry.path())?
            } else {
                let id = file_id(&meta);
                self.files
                    .insert(id, Arc::new(std::fs::read(entry.path())?));
                id
            };
            let is_dir = meta.is_dir();
            entries.insert(
                name,
                Entry {
                    id: entry_id,
                    is_dir,
                },
            );
        }
        self.dirs.insert(id, entries);
        Ok(id)
    }

    fn path_of(&self, dir: FileId, wanted: FileId) -> Option<PathBuf> {
        for (name, entry) in self.dirs.get(&dir)? {
            if entry.id == wanted {
                return Some(PathBuf::from(name));
            }
            if entry.is_dir {
                if let Some(below) = self.path_of(entry.id, wanted) {
                    return Some(Path::new(name).join(below));
                }
            }
        }
        None
    }

    /// Files whose loss an index rolled back to an earlier state could not make
    /// up for. The engine makes the index durable before removing any.
    fn anchors(&self, root: FileId) -> BTreeSet<PathBuf> {
        fn walk(tree: &Tree, dir: FileId, at: &Path, found: &mut BTreeSet<PathBuf>) {
            for (name, entry) in tree.dirs.get(&dir).into_iter().flatten() {
                let path = at.join(name);
                if entry.is_dir {
                    walk(tree, entry.id, &path, found);
                } else if path
                    .extension()
                    .is_some_and(|ext| ext == lg_core::journal::SEGMENT_EXT || ext == "pack")
                {
                    found.insert(path);
                }
            }
        }
        let mut found = BTreeSet::new();
        walk(self, root, Path::new(""), &mut found);
        found
    }
}

/// xorshift64*. Deterministic, so a failing image can be made again.
struct Random(u64);

impl Random {
    fn new(seed: u64) -> Self {
        Random(seed.wrapping_add(1).wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1)
    }

    fn below(&mut self, limit: usize) -> usize {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        (self.0.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 33) as usize % limit.max(1)
    }

    fn coin(&mut self) -> bool {
        self.below(2) == 0
    }
}

/// What a power cut left on the disk.
#[derive(Debug, Clone)]
pub struct Image {
    /// Takes the place of the watched directory.
    pub dir: PathBuf,
    /// The ack log as it was: everything in it was promised before the cut.
    pub ack: PathBuf,
    /// Which cut, and what was assumed to survive it.
    pub context: String,
    /// Nothing survived but what was flushed.
    pub flushed_only: bool,
}

#[derive(Clone)]
struct Moment {
    live: Tree,
    durable: Tree,
    /// Holds a copy of the index and the ack log.
    saved: PathBuf,
}

/// Pretend a kind of flush was never written: given whether a directory is
/// being flushed and its path below the watched one, says to lose it silently.
pub type Forget = fn(is_dir: bool, path: &Path) -> bool;

/// See the module documentation.
pub struct PowerLoss {
    /// Everything below here is modelled.
    watched: PathBuf,
    /// The store's own directory, relative to `watched`.
    store: PathBuf,
    ack: PathBuf,
    images: PathBuf,
    forget: Option<Forget>,
    /// Watching what another process left. There are many of these, so only
    /// the strictest outcome of each cut is kept.
    killed: bool,
    state: Mutex<State>,
}

struct State {
    root: FileId,
    durable: Tree,
    cuts: usize,
    taken: Vec<Image>,
    /// What was certain to survive at the last cut, and the ack log then.
    last_image: Option<(Tree, Vec<u8>)>,
    /// What was on the disk and what was flushed at every cut.
    moments: Vec<Moment>,
    /// Index files saved at earlier cuts, as long as they can still come back.
    older_index: Vec<PathBuf>,
    anchors: BTreeSet<PathBuf>,
}

impl PowerLoss {
    /// Watch `watched`, all of which counts as flushed so far. The store lives
    /// in `store` below it. Images are written below `images`, which must be
    /// somewhere else, as must `ack`.
    pub fn watch(
        watched: &Path,
        store: &str,
        ack: &Path,
        images: &Path,
        forget: Option<Forget>,
    ) -> io::Result<Arc<Self>> {
        let flushed = Tree::read(watched)?;
        Self::watch_from(watched, store, ack, images, forget, flushed, false)
    }

    fn watch_from(
        watched: &Path,
        store: &str,
        ack: &Path,
        images: &Path,
        forget: Option<Forget>,
        (root, durable): (FileId, Tree),
        killed: bool,
    ) -> io::Result<Arc<Self>> {
        std::fs::create_dir_all(images)?;
        Ok(Arc::new(PowerLoss {
            watched: watched.to_path_buf(),
            store: PathBuf::from(store),
            ack: ack.to_path_buf(),
            images: images.to_path_buf(),
            forget,
            killed,
            state: Mutex::new(State {
                root,
                anchors: durable.anchors(root),
                durable,
                cuts: 0,
                taken: Vec::new(),
                last_image: None,
                moments: Vec::new(),
                older_index: Vec::new(),
            }),
        }))
    }

    /// How many times the power was cut.
    pub fn cuts(&self) -> usize {
        self.state().cuts
    }

    /// Kill the process instead of the power at cut number `cut`. Everything it
    /// wrote is still there for the next process to see, but what it had not
    /// flushed can yet be lost: `watched` becomes that directory, and is watched
    /// from there on. `ack` becomes the ack log as it was.
    pub fn kill(
        &self,
        cut: usize,
        watched: &Path,
        ack: &Path,
        images: &Path,
    ) -> io::Result<Arc<Self>> {
        let state = self.state();
        let Moment {
            live,
            mut durable,
            saved,
        } = state.moments[cut].clone();
        let mut renumbered = HashMap::new();
        copy_tree(&live, state.root, watched, &mut renumbered)?;
        let store = watched.join(&self.store);
        if store.is_dir() {
            copy_index(&saved.join("index"), &store)?;
        }
        std::fs::copy(saved.join("ack"), ack)?;

        // The copies have identities of their own. What was flushed but is not
        // there any more keeps the one it had.
        let new = |id: &FileId| renumbered.get(id).copied().unwrap_or(*id);
        durable.files = durable
            .files
            .iter()
            .map(|(id, b)| (new(id), b.clone()))
            .collect();
        for entries in durable.dirs.values_mut() {
            for entry in entries.values_mut() {
                entry.id = new(&entry.id);
            }
        }
        durable.dirs = durable
            .dirs
            .iter()
            .map(|(id, e)| (new(id), e.clone()))
            .collect();
        Self::watch_from(
            watched,
            &self.store.to_string_lossy(),
            ack,
            images,
            self.forget,
            (new(&state.root), durable),
            true,
        )
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Cut the power once more, now that the workload is over, and return every
    /// image taken.
    pub fn finish(&self) -> io::Result<Vec<Image>> {
        let mut state = self.state();
        let (_, live) = Tree::read(&self.watched)?;
        self.cut(&mut state, &live, "the end")?;
        Ok(std::mem::take(&mut state.taken))
    }

    pub(crate) fn sync_file(&self, file: &File) -> io::Result<()> {
        file.sync_all()?;
        self.flushed(file_id(&file.metadata()?), false)
    }

    pub(crate) fn sync_dir(&self, dir: &Path) -> io::Result<()> {
        self.flushed(file_id(&std::fs::metadata(dir)?), true)
    }

    /// Cut the power just before a flush takes effect, then record the flush.
    /// Before, because everything acknowledged since the last one counts.
    fn flushed(&self, id: FileId, is_dir: bool) -> io::Result<()> {
        let mut state = self.state();
        let (_, live) = Tree::read(&self.watched)?;
        let path = live.path_of(state.root, id).unwrap_or_default();
        self.cut(&mut state, &live, &format!("flushing {}", path.display()))?;
        if self.forget.is_some_and(|forget| forget(is_dir, &path)) {
            return Ok(());
        }
        if is_dir {
            if let Some(entries) = live.dirs.get(&id) {
                state.durable.dirs.insert(id, entries.clone());
            }
        } else if let Some(bytes) = live.files.get(&id) {
            state.durable.files.insert(id, bytes.clone());
        }
        Ok(())
    }

    fn cut(&self, state: &mut State, live: &Tree, at: &str) -> io::Result<()> {
        let cut = state.cuts;
        state.cuts += 1;
        let base = self.images.join(format!("{cut:05}"));
        std::fs::create_dir_all(&base)?;
        // Another thread may be running. An operation finished by now made its
        // last flush before this one, so it is on the disk below.
        let ack = base.join("ack");
        std::fs::copy(&self.ack, &ack)?;

        // Flushing what was clean already changes nothing.
        let acknowledged = std::fs::read(&ack)?;
        let image = (state.durable.clone(), acknowledged);
        let repeated = state.last_image.replace(image.clone()) == Some(image);

        // An index from before a journal segment or a pack was removed can no
        // longer come back: the index was flushed first.
        let anchors = live.anchors(state.root);
        if !state.anchors.is_subset(&anchors) {
            state.older_index.clear();
        }
        state.anchors = anchors;
        let index = base.join("index");
        std::fs::create_dir(&index)?;
        copy_index(&self.watched.join(&self.store), &index)?;

        let mut random = Random::new(cut as u64);
        for (kind, survives) in [
            ("only what was flushed", Survives::Flushed),
            ("some of the rest", Survives::Some),
        ] {
            if repeated || (self.killed && survives == Survives::Some) {
                continue;
            }
            let dir = base.join(format!("disk{}", state.taken.len()));
            write_tree(
                &mut random,
                survives,
                &state.durable,
                live,
                state.root,
                &dir,
            )?;
            let mut context = format!("power cut {cut} ({at}), {kind} survived");
            let store = dir.join(&self.store);
            if store.is_dir() {
                let older = state.older_index.len();
                let from = match random.below(4) {
                    0 => None,
                    1 if older > 0 => {
                        context.push_str(", index rolled back");
                        Some(&state.older_index[random.below(older)])
                    }
                    _ => Some(&index),
                };
                match from {
                    Some(from) => copy_index(from, &store)?,
                    None => context.push_str(", no index"),
                }
            }
            state.taken.push(Image {
                dir,
                ack: ack.clone(),
                context,
                flushed_only: survives == Survives::Flushed,
            });
        }
        state.older_index.push(index);
        state.moments.push(Moment {
            live: live.clone(),
            durable: state.durable.clone(),
            saved: base,
        });
        Ok(())
    }
}

fn copy_tree(
    tree: &Tree,
    dir: FileId,
    to: &Path,
    renumbered: &mut HashMap<FileId, FileId>,
) -> io::Result<()> {
    std::fs::create_dir_all(to)?;
    renumbered.insert(dir, file_id(&std::fs::metadata(to)?));
    for (name, entry) in tree.dirs.get(&dir).into_iter().flatten() {
        let to = to.join(name);
        if entry.is_dir {
            copy_tree(tree, entry.id, &to, renumbered)?;
        } else if let Some(bytes) = tree.files.get(&entry.id) {
            std::fs::write(&to, &**bytes)?;
            renumbered.insert(entry.id, file_id(&std::fs::metadata(&to)?));
        }
    }
    Ok(())
}

fn copy_index(from: &Path, to: &Path) -> io::Result<()> {
    for name in INDEX {
        match std::fs::copy(from.join(name), to.join(name)) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
            _ => {}
        }
    }
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Survives {
    Flushed,
    Some,
}

fn write_tree(
    random: &mut Random,
    survives: Survives,
    durable: &Tree,
    live: &Tree,
    dir: FileId,
    to: &Path,
) -> io::Result<()> {
    std::fs::create_dir_all(to)?;
    let empty = Entries::new();
    let flushed = durable.dirs.get(&dir).unwrap_or(&empty);
    let current = live.dirs.get(&dir).unwrap_or(flushed);
    let names: BTreeSet<&OsString> = flushed.keys().chain(current.keys()).collect();
    for name in names {
        let take_current = survives == Survives::Some && random.coin();
        let from = if take_current { current } else { flushed };
        let Some(entry) = from.get(name) else {
            continue;
        };
        let to = to.join(name);
        if entry.is_dir {
            write_tree(random, survives, durable, live, entry.id, &to)?;
            continue;
        }
        let flushed = durable.files.get(&entry.id);
        let bytes = match (survives, live.files.get(&entry.id)) {
            (Survives::Some, Some(current)) if Some(current) != flushed => {
                partly_written(random, flushed.map_or(&[], |bytes| bytes), current)
            }
            _ => flushed.map_or_else(Vec::new, |bytes| bytes.to_vec()),
        };
        std::fs::write(to, bytes)?;
    }
    Ok(())
}

/// Some of the blocks written since the last flush made it, others read as
/// zeros, and the new length may or may not have been recorded.
fn partly_written(random: &mut Random, flushed: &[u8], current: &[u8]) -> Vec<u8> {
    const BLOCK: usize = 512;
    if random.below(4) == 0 {
        return flushed.to_vec();
    }
    let mut bytes = current.to_vec();
    if random.coin() {
        for (at, block) in bytes.chunks_mut(BLOCK).enumerate() {
            let before = flushed.get(at * BLOCK..).unwrap_or(&[]);
            let before = &before[..before.len().min(block.len())];
            if before != block && random.coin() {
                // The part that was flushed before stays as it was.
                block[..before.len()].copy_from_slice(before);
                block[before.len()..].fill(0);
            }
        }
    }
    if random.coin() && current.len() > flushed.len() {
        bytes.truncate(flushed.len() + random.below(current.len() - flushed.len()));
    }
    bytes
}
