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
                // Filesystem lacks advisory flock support; allow best-effort
                Ok(true)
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
        // std::fs::rename uses MoveFileExW with MOVEFILE_REPLACE_EXISTING.
        //
        // DESIGN.md also asks for MOVEFILE_WRITE_THROUGH, which std does not
        // expose. Tracked as a known deviation: reaching it needs a windows-sys
        // dependency and a direct MoveFileExW call.
        let mut backoff = Duration::from_millis(2);
        for attempt in 1..=REPLACE_ATTEMPTS {
            match std::fs::rename(from, to) {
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
        "windows: FlushFileBuffers, no dir fsync, MoveFileEx with retry"
    }
}

#[cfg(windows)]
fn is_transient(e: &io::Error) -> bool {
    matches!(
        e.raw_os_error(),
        Some(win::ERROR_SHARING_VIOLATION) | Some(win::ERROR_ACCESS_DENIED)
    )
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
