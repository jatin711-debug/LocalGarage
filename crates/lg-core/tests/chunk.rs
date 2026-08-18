//! Chunk engine tests.
//!
//! Small chunk and inline sizes throughout, so the boundary behaviour is
//! visible without moving megabytes.

use lg_core::blob::BlobStore;
use lg_core::chunk::{read_body, ChunkEngine, Chunker, FixedChunker};
use lg_core::durability::PlatformDurability;
use lg_core::journal::{Body, ChunkRef};
use lg_core::{Blake3, Error};

const CHUNK: usize = 16;
const INLINE: usize = 4;

struct Fixture {
    _tmp: tempfile::TempDir,
    store: BlobStore<PlatformDurability>,
    engine: ChunkEngine<FixedChunker>,
}

fn fixture() -> Fixture {
    let tmp = tempfile::tempdir().unwrap();
    let store = BlobStore::open(
        &tmp.path().join("blobs"),
        &tmp.path().join("staging"),
        PlatformDurability,
    )
    .unwrap();
    Fixture {
        _tmp: tmp,
        store,
        engine: ChunkEngine::new(FixedChunker::new(CHUNK), INLINE),
    }
}

fn blob_count(store: &BlobStore<PlatformDurability>) -> u64 {
    store.for_each_blob(|_, _| Ok(())).unwrap()
}

fn read_back(f: &Fixture, body: &Body) -> Vec<u8> {
    let mut out = Vec::new();
    read_body(&f.store, body, &mut out).unwrap();
    out
}

#[test]
fn a_small_object_goes_inline_and_never_touches_the_blob_store() {
    let f = fixture();
    let data = b"abc";

    let outcome = f.engine.write_stream(&f.store, "s", &data[..]).unwrap();

    assert_eq!(outcome.body, Body::Inline(data.to_vec()));
    assert_eq!(outcome.size, 3);
    assert_eq!(outcome.content_hash, Blake3::of(data));
    assert_eq!(outcome.new_chunks, 0);
    assert_eq!(outcome.bytes_added, 0);
    assert_eq!(blob_count(&f.store), 0, "inline objects add no blobs");
    assert_eq!(read_back(&f, &outcome.body), data);
}

#[test]
fn an_empty_object_is_inline_and_empty() {
    let f = fixture();
    let outcome = f.engine.write_stream(&f.store, "s", &b""[..]).unwrap();

    assert_eq!(outcome.body, Body::Inline(Vec::new()));
    assert_eq!(outcome.size, 0);
    assert_eq!(blob_count(&f.store), 0);
}

#[test]
fn the_inline_threshold_is_inclusive_and_one_byte_over_is_chunked() {
    let f = fixture();

    let exactly = [b'x'; INLINE];
    let at_limit = f.engine.write_stream(&f.store, "a", &exactly[..]).unwrap();
    assert!(matches!(at_limit.body, Body::Inline(_)));

    let one_more = vec![b'x'; INLINE + 1];
    let over = f.engine.write_stream(&f.store, "b", &one_more[..]).unwrap();
    assert!(matches!(over.body, Body::Chunked(_)));
    assert_eq!(over.size, (INLINE + 1) as u64);
    assert_eq!(read_back(&f, &over.body), one_more);
}

#[test]
fn a_large_object_splits_on_the_chunk_boundary() {
    let f = fixture();
    // Two full chunks and a remainder.
    let data: Vec<u8> = (0..(CHUNK * 2 + 5) as u32).map(|i| i as u8).collect();

    let outcome = f.engine.write_stream(&f.store, "s", &data[..]).unwrap();

    let Body::Chunked(chunks) = &outcome.body else {
        panic!("expected a chunked body");
    };
    assert_eq!(chunks.len(), 3);
    assert_eq!(chunks[0].len as usize, CHUNK);
    assert_eq!(chunks[1].len as usize, CHUNK);
    assert_eq!(chunks[2].len as usize, 5);
    assert_eq!(outcome.size, data.len() as u64);
    assert_eq!(outcome.content_hash, Blake3::of(&data));
    assert_eq!(read_back(&f, &outcome.body), data);
}

#[test]
fn an_exact_multiple_produces_no_trailing_empty_chunk() {
    let f = fixture();
    let data = vec![b'z'; CHUNK * 3];

    let outcome = f.engine.write_stream(&f.store, "s", &data[..]).unwrap();

    let Body::Chunked(chunks) = &outcome.body else {
        panic!("expected a chunked body");
    };
    assert_eq!(chunks.len(), 3);
    assert!(chunks.iter().all(|c| c.len as usize == CHUNK));
    assert_eq!(read_back(&f, &outcome.body), data);
}

/// The whole-object hash is the object identity. It must not depend on how the
/// bytes happened to be split, or changing the chunk size would rename every
/// object in the store.
#[test]
fn the_content_hash_does_not_depend_on_the_chunk_size() {
    let f = fixture();
    let data: Vec<u8> = (0..200u32).map(|i| i as u8).collect();

    let coarse = ChunkEngine::new(FixedChunker::new(64), INLINE);
    let fine = ChunkEngine::new(FixedChunker::new(7), INLINE);

    let a = coarse.write_stream(&f.store, "a", &data[..]).unwrap();
    let b = fine.write_stream(&f.store, "b", &data[..]).unwrap();

    assert_eq!(a.content_hash, b.content_hash);
    assert_eq!(a.content_hash, Blake3::of(&data));
    assert_ne!(
        a.body, b.body,
        "the manifests differ even though the object does not"
    );
    assert_eq!(read_back(&f, &a.body), data);
    assert_eq!(read_back(&f, &b.body), data);
}

#[test]
fn repeated_content_inside_one_object_is_stored_once() {
    let f = fixture();
    let data = vec![b'q'; CHUNK * 3];

    let outcome = f.engine.write_stream(&f.store, "s", &data[..]).unwrap();

    let Body::Chunked(chunks) = &outcome.body else {
        panic!("expected a chunked body");
    };
    assert_eq!(chunks.len(), 3, "the manifest still names three chunks");
    assert_eq!(outcome.new_chunks, 1, "but only one of them is new");
    assert_eq!(outcome.bytes_added, CHUNK as u64);
    assert_eq!(blob_count(&f.store), 1);
    assert_eq!(read_back(&f, &outcome.body), data);
}

#[test]
fn writing_the_same_object_twice_adds_nothing_the_second_time() {
    let f = fixture();
    let data: Vec<u8> = (0..(CHUNK * 2) as u32).map(|i| i as u8).collect();

    let first = f.engine.write_stream(&f.store, "a", &data[..]).unwrap();
    let blobs_after_first = blob_count(&f.store);
    let second = f.engine.write_stream(&f.store, "b", &data[..]).unwrap();

    assert_eq!(first.body, second.body);
    assert_eq!(first.content_hash, second.content_hash);
    assert_eq!(second.new_chunks, 0);
    assert_eq!(second.bytes_added, 0);
    assert_eq!(blob_count(&f.store), blobs_after_first);
}

#[test]
fn a_chunk_arriving_in_many_small_reads_is_split_the_same_way() {
    let f = fixture();
    let data: Vec<u8> = (0..(CHUNK * 2 + 3) as u32).map(|i| i as u8).collect();

    // A reader that dribbles out one byte per call, to make sure chunk
    // boundaries come from the chunker rather than from read sizes.
    struct Dribble<'a> {
        data: &'a [u8],
        pos: usize,
    }
    impl std::io::Read for Dribble<'_> {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            if self.pos >= self.data.len() || buf.is_empty() {
                return Ok(0);
            }
            buf[0] = self.data[self.pos];
            self.pos += 1;
            Ok(1)
        }
    }

    let whole = f.engine.write_stream(&f.store, "a", &data[..]).unwrap();
    let dribbled = f
        .engine
        .write_stream(
            &f.store,
            "b",
            Dribble {
                data: &data,
                pos: 0,
            },
        )
        .unwrap();

    assert_eq!(whole.body, dribbled.body);
    assert_eq!(whole.content_hash, dribbled.content_hash);
    assert_eq!(whole.size, dribbled.size);
}

#[test]
fn a_corrupt_chunk_fails_the_read_rather_than_shortening_it() {
    let f = fixture();
    let data = [b'm'; CHUNK * 2];
    let outcome = f.engine.write_stream(&f.store, "s", &data[..]).unwrap();

    let Body::Chunked(chunks) = &outcome.body else {
        panic!("expected a chunked body");
    };
    let path = f.store.path_for(&chunks[0].hash);
    std::fs::write(&path, vec![b'!'; CHUNK]).unwrap();

    let mut out = Vec::new();
    assert!(matches!(
        read_body(&f.store, &outcome.body, &mut out),
        Err(Error::BlobCorrupt { .. })
    ));
}

/// The blob is intact but the manifest disagrees about it, which means the
/// manifest is the thing that is wrong.
#[test]
fn a_manifest_that_lies_about_a_chunk_length_is_caught() {
    let f = fixture();
    let hash = f.store.put(b"12345678").unwrap();

    let body = Body::Chunked(vec![ChunkRef { hash, len: 99 }]);
    let mut out = Vec::new();

    match read_body(&f.store, &body, &mut out) {
        Err(Error::ChunkLenMismatch {
            expected, actual, ..
        }) => {
            assert_eq!(expected, 99);
            assert_eq!(actual, 8);
        }
        other => panic!("expected ChunkLenMismatch, got {other:?}"),
    }
}

#[test]
fn a_missing_chunk_fails_the_read() {
    let f = fixture();
    let data = [b'g'; CHUNK * 2];
    let outcome = f.engine.write_stream(&f.store, "s", &data[..]).unwrap();

    let Body::Chunked(chunks) = &outcome.body else {
        panic!("expected a chunked body");
    };
    f.store.remove(&chunks[1].hash).unwrap();

    let mut out = Vec::new();
    assert!(matches!(
        read_body(&f.store, &outcome.body, &mut out),
        Err(Error::BlobMissing { .. })
    ));
}

#[test]
fn the_fixed_chunker_consumes_everything_at_end_of_input() {
    let chunker = FixedChunker::new(CHUNK);

    assert_eq!(chunker.max_chunk_len(), CHUNK);
    assert_eq!(chunker.next_chunk_len(&[0u8; 3], false), None);
    assert_eq!(chunker.next_chunk_len(&[0u8; 3], true), Some(3));
    assert_eq!(
        chunker.next_chunk_len(&[0u8; CHUNK + 9], false),
        Some(CHUNK)
    );
    assert_eq!(chunker.next_chunk_len(&[], true), None);
}
