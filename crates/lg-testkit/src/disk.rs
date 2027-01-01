//! What the harness's engines write to.

use std::fs::File;
use std::io;
use std::path::Path;

use lg_core::durability::{Durability, PlatformDurability};

/// The real filesystem, or the same one with a power switch.
#[derive(Clone, Default)]
pub enum Disk {
    #[default]
    Real,
    #[cfg(unix)]
    Watched(std::sync::Arc<crate::power::PowerLoss>),
}

impl Durability for Disk {
    fn sync_file(&self, file: &File) -> io::Result<()> {
        match self {
            Disk::Real => PlatformDurability.sync_file(file),
            #[cfg(unix)]
            Disk::Watched(power) => power.sync_file(file),
        }
    }

    fn sync_dir(&self, dir: &Path) -> io::Result<()> {
        match self {
            Disk::Real => PlatformDurability.sync_dir(dir),
            #[cfg(unix)]
            Disk::Watched(power) => power.sync_dir(dir),
        }
    }

    fn atomic_replace(&self, from: &Path, to: &Path) -> io::Result<()> {
        PlatformDurability.atomic_replace(from, to)
    }

    fn try_lock_file(&self, file: &File) -> io::Result<bool> {
        PlatformDurability.try_lock_file(file)
    }

    fn unlock_file(&self, file: &File) -> io::Result<()> {
        PlatformDurability.unlock_file(file)
    }

    fn describe(&self) -> &str {
        PlatformDurability.describe()
    }
}
