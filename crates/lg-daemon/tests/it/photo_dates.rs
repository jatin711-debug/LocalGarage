//! Photo dates end to end: read in the background, listed, isolated by owner,
//! and rebuilt after the delete test.

use std::path::Path;

use axum::body::Body;
use axum::http::Request;
use axum::Router;
use image::ImageEncoder as _;
use lg_core::crypto::MasterKey;
use lg_core::durability::PlatformDurability;
use lg_core::engine::{init, Engine, EngineConfig};
use lg_daemon::auth::{create_account, mint_user_token, TokenStore};
use lg_daemon::{router, AppState, DaemonConfig};
use serde_json::{json, Value};
use tower::ServiceExt;

/// JPEG taken at `date`, or without EXIF data.
fn photo(shade: u8, date: Option<&[u8; 19]>) -> Vec<u8> {
    let mut out = Vec::new();
    let mut encoder = image::codecs::jpeg::JpegEncoder::new(&mut out);
    if let Some(date) = date {
        let mut exif = b"MM\0\x2a\0\0\0\x08".to_vec();
        // Directory with only a pointer to the EXIF directory at 26, which has
        // only DateTimeOriginal, stored at 44.
        exif.extend(b"\0\x01\x87\x69\0\x04\0\0\0\x01\0\0\0\x1a\0\0\0\0");
        exif.extend(b"\0\x01\x90\x03\0\x02\0\0\0\x14\0\0\0\x2c\0\0\0\0");
        exif.extend(date);
        exif.push(0);
        encoder.set_exif_metadata(exif).unwrap();
    }
    encoder
        .write_image(&[shade; 192], 8, 8, image::ExtendedColorType::Rgb8)
        .unwrap();
    out
}

fn open(root: &Path, key: Option<MasterKey>) -> (AppState, Router) {
    let (engine, _) = Engine::open(root, PlatformDurability, EngineConfig::default()).unwrap();
    let tokens = TokenStore::load(&engine).unwrap();
    let config = DaemonConfig {
        encryption_key: key,
        ..DaemonConfig::default()
    };
    let state = AppState::new(engine, tokens, config);
    (state.clone(), router(state))
}

async fn call(app: &Router, method: &str, uri: &str, token: &str, body: Vec<u8>) -> Value {
    let request = Request::builder()
        .method(method)
        .uri(uri)
        .header("Authorization", format!("Bearer {token}"))
        .header("Content-Type", "application/json")
        .body(Body::from(body))
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    assert!(response.status().is_success(), "{method} {uri}");
    let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
        .await
        .unwrap();
    serde_json::from_slice(&bytes).unwrap_or_default()
}

/// `(name, captured_at)` of every listed object, and whether dates are pending.
async fn dates(app: &Router, token: &str) -> (Vec<(String, Value)>, bool) {
    let list = call(app, "GET", "/v1/objects", token, vec![]).await;
    let objects = list["objects"].as_array().unwrap().iter();
    let objects = objects.map(|o| (o["name"].as_str().unwrap().into(), o["captured_at"].clone()));
    (objects.collect(), list["dates_pending"] == true)
}

/// Names in listing order, following `next_after` to the end. `between` runs
/// after every page.
async fn pages(app: &Router, token: &str, query: &str, mut between: impl FnMut()) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    let mut after = String::new();
    loop {
        let uri = format!("/v1/objects?{query}{after}");
        let list = call(app, "GET", &uri, token, vec![]).await;
        let page = list["names"].as_array().unwrap().iter();
        names.extend(page.map(|name| name.as_str().unwrap().to_string()));
        assert!(names.len() < 100, "paging must end");
        match list["next_after"].as_str() {
            Some(next) => after = format!("&after={}", next.replace(' ', "%20")),
            None => return names,
        }
        between();
    }
}

fn read_all(state: &AppState) -> usize {
    let progress = state.photo_dates().read_pending(state, 100, None).unwrap();
    assert!(!progress.more);
    progress.done
}

fn members(root: &Path) -> (String, String) {
    init(root).unwrap();
    let (mut engine, _) = Engine::open(root, PlatformDurability, EngineConfig::default()).unwrap();
    let mut member = |name: &str| {
        // Never used: the tests sign in with tokens.
        let password = format!("{:016x}", getrandom::u64().unwrap());
        let account = create_account(&mut engine, name, &password, "member", None).unwrap();
        let scopes = vec!["objects:read".to_string(), "objects:write".to_string()];
        let token = mint_user_token(&mut engine, &account, "t", scopes).unwrap();
        token.secret
    };
    (member("alice"), member("bob"))
}

#[tokio::test]
async fn photo_dates_are_listed_per_owner_and_rebuildable() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("vault");
    let (alice, bob) = members(&root);
    let (state, app) = open(&root, None);

    let summer = photo(10, Some(b"2019:07:04 18:30:05"));
    // Larger than a header read, with the date in front as cameras write it.
    let mut large = photo(20, Some(b"2021:12:31 23:59:59"));
    large.resize(3 * 1024 * 1024, 0);
    for (name, token, bytes) in [
        ("broken.jpg", &alice, b"not a photo".to_vec()),
        ("large.jpg", &alice, large),
        ("notes.txt", &alice, b"text".to_vec()),
        ("plain.jpg", &alice, photo(30, None)),
        ("summer.jpg", &alice, summer.clone()),
        ("copy.jpg", &bob, summer),
    ] {
        call(&app, "PUT", &format!("/v1/objects/{name}"), token, bytes).await;
    }
    assert!(dates(&app, &alice).await.1, "not read yet");

    let lsn = state.engine().lock().next_lsn();
    assert_eq!(read_all(&state), 4, "the shared photo is read once");
    assert_eq!(read_all(&state), 0, "and nothing twice");
    assert_eq!(state.engine().lock().next_lsn(), lsn, "nothing journaled");

    let row = |name: &str, date: Value| (name.to_string(), date);
    let expected = vec![
        row("broken.jpg", Value::Null),
        row("large.jpg", json!("2021-12-31T23:59:59")),
        row("notes.txt", Value::Null),
        row("plain.jpg", Value::Null),
        row("summer.jpg", json!("2019-07-04T18:30:05")),
    ];
    let copy = vec![row("copy.jpg", json!("2019-07-04T18:30:05"))];
    assert_eq!(dates(&app, &alice).await, (expected.clone(), false));
    assert_eq!(dates(&app, &bob).await, (copy, false));

    // The delete test: drop the index, restart, read again, same answer.
    drop((state, app));
    for suffix in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(root.join(format!("index.db{suffix}")));
    }
    assert!(!root.join("index.db").exists());
    let (state, app) = open(&root, None);
    assert_eq!(read_all(&state), 4);
    assert_eq!(dates(&app, &alice).await, (expected, false));
}

#[tokio::test]
async fn newest_first_covers_the_whole_library() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("vault");
    let (alice, bob) = members(&root);
    let (state, app) = open(&root, None);
    for (name, token, date) in [
        ("b 2:020.jpg", &alice, Some(b"2020:01:01 00:00:00")),
        ("a2010.jpg", &alice, Some(b"2010:01:01 00:00:00")),
        ("c2015.jpg", &alice, Some(b"2015:01:01 00:00:00")),
        ("z1965.jpg", &alice, Some(b"1965:01:01 00:00:00")),
        ("theirs.jpg", &bob, Some(b"2016:01:01 00:00:00")),
    ] {
        let bytes = photo(name.as_bytes()[0], date);
        let uri = format!("/v1/objects/{}", name.replace(' ', "%20"));
        call(&app, "PUT", &uri, token, bytes).await;
    }
    call(&app, "PUT", "/v1/objects/m.txt", &alice, b"text".to_vec()).await;
    assert_eq!(read_all(&state), 5);

    let photos = ["b 2:020.jpg", "c2015.jpg", "a2010.jpg", "z1965.jpg"];
    let mut all = vec!["m.txt"];
    all.extend(photos);
    for limit in [1, 2, 5, 100] {
        let newest = format!("sort=newest&limit={limit}");
        assert_eq!(pages(&app, &alice, &newest, || ()).await, all, "{limit}");
        let filtered = format!("{newest}&kind=photo");
        assert_eq!(pages(&app, &alice, &filtered, || ()).await, photos);
        let searched = format!("{newest}&q=20");
        assert_eq!(pages(&app, &alice, &searched, || ()).await, photos[..3]);
    }
    assert_eq!(
        pages(&app, &bob, "sort=newest", || ()).await,
        ["theirs.jpg"]
    );

    // By name unless asked, as before.
    let by_name = [
        "a2010.jpg",
        "b 2:020.jpg",
        "c2015.jpg",
        "m.txt",
        "z1965.jpg",
    ];
    for query in ["limit=2", "limit=2&sort=name"] {
        assert_eq!(pages(&app, &alice, query, || ()).await, by_name);
    }

    // The place in the list survives the file it was at.
    let engine = state.engine();
    let account = engine.lock().index().list("users/", None, 10).unwrap();
    let account = account
        .iter()
        .find(|name| name.ends_with("/m.txt"))
        .unwrap();
    let account = account.strip_suffix("m.txt").unwrap();
    let mut delete = ["m.txt", "b 2:020.jpg", "c2015.jpg", "a2010.jpg"].into_iter();
    let between = || {
        if let Some(name) = delete.next() {
            engine.lock().delete(&format!("{account}{name}")).unwrap();
        }
    };
    let query = "sort=newest&limit=1";
    assert_eq!(pages(&app, &alice, query, between).await, all);

    for query in [
        "sort=size",
        "sort=newest&after=m.txt",
        "sort=newest&after=1:",
    ] {
        let request = Request::builder()
            .uri(format!("/v1/objects?{query}"))
            .header("Authorization", format!("Bearer {alice}"))
            .body(Body::empty())
            .unwrap();
        let status = app.clone().oneshot(request).await.unwrap().status();
        assert_eq!(status, 400, "{query}");
    }
}

#[tokio::test]
async fn a_damaged_photo_does_not_block_the_others() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("vault");
    let (alice, _) = members(&root);
    let (state, app) = open(&root, None);
    // Too large to be stored inside the journal, so there is a file to damage.
    let mut damaged = photo(10, Some(b"2019:07:04 18:30:05"));
    damaged.resize(512 * 1024, 0);
    call(&app, "PUT", "/v1/objects/bad.jpg", &alice, damaged).await;
    let mut blobs = vec![root.join("blobs")];
    let mut damaged_files = 0;
    while let Some(path) = blobs.pop() {
        if path.is_dir() {
            blobs.extend(std::fs::read_dir(path).unwrap().map(|e| e.unwrap().path()));
        } else {
            let mut bytes = std::fs::read(&path).unwrap();
            bytes[40] ^= 0xff;
            std::fs::write(&path, bytes).unwrap();
            damaged_files += 1;
        }
    }
    assert!(damaged_files > 0);
    let good = photo(20, Some(b"2021:12:31 23:59:59"));
    call(&app, "PUT", "/v1/objects/good.jpg", &alice, good).await;

    let read = |limit| state.photo_dates().read_pending(&state, limit, None);
    let done: Vec<usize> = (0..3).map(|_| read(1).unwrap().done).collect();
    assert_eq!(done, [0, 1, 0], "one photo per pass, in order");
    let (listed, pending) = dates(&app, &alice).await;
    assert_eq!(listed[0].1, Value::Null, "never a date from corrupt bytes");
    assert_eq!(listed[1].1, json!("2021-12-31T23:59:59"));
    assert!(pending, "it is not settled as having no date");

    // It is only tried again when the whole library is, which also finds a
    // photo that was in the trash when its turn came.
    let late = photo(30, Some(b"2020:01:01 00:00:00"));
    call(&app, "PUT", "/v1/objects/late.jpg", &alice, late).await;
    call(&app, "DELETE", "/v1/objects/late.jpg", &alice, vec![]).await;
    assert_eq!(read_all(&state), 0);
    let restore = json!({"name": "late.jpg"}).to_string().into_bytes();
    call(&app, "POST", "/v1/trash/restore", &alice, restore).await;
    assert_eq!(read_all(&state), 0);
    state.photo_dates().recheck_all();
    assert_eq!(read_all(&state), 1);
    assert_eq!(
        dates(&app, &alice).await.0[2].1,
        json!("2020-01-01T00:00:00")
    );
}

#[tokio::test]
async fn encrypted_vaults_keep_photo_dates_out_of_the_index() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("vault");
    let (alice, _) = members(&root);
    let (state, app) = open(&root, Some(MasterKey::from_raw([7u8; 32])));
    let bytes = photo(10, Some(b"2019:07:04 18:30:05"));
    call(&app, "PUT", "/v1/objects/a.jpg", &alice, bytes).await;
    assert!(!state.photo_dates().is_active());
    assert_eq!(read_all(&state), 0);
    let expected = vec![("a.jpg".to_string(), Value::Null)];
    assert_eq!(dates(&app, &alice).await, (expected, false));
}
