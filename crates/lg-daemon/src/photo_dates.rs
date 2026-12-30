//! When each photo was taken, read from the photo's own EXIF data.
//!
//! Dates are derived state: they live only in the SQLite index (`photo_dates`)
//! and are never journaled or replicated, so deleting `index.db` costs a reread
//! and nothing else. See DESIGN.md, "Photo dates".

use std::collections::HashSet;
use std::io::Cursor;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use image::ImageDecoder as _;
use lg_core::index::ObjectVersion;
use lg_core::{Blake3, EngineReader};
use tokio::sync::Notify;

use crate::retry::Progress;
use crate::search::{read_verified_prefix_blocking, MAX_IMAGE_EMBED_BYTES};
use crate::AppState;

/// Most photos listed for one pass.
pub(crate) const PASS_LIMIT: usize = 512;
/// How long one pass reads photos. Short, because a shutdown waits for it.
pub(crate) const PASS_TIME: Duration = Duration::from_secs(2);
/// Pause after each pass, so that a first run leaves the disk some room.
pub(crate) const PASS_PAUSE: Duration = Duration::from_secs(1);
/// How often to look for new photos nobody announced, such as replicated ones.
pub(crate) const POLL: Duration = Duration::from_secs(30);
/// How often to go through the whole library again, for photos that could not
/// be read or came back from the trash.
pub(crate) const RECHECK: Duration = Duration::from_secs(60 * 60);
/// JPEG and PNG keep the date in front of the pixels, so this much is enough.
const HEADER_BYTES: u64 = 1024 * 1024;
/// Dates written per index transaction.
const WRITE_BATCH: usize = 64;

/// Runtime state of the background date reader.
pub struct PhotoDates {
    active: bool,
    notify: Arc<Notify>,
    /// Everything committed before this journal position has been looked at.
    /// Only in memory: starting again from 0 skips the photos already read.
    next_lsn: AtomicU64,
}

impl PhotoDates {
    /// On an encrypted vault nothing is read: a date is content, and `index.db`
    /// is not encrypted.
    pub fn new(vault_encrypted: bool) -> Self {
        Self {
            active: !vault_encrypted,
            notify: Arc::new(Notify::new()),
            next_lsn: AtomicU64::new(0),
        }
    }

    pub fn is_active(&self) -> bool {
        self.active
    }

    /// Wake the background reader after a commit.
    pub fn notify_work(&self) {
        if self.active {
            self.notify.notify_one();
        }
    }

    pub(crate) fn notifier(&self) -> Arc<Notify> {
        self.notify.clone()
    }

    /// Look at the whole library again on the next pass.
    pub fn recheck_all(&self) {
        self.next_lsn.store(0, Ordering::Relaxed);
    }

    /// Read the dates of up to `limit` photos committed since the last pass,
    /// starting no new photo after `time`. Blocking. The engine is locked only
    /// to store the results.
    ///
    /// A photo that cannot be read from the vault is skipped until the next
    /// [`PhotoDates::recheck_all`]; one that simply has no usable date is
    /// settled as such.
    pub fn read_pending(
        &self,
        state: &AppState,
        limit: usize,
        time: Option<Duration>,
    ) -> lg_core::Result<Progress> {
        if !self.active {
            return Ok(Progress::default());
        }
        let started = Instant::now();
        let reader = state.reader();
        // Before listing: a photo committed in between is then seen next time.
        let end = reader.next_lsn()?;
        let photos = reader.undated_photos(self.next_lsn.load(Ordering::Relaxed), limit)?;

        let mut progress = Progress {
            done: 0,
            more: photos.len() == limit,
        };
        let mut reached = end;
        if let Some(last) = photos.last().filter(|_| progress.more) {
            reached = last.lsn + 1;
        }
        let mut dates: Vec<(Blake3, Option<String>)> = Vec::with_capacity(WRITE_BATCH);
        let mut seen = HashSet::new();
        for photo in &photos {
            if time.is_some_and(|time| started.elapsed() >= time) {
                progress.more = true;
                reached = photo.lsn;
                break;
            }
            if !seen.insert(photo.content_hash) {
                continue;
            }
            match read_date(&reader, photo) {
                Ok(Some(date)) => dates.push((photo.content_hash, date)),
                // The name was deleted or overwritten since; a copy under
                // another name may still be live.
                Ok(None) => {
                    seen.remove(&photo.content_hash);
                }
                Err(error) => tracing::debug!(%error, "photo date deferred"),
            }
            if dates.len() == WRITE_BATCH {
                state.engine().lock().put_photo_dates(&dates)?;
                progress.done += dates.len();
                dates.clear();
            }
        }
        if !dates.is_empty() {
            state.engine().lock().put_photo_dates(&dates)?;
            progress.done += dates.len();
        }
        self.next_lsn.store(reached, Ordering::Relaxed);
        Ok(progress)
    }
}

/// Dates deleted per index transaction, so uploads are not held up.
const PRUNE_BATCH: usize = 256;

/// Delete the dates of photos that were permanently removed. Blocking. The
/// engine is not locked at all when there is nothing to delete.
pub fn prune(state: &AppState) -> lg_core::Result<()> {
    let dead = state.reader().dead_photo_dates()?;
    let engine = state.engine();
    for photos in dead.chunks(PRUNE_BATCH) {
        engine.lock().prune_photo_dates(photos)?;
    }
    Ok(())
}

/// The photo's date, or an outer `None` when the name no longer refers to this
/// content.
fn read_date(
    reader: &EngineReader,
    photo: &ObjectVersion,
) -> Result<Option<Option<String>>, String> {
    let Some(mut bytes) = read_verified_prefix_blocking(reader, photo, HEADER_BYTES)? else {
        return Ok(None);
    };
    // WebP keeps it behind the pixels.
    let is_webp = bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP");
    if is_webp && photo.size > HEADER_BYTES {
        if photo.size > MAX_IMAGE_EMBED_BYTES {
            return Ok(Some(None));
        }
        match read_verified_prefix_blocking(reader, photo, MAX_IMAGE_EMBED_BYTES)? {
            Some(whole) => bytes = whole,
            None => return Ok(None),
        }
    }
    Ok(Some(capture_date(&bytes)))
}

/// When a photo was taken, by the camera's own clock, as `YYYY-MM-DDTHH:MM:SS`.
///
/// There is deliberately no time zone: a photo taken at 11 pm belongs to that
/// day wherever it is looked at. Reads the headers only, never the pixels.
fn capture_date(bytes: &[u8]) -> Option<String> {
    let mut decoder = image::ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .ok()?
        .into_decoder()
        .ok()?;
    let exif = decoder.exif_metadata().ok()??;
    // Some WebP writers keep the JPEG marker in front of the TIFF header.
    exif_date(exif.strip_prefix(b"Exif\0\0").unwrap_or(&exif))
}

const TAG_EXIF_IFD: u16 = 0x8769;
const TAG_DATE_TIME_ORIGINAL: u16 = 0x9003;
/// When a scanner or video grabber made the image.
const TAG_DATE_TIME_DIGITIZED: u16 = 0x9004;
const TYPE_ASCII: u16 = 2;

/// Find the date in an EXIF block, which is a small TIFF file. The plain
/// `DateTime` tag is not used: it is when the file was last edited.
fn exif_date(data: &[u8]) -> Option<String> {
    let tiff = Tiff {
        data,
        big_endian: match data.get(..4)? {
            b"MM\0\x2a" => true,
            b"II\x2a\0" => false,
            _ => return None,
        },
    };
    let first = tiff.u32(4)? as usize;
    let exif = tiff.u32(tiff.value_of(first, TAG_EXIF_IFD)?.1)? as usize;
    [TAG_DATE_TIME_ORIGINAL, TAG_DATE_TIME_DIGITIZED]
        .into_iter()
        .find_map(|tag| {
            let (kind, value) = tiff.value_of(exif, tag)?;
            if kind != TYPE_ASCII {
                return None;
            }
            // 20 bytes do not fit in the entry, so it holds their position.
            let at = tiff.u32(value)? as usize;
            iso_date(data.get(at..at.checked_add(19)?)?)
        })
}

/// Bounds-checked reads from an untrusted TIFF structure.
struct Tiff<'a> {
    data: &'a [u8],
    big_endian: bool,
}

impl Tiff<'_> {
    fn u16(&self, at: usize) -> Option<u16> {
        let bytes = self.data.get(at..at.checked_add(2)?)?.try_into().ok()?;
        Some(if self.big_endian {
            u16::from_be_bytes(bytes)
        } else {
            u16::from_le_bytes(bytes)
        })
    }

    fn u32(&self, at: usize) -> Option<u32> {
        let bytes = self.data.get(at..at.checked_add(4)?)?.try_into().ok()?;
        Some(if self.big_endian {
            u32::from_be_bytes(bytes)
        } else {
            u32::from_le_bytes(bytes)
        })
    }

    /// Type of `tag` in the directory at `ifd`, and where its value field is.
    fn value_of(&self, ifd: usize, tag: u16) -> Option<(u16, usize)> {
        let entries = usize::from(self.u16(ifd)?);
        for index in 0..entries {
            let entry = ifd.checked_add(2 + index * 12)?;
            if self.u16(entry)? == tag {
                return Some((self.u16(entry.checked_add(2)?)?, entry.checked_add(8)?));
            }
        }
        None
    }
}

/// Turn EXIF's `YYYY:MM:DD HH:MM:SS` into `YYYY-MM-DDTHH:MM:SS`. Cameras with an
/// unset clock write zeros or spaces, which are no date.
fn iso_date(raw: &[u8]) -> Option<String> {
    let number = |from: usize, to: usize| -> Option<u32> {
        raw.get(from..to)?.iter().try_fold(0, |value, byte| {
            byte.is_ascii_digit()
                .then(|| value * 10 + u32::from(byte - b'0'))
        })
    };
    let date_separator = |at: usize| matches!(raw.get(at), Some(b':' | b'-' | b'/'));
    let separators = date_separator(4)
        && date_separator(7)
        && matches!(raw.get(10), Some(b' ' | b'T'))
        && raw.get(13) == Some(&b':')
        && raw.get(16) == Some(&b':');
    if !separators {
        return None;
    }
    let (year, month, day) = (number(0, 4)?, number(5, 7)?, number(8, 10)?);
    let (hour, minute, second) = (number(11, 13)?, number(14, 16)?, number(17, 19)?);
    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let days = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if leap => 29,
        2 => 28,
        _ => return None,
    };
    // Photography is younger than 1800; anything before is a broken clock.
    let valid =
        year >= 1800 && (1..=days).contains(&day) && hour < 24 && minute < 60 && second < 60;
    valid.then(|| format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// EXIF block with one date `tag`, in either byte order.
    fn exif(big_endian: bool, tag: u16, date: &[u8; 19]) -> Vec<u8> {
        let u16 = |v: u16| {
            if big_endian {
                v.to_be_bytes()
            } else {
                v.to_le_bytes()
            }
        };
        let u32 = |v: u32| {
            if big_endian {
                v.to_be_bytes()
            } else {
                v.to_le_bytes()
            }
        };
        let mut out = if big_endian {
            b"MM".to_vec()
        } else {
            b"II".to_vec()
        };
        out.extend(u16(42));
        out.extend(u32(8));
        // First directory at 8: the pointer to the EXIF directory at 26.
        out.extend(u16(1));
        out.extend([&u16(TAG_EXIF_IFD)[..], &u16(4), &u32(1), &u32(26)].concat());
        out.extend(u32(0));
        // EXIF directory at 26: one string at 44.
        out.extend(u16(1));
        out.extend([&u16(tag)[..], &u16(TYPE_ASCII), &u32(20), &u32(44)].concat());
        out.extend(u32(0));
        out.extend(date);
        out.push(0);
        out
    }

    #[test]
    fn dates_are_found_in_both_byte_orders() {
        for big_endian in [true, false] {
            for tag in [TAG_DATE_TIME_ORIGINAL, TAG_DATE_TIME_DIGITIZED] {
                let block = exif(big_endian, tag, b"2019:07:04 18:30:05");
                assert_eq!(exif_date(&block).as_deref(), Some("2019-07-04T18:30:05"));
            }
        }
        let edited = exif(true, 0x0132, b"2019:07:04 18:30:05");
        assert_eq!(exif_date(&edited), None, "not when it was last edited");
    }

    #[test]
    fn damaged_blocks_never_panic() {
        let good = exif(false, TAG_DATE_TIME_ORIGINAL, b"2019:07:04 18:30:05");
        for len in 0..good.len() - 1 {
            assert_eq!(exif_date(&good[..len]), None, "cut at {len}");
        }
        for at in 0..good.len() {
            for value in [0x00, 0x7f, 0x80, 0xff] {
                let mut bad = good.clone();
                bad[at] = value;
                let _ = exif_date(&bad);
            }
        }
        for junk in [
            &b""[..],
            b"not a photo",
            b"\xff\xd8\xff\xe1\xff\xff",
            b"RIFF\0\0\0\0WEBP",
        ] {
            assert_eq!(capture_date(junk), None);
        }
    }

    #[test]
    fn impossible_dates_are_no_date() {
        let valid = |raw: &[u8]| iso_date(raw).is_some();
        assert!(valid(b"2024:02:29 00:00:00"));
        assert!(valid(b"2024-02-29T23:59:59"));
        for raw in [
            &b"0000:00:00 00:00:00"[..],
            b"    :  :     :  :  ",
            b"2023:02:29 12:00:00",
            b"1900:02:29 12:00:00",
            b"2024:13:01 12:00:00",
            b"2024:04:31 12:00:00",
            b"2024:04:00 12:00:00",
            b"2024:04:30 24:00:00",
            b"2024:04:30 12:60:00",
            b"2024:04:30",
        ] {
            assert!(!valid(raw), "{}", String::from_utf8_lossy(raw));
        }
    }

    #[test]
    fn dates_are_read_from_every_photo_format() {
        use image::ImageEncoder as _;
        let block = exif(true, TAG_DATE_TIME_ORIGINAL, b"2019:07:04 18:30:05");
        // Noise, so that the pixels take up most of the file.
        let pixels: Vec<u8> = (0..64u32 * 64 * 3)
            .map(|i| (i.wrapping_mul(2_654_435_761) >> 24) as u8)
            .collect();
        let rgb = image::ExtendedColorType::Rgb8;

        let mut jpeg = Vec::new();
        let mut encoder = image::codecs::jpeg::JpegEncoder::new(&mut jpeg);
        encoder.set_exif_metadata(block.clone()).unwrap();
        encoder.write_image(&pixels, 64, 64, rgb).unwrap();

        let mut png = Vec::new();
        let mut encoder = image::codecs::png::PngEncoder::new(&mut png);
        encoder.set_exif_metadata(block.clone()).unwrap();
        encoder.write_image(&pixels, 64, 64, rgb).unwrap();

        let mut webp = Vec::new();
        let mut encoder = image::codecs::webp::WebPEncoder::new_lossless(&mut webp);
        encoder.set_exif_metadata(block).unwrap();
        encoder.write_image(&pixels, 64, 64, rgb).unwrap();

        for (format, photo) in [("jpeg", &jpeg), ("png", &png), ("webp", &webp)] {
            let date = capture_date(photo);
            assert_eq!(date.as_deref(), Some("2019-07-04T18:30:05"), "{format}");
        }
        // The headers are enough for JPEG and PNG: only the start of a large one
        // is read, so the pixels are cut off.
        assert!(capture_date(&jpeg[..jpeg.len() / 2]).is_some());
        assert!(capture_date(&png[..png.len() / 2]).is_some());
    }
}
