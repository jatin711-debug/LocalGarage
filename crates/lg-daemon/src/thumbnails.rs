//! Keeping thumbnail files no longer than their photos.
//!
//! Vaults that are not encrypted keep the thumbnails they make under
//! `cache/thumbnails/`, named by the photo's content hash. Nothing points at
//! them, so removing a photo for good has to be noticed here.

use lg_core::hash::Blake3;

use crate::AppState;

/// Remove the thumbnails of photos no account has any more, in Trash or as an
/// earlier version either. Returns how many went.
pub fn prune(state: &AppState) -> lg_core::Result<u64> {
    let dir = state.data_root().join("cache").join("thumbnails");
    let entries = match std::fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(error) => return Err(lg_core::Error::io(&dir, error)),
    };
    let reader = state.reader();
    let index = reader.index_reader()?;
    let mut removed = 0;
    for entry in entries {
        let entry = entry.map_err(|error| lg_core::Error::io(&dir, error))?;
        let name = entry.file_name();
        // `<hash>.v3`, and `.<hash>.tmp` while one is being written.
        let name = name.to_string_lossy();
        let hash = name.trim_start_matches('.').split('.').next();
        let Some(hash) = hash.and_then(Blake3::from_hex) else {
            continue;
        };
        if !index.is_content_known(&hash)? && std::fs::remove_file(entry.path()).is_ok() {
            removed += 1;
        }
    }
    Ok(removed)
}
