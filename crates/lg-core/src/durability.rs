//! Platform durability primitives.
//!
//! Every fsync, directory flush, and atomic replace in the engine goes through
//! this trait. Nothing else in `lg-core` may contain `#[cfg(windows)]`.
//!
//! The platforms genuinely differ, and pretending otherwise is how cross-platform
//! storage engines lose data:
//!
//! | | Unix | Windows |
//! |---|---|---|
//! | File flush | `fsync` | `FlushFileBuffers` |
//! | Directory flush | `fsync` on the parent | does not exist |
//! | Atomic replace | `rename` | `MoveFileExW` with `REPLACE_EXISTING` |

use std::fs::File;
use std::io;
use std::path::Path;

/// How the engine forces data to stable storage.
pub trait Durability: Send + Sync + 'static {
    /// Flush a file and its metadata to stable storage.
    fn sync_file(&self, file: &File) -> io::Result<()>;

    /// Flush a directory entry to stable storage.
    ///
    /// On Windows this is a no-op: there is no directory fsync, and NTFS
    /// metadata journaling covers the rename instead. Callers must not assume
    /// this provides the same guarantee on both platforms.
    fn sync_dir(&self, dir: &Path) -> io::Result<()>;

    /// Replace `to` with `from` atomically.
    fn atomic_replace(&self, from: &Path, to: &Path) -> io::Result<()>;

    /// Try to acquire an advisory exclusive lock on the file.
    /// Returns Ok(true) if acquired, Ok(false) if held by another process.
    fn try_lock_file(&self, file: &File) -> io::Result<bool>;

    /// Release an advisory lock on the file.
    fn unlock_file(&self, file: &File) -> io::Result<()>;

    /// Remove a durable filesystem entry and flush the containing directory
    /// where the platform supports directory synchronization.
    fn remove_file(&self, path: &Path) -> io::Result<()> {
        std::fs::remove_file(path)?;
        if let Some(parent) = path.parent() {
            self.sync_dir(parent)?;
        }
        Ok(())
    }

    /// Create `dir` and any missing ancestors, flushing each new entry into
    /// its parent where the platform supports directory synchronization.
    ///
    /// Syncing a file's own directory does not make that directory's entry in
    /// *its* parent durable. A blob published into a freshly created fanout
    /// directory is only as durable as every newly created ancestor, so each
    /// ancestor this call finds missing is created and its parent synced
    /// before the call returns. An ancestor another thread created first is
    /// synced too, since its creator may not have reached its own sync yet.
    /// Existing directories cost one `stat` and nothing else.
    fn create_dir_all(&self, dir: &Path) -> io::Result<()> {
        let mut missing = Vec::new();
        let mut cursor = Some(dir);
        while let Some(path) = cursor {
            if path.as_os_str().is_empty() || path.is_dir() {
                break;
            }
            missing.push(path);
            cursor = path.parent();
        }
        for path in missing.into_iter().rev() {
            match std::fs::create_dir(path) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists && path.is_dir() => {}
                Err(e) => return Err(e),
            }
            if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
                self.sync_dir(parent)?;
            }
        }
        Ok(())
    }

    /// Write a small file so that it is either absent or complete after a
    /// crash: write a sibling temporary file, flush it, rename it into place,
    /// and flush the directory.
    fn write_file_atomic(&self, path: &Path, bytes: &[u8]) -> io::Result<()> {
        use std::io::Write;
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let mut name = path.file_name().unwrap_or_default().to_os_string();
        name.push(".tmp");
        let temp = parent.join(name);
        {
            let mut file = File::create(&temp)?;
            file.write_all(bytes)?;
            self.sync_file(&file)?;
        }
        self.atomic_replace(&temp, path)?;
        self.sync_dir(parent)
    }

    /// Short label for logs and health output.
    fn describe(&self) -> &str;
}

/// The real thing. Use this everywhere outside tests.
#[derive(Debug, Clone, Copy, Default)]
pub struct PlatformDurability;

#[cfg(unix)]
impl Durability for PlatformDurability {
    fn sync_file(&self, file: &File) -> io::Result<()> {
        file.sync_all()
    }

    fn sync_dir(&self, dir: &Path) -> io::Result<()> {
        File::open(dir)?.sync_all()
    }

    fn atomic_replace(&self, from: &Path, to: &Path) -> io::Result<()> {
        std::fs::rename(from, to)
    }

    fn try_lock_file(&self, file: &File) -> io::Result<bool> {
        use std::os::unix::io::AsRawFd;
        let fd = file.as_raw_fd();
        let res = unsafe { libc::flock(fd, libc::LOCK_EX | libc::LOCK_NB) };
        if res == 0 {
            Ok(true)
        } else {
            let err = io::Error::last_os_error();
            let raw = err.raw_os_error();
            if raw == Some(libc::EWOULDBLOCK) || raw == Some(libc::EAGAIN) {
                Ok(false)
            } else if raw == Some(libc::ENOSYS)
                || raw == Some(libc::EOPNOTSUPP)
                || raw == Some(libc::EINVAL)
            {
                Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "filesystem does not provide advisory locking required for durability",
                ))
            } else {
                Err(err)
            }
        }
    }

    fn unlock_file(&self, file: &File) -> io::Result<()> {
        use std::os::unix::io::AsRawFd;
        let fd = file.as_raw_fd();
        let _ = unsafe { libc::flock(fd, libc::LOCK_UN) };
        Ok(())
    }

    fn describe(&self) -> &str {
        "unix: fsync file, fsync parent dir, rename, flock"
    }
}

#[cfg(windows)]
use std::time::Duration;

/// Number of attempts for a replace that loses a race with a file scanner.
#[cfg(windows)]
const REPLACE_ATTEMPTS: u32 = 8;

#[cfg(windows)]
mod win {
    /// Another process has the file open without sharing. On Windows this is
    /// routinely antivirus scanning a file we just wrote, not a real conflict.
    pub const ERROR_SHARING_VIOLATION: i32 = 32;
    /// Also produced by scanners mid-scan on some configurations.
    pub const ERROR_ACCESS_DENIED: i32 = 5;
}

#[cfg(windows)]
impl Durability for PlatformDurability {
    fn sync_file(&self, file: &File) -> io::Result<()> {
        // Maps to FlushFileBuffers.
        file.sync_all()
    }

    fn sync_dir(&self, _dir: &Path) -> io::Result<()> {
        // Windows has no directory fsync. NTFS metadata journaling covers the
        // rename. Documented in DESIGN.md as a genuinely weaker guarantee than
        // the Unix path, not as an equivalent.
        Ok(())
    }

    fn atomic_replace(&self, from: &Path, to: &Path) -> io::Result<()> {
        let mut backoff = Duration::from_millis(2);
        for attempt in 1..=REPLACE_ATTEMPTS {
            match move_file_replace(from, to) {
                Ok(()) => return Ok(()),
                Err(e) if attempt < REPLACE_ATTEMPTS && is_transient(&e) => {
                    std::thread::sleep(backoff);
                    backoff *= 2;
                }
                Err(e) => return Err(e),
            }
        }
        unreachable!("loop returns on the final attempt")
    }

    fn try_lock_file(&self, file: &File) -> io::Result<bool> {
        match file.try_lock() {
            Ok(()) => Ok(true),
            Err(std::fs::TryLockError::WouldBlock) => Ok(false),
            Err(std::fs::TryLockError::Error(e)) => Err(e),
        }
    }

    fn unlock_file(&self, file: &File) -> io::Result<()> {
        let _ = file.unlock();
        Ok(())
    }

    fn describe(&self) -> &str {
        "windows: FlushFileBuffers, no dir fsync, MoveFileEx WRITE_THROUGH with retry"
    }
}

#[cfg(windows)]
fn is_transient(e: &io::Error) -> bool {
    matches!(
        e.raw_os_error(),
        Some(win::ERROR_SHARING_VIOLATION) | Some(win::ERROR_ACCESS_DENIED)
    )
}

#[cfg(windows)]
fn move_file_replace(from: &Path, to: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::{
        MoveFileExW, MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH,
    };

    let from_wide: Vec<u16> = from.as_os_str().encode_wide().chain(Some(0)).collect();
    let to_wide: Vec<u16> = to.as_os_str().encode_wide().chain(Some(0)).collect();
    let moved = unsafe {
        MoveFileExW(
            from_wide.as_ptr(),
            to_wide.as_ptr(),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    };
    if moved == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

/// Durability that does not actually sync.
///
/// For tests that exercise logic rather than power-loss behaviour, and for the
/// crash harness, which controls persistence itself. Never construct this in
/// the daemon.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoSyncDurability;

impl Durability for NoSyncDurability {
    fn sync_file(&self, _file: &File) -> io::Result<()> {
        Ok(())
    }

    fn sync_dir(&self, _dir: &Path) -> io::Result<()> {
        Ok(())
    }

    fn atomic_replace(&self, from: &Path, to: &Path) -> io::Result<()> {
        std::fs::rename(from, to)
    }

    fn try_lock_file(&self, _file: &File) -> io::Result<bool> {
        Ok(true)
    }

    fn unlock_file(&self, _file: &File) -> io::Result<()> {
        Ok(())
    }

    fn describe(&self) -> &str {
        "no-sync (tests only)"
    }
}

// ---- filesystem capability probe ----

/// What the filesystem holding a data directory can be trusted with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FilesystemClass {
    /// A local filesystem with atomic rename-over-existing and hard links.
    Local,
    /// Mounted from another machine (SMB/CIFS, NFS, ...). Its flush and
    /// rename guarantees are the server's, and the daemon must own its
    /// storage. `init` refuses it.
    Network,
    /// FAT32 or exFAT: no atomic rename-over-existing and no hard links, so
    /// a crash can leave a replaced file missing. `init` refuses it unless
    /// the operator accepts the risk.
    Fat,
    /// Not recognised: FUSE, an unlisted type, or a platform this probe does
    /// not cover. Reported, never refused.
    Unknown,
}

impl FilesystemClass {
    /// Short machine-readable name, for diagnostics.
    pub fn as_str(self) -> &'static str {
        match self {
            FilesystemClass::Local => "local",
            FilesystemClass::Network => "network",
            FilesystemClass::Fat => "fat",
            FilesystemClass::Unknown => "unknown",
        }
    }
}

/// The filesystem a path lives on, as far as the platform will say.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FilesystemProbe {
    /// The type as the platform names it, lower case: `ntfs`, `ext4`,
    /// `apfs`, `nfs`, `exfat`. `unknown` when it could not be read.
    pub fs_type: String,
    pub class: FilesystemClass,
}

impl FilesystemProbe {
    fn unknown() -> Self {
        FilesystemProbe {
            fs_type: "unknown".to_string(),
            class: FilesystemClass::Unknown,
        }
    }

    /// Limitations an operator should know about, empty for a local
    /// filesystem the engine was built for.
    pub fn warnings(&self) -> Vec<String> {
        match self.class {
            FilesystemClass::Local => Vec::new(),
            FilesystemClass::Network => vec![format!(
                "the data directory is on a network filesystem ({}); its flush and rename \
                 guarantees are the server's, and acknowledged writes may not survive a \
                 server or network failure",
                self.fs_type
            )],
            FilesystemClass::Fat => vec![format!(
                "the data directory is on {}, which has no atomic rename-over-existing and \
                 no hard links; a crash while a file is replaced can lose it",
                self.fs_type
            )],
            FilesystemClass::Unknown => vec![format!(
                "the data directory's filesystem ({}) is not recognised; its rename, \
                 hard-link and flush behaviour is unverified",
                self.fs_type
            )],
        }
    }
}

/// Keep other accounts of this machine out of a directory: the files below a
/// vault or a backup are stored as they are unless it is encrypted.
///
/// A filesystem without permissions (FAT, some Android storage) refuses, and
/// has nothing to offer instead, so that is not an error.
pub(crate) fn keep_to_owner(dir: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
    }
    #[cfg(not(unix))]
    let _ = dir;
}

/// Whether a read failed because the medium could not deliver the data, rather
/// than because of permissions, limits or a missing file.
pub fn is_media_error(error: &std::io::Error) -> bool {
    #[cfg(unix)]
    const CODES: &[i32] = &[libc::EIO];
    // ERROR_CRC, ERROR_SECTOR_NOT_FOUND, ERROR_READ_FAULT, ERROR_IO_DEVICE
    #[cfg(windows)]
    const CODES: &[i32] = &[23, 27, 30, 1117];
    #[cfg(not(any(unix, windows)))]
    const CODES: &[i32] = &[];
    error
        .raw_os_error()
        .is_some_and(|code| CODES.contains(&code))
}

/// Classify the filesystem holding `path`, or its nearest existing ancestor
/// when `path` does not exist yet.
///
/// This only reads metadata and never fails: anything the platform will not
/// say is [`FilesystemClass::Unknown`].
pub fn probe_filesystem(path: &Path) -> FilesystemProbe {
    let absolute = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let mut probe_at = absolute.as_path();
    while !probe_at.exists() {
        match probe_at.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => probe_at = parent,
            _ => return FilesystemProbe::unknown(),
        }
    }
    probe_platform(probe_at)
}

/// Classify a Linux `statfs` magic number. Pure, so it is tested everywhere.
pub fn classify_linux_magic(magic: u32) -> (&'static str, FilesystemClass) {
    use FilesystemClass::{Fat, Local, Network, Unknown};
    match magic {
        0xEF53 => ("ext4", Local),
        0x5846_5342 => ("xfs", Local),
        0x9123_683E => ("btrfs", Local),
        0xF2F5_2010 => ("f2fs", Local),
        0x2FC1_2FC1 => ("zfs", Local),
        0x0102_1994 => ("tmpfs", Local),
        0x794C_7630 => ("overlayfs", Local),
        0x7366_746E => ("ntfs3", Local),
        0x3153_464A => ("jfs", Local),
        0x5265_4973 => ("reiserfs", Local),
        0x6969 => ("nfs", Network),
        0x517B => ("smb", Network),
        0xFF53_4D42 => ("cifs", Network),
        0xFE53_4D42 => ("smb2", Network),
        0x00C3_6400 => ("ceph", Network),
        0x5346_414F => ("afs", Network),
        0x564C => ("ncp", Network),
        0x4D44 => ("vfat", Fat),
        0x2011_BAB0 => ("exfat", Fat),
        0x6573_5546 => ("fuse", Unknown),
        // 9p: how WSL and some virtual machines expose host directories.
        0x0102_1997 => ("9p", Unknown),
        // sdcardfs: Android's emulated shared storage.
        0x5DCA_2DF5 => ("sdcardfs", Unknown),
        _ => ("unknown", Unknown),
    }
}

/// Classify a filesystem type name as macOS (`f_fstypename`) or Windows
/// (`GetVolumeInformationW`) reports it. Pure, so it is tested everywhere.
pub fn classify_fs_name(name: &str) -> FilesystemClass {
    match name.to_ascii_lowercase().as_str() {
        "ntfs" | "refs" | "apfs" | "hfs" | "ext4" | "ext3" | "xfs" | "btrfs" | "zfs" | "ufs" => {
            FilesystemClass::Local
        }
        "fat" | "fat12" | "fat16" | "fat32" | "vfat" | "msdos" | "exfat" => FilesystemClass::Fat,
        "smbfs" | "nfs" | "afpfs" | "webdav" | "cifs" | "smb" | "smb2" => FilesystemClass::Network,
        _ => FilesystemClass::Unknown,
    }
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn probe_platform(path: &Path) -> FilesystemProbe {
    use std::os::unix::ffi::OsStrExt;
    let Ok(c_path) = std::ffi::CString::new(path.as_os_str().as_bytes()) else {
        return FilesystemProbe::unknown();
    };
    // SAFETY: `statfs` writes only into `buf`, a plain C struct for which
    // all-zero bytes are a valid value.
    let mut buf: libc::statfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statfs(c_path.as_ptr(), &mut buf) } != 0 {
        return FilesystemProbe::unknown();
    }
    // `f_type` is a different integer type on different architectures; the
    // magic numbers are all 32-bit.
    let magic = buf.f_type as u32;
    let (name, class) = classify_linux_magic(magic);
    let fs_type = if name == "unknown" {
        format!("0x{magic:08x}")
    } else {
        name.to_string()
    };
    FilesystemProbe { fs_type, class }
}

#[cfg(any(target_os = "macos", target_os = "ios"))]
fn probe_platform(path: &Path) -> FilesystemProbe {
    use std::os::unix::ffi::OsStrExt;
    /// `MNT_LOCAL` from `<sys/mount.h>`: the filesystem is stored locally.
    const MNT_LOCAL: u32 = 0x0000_1000;
    let Ok(c_path) = std::ffi::CString::new(path.as_os_str().as_bytes()) else {
        return FilesystemProbe::unknown();
    };
    // SAFETY: as above; `statfs` only writes into `buf`.
    let mut buf: libc::statfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statfs(c_path.as_ptr(), &mut buf) } != 0 {
        return FilesystemProbe::unknown();
    }
    let name: Vec<u8> = buf
        .f_fstypename
        .iter()
        .take_while(|&&c| c != 0)
        .map(|&c| c as u8)
        .collect();
    let fs_type = String::from_utf8_lossy(&name).to_ascii_lowercase();
    let class = if buf.f_flags & MNT_LOCAL == 0 {
        FilesystemClass::Network
    } else {
        classify_fs_name(&fs_type)
    };
    FilesystemProbe { fs_type, class }
}

#[cfg(windows)]
fn probe_platform(path: &Path) -> FilesystemProbe {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::{
        GetDriveTypeW, GetVolumeInformationW, GetVolumePathNameW,
    };
    /// `DRIVE_REMOTE` from `GetDriveTypeW`: a mapped network drive or share.
    const DRIVE_REMOTE: u32 = 4;

    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    let mut root = [0u16; 1024];
    // SAFETY: `wide` is NUL-terminated and `root` is writable for the length
    // passed with it.
    if unsafe { GetVolumePathNameW(wide.as_ptr(), root.as_mut_ptr(), root.len() as u32) } == 0 {
        return FilesystemProbe::unknown();
    }
    // SAFETY: `root` now holds a NUL-terminated volume path.
    let drive_type = unsafe { GetDriveTypeW(root.as_ptr()) };

    let mut name = [0u16; 261];
    // SAFETY: the optional outputs are null; `name` is writable for its
    // length.
    let named = unsafe {
        GetVolumeInformationW(
            root.as_ptr(),
            std::ptr::null_mut(),
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            name.as_mut_ptr(),
            name.len() as u32,
        )
    };
    let fs_type = if named == 0 {
        "unknown".to_string()
    } else {
        let len = name.iter().position(|&c| c == 0).unwrap_or(name.len());
        String::from_utf16_lossy(&name[..len]).to_ascii_lowercase()
    };
    let class = if drive_type == DRIVE_REMOTE {
        FilesystemClass::Network
    } else {
        classify_fs_name(&fs_type)
    };
    FilesystemProbe { fs_type, class }
}

#[cfg(not(any(
    windows,
    target_os = "linux",
    target_os = "android",
    target_os = "macos",
    target_os = "ios"
)))]
fn probe_platform(_path: &Path) -> FilesystemProbe {
    FilesystemProbe::unknown()
}
