//! Face scanning against a mock face server: isolation, deduplication,
//! outages, and the delete test.

use std::io::Cursor;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;

use axum::body::Body;
use axum::extract::State as AxumState;
use axum::http::{Request, StatusCode};
use axum::routing::post;
use axum::{Json, Router};
use base64::Engine as _;
use lg_core::crypto::MasterKey;
use lg_core::durability::PlatformDurability;
use lg_core::engine::{init, Engine, EngineConfig};
use lg_daemon::auth::{create_account, mint, mint_user_token, TokenStore};
use lg_daemon::faces::FaceConfig;
use lg_daemon::{router, AppState, DaemonConfig};
use serde_json::{json, Value};
use tower::ServiceExt;

#[derive(Clone, Default)]
struct Mock {
    offline: Arc<AtomicBool>,
    calls: Arc<AtomicUsize>,
}

/// Red photos hold one face, green ones are refused with 422, white ones make
/// the server fail every time, and others are empty. A blue value near 128 marks
/// a photo made by [`portrait`].
async fn detect(
    AxumState(mock): AxumState<Mock>,
    Json(body): Json<Value>,
) -> (StatusCode, Json<Value>) {
    if mock.offline.load(Ordering::Relaxed) {
        return (StatusCode::SERVICE_UNAVAILABLE, Json(json!({})));
    }
    mock.calls.fetch_add(1, Ordering::Relaxed);
    let uri = body["image"].as_str().unwrap();
    let b64 = uri.strip_prefix("data:image/jpeg;base64,").unwrap();
    let jpeg = base64::engine::general_purpose::STANDARD
        .decode(b64)
        .unwrap();
    let px = image::load_from_memory(&jpeg).unwrap().to_rgb8()[(0, 0)];
    let faces = match px.0 {
        [first, second, b] if (120..136).contains(&b) => {
            let face = |x: f32, angle: u8| {
                let (sin, cos) = f32::from(angle).to_radians().sin_cos();
                json!({"box": [x, 0.25, 0.25, 0.5], "score": 0.9, "embedding": [cos, sin]})
            };
            match second {
                0..=5 => json!([face(0.1, first)]),
                _ => json!([face(0.1, first), face(0.6, second)]),
            }
        }
        [r, g, b] if r > 200 && g > 200 && b > 200 => {
            return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({})));
        }
        [r, g, b] if r > g && r > b => {
            json!([{"box": [0.25, 0.25, 0.5, 0.5], "score": 0.9, "embedding": [3.0, 4.0]}])
        }
        [r, g, b] if g > r && g > b => {
            return (StatusCode::UNPROCESSABLE_ENTITY, Json(json!({})));
        }
        _ => json!([]),
    };
    (StatusCode::OK, Json(json!({ "faces": faces })))
}

async fn spawn_mock() -> (String, Mock) {
    let mock = Mock::default();
    let app = Router::new()
        .route("/v1/faces", post(detect))
        .with_state(mock.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await });
    (format!("http://{addr}/v1/faces"), mock)
}

fn png(rgb: [u8; 3]) -> Vec<u8> {
    let mut out = Cursor::new(Vec::new());
    image::DynamicImage::ImageRgb8(image::RgbImage::from_pixel(16, 16, image::Rgb(rgb)))
        .write_to(&mut out, image::ImageFormat::Png)
        .unwrap();
    out.into_inner()
}

const RED: [u8; 3] = [220, 20, 20];
const GREEN: [u8; 3] = [20, 220, 20];
const BLUE: [u8; 3] = [20, 20, 220];
const WHITE: [u8; 3] = [255, 255, 255];

fn open(root: &Path, faces: Option<FaceConfig>, key: Option<MasterKey>) -> (AppState, Router) {
    // The worker that committed the last request may still be letting go.
    let mut tries = 0;
    let (engine, _) = loop {
        match Engine::open(root, PlatformDurability, EngineConfig::default()) {
            Err(lg_core::Error::DataDirLocked { .. }) if tries < 200 => tries += 1,
            opened => break opened.unwrap(),
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    };
    let tokens = TokenStore::load(&engine).unwrap();
    let config = DaemonConfig {
        faces,
        encryption_key: key,
        ..DaemonConfig::default()
    };
    let state = AppState::new(engine, tokens, config);
    (state.clone(), router(state))
}

async fn call(
    app: &Router,
    method: &str,
    uri: &str,
    token: &str,
    body: Vec<u8>,
) -> (StatusCode, Value) {
    let request = Request::builder()
        .method(method)
        .uri(uri)
        .header("Authorization", format!("Bearer {token}"))
        .header("Content-Type", "application/json")
        .body(Body::from(body))
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
        .await
        .unwrap();
    (status, serde_json::from_slice(&bytes).unwrap_or_default())
}

async fn scan(app: &Router, token: &str) -> (StatusCode, Value) {
    let body = json!({"sync_batch": 16}).to_string().into_bytes();
    call(app, "POST", "/v1/faces/rescan", token, body).await
}

#[tokio::test]
async fn faces_are_scanned_once_isolated_by_owner_and_rebuildable() {
    let (url, mock) = spawn_mock().await;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("vault");
    init(&root).unwrap();
    let (admin, alice, bob) = {
        let (mut engine, _) =
            Engine::open(&root, PlatformDurability, EngineConfig::default()).unwrap();
        let admin = mint(&mut engine, "admin").unwrap().secret;
        let mut member = |name: &str| {
            let account =
                create_account(&mut engine, name, "a-long-password-123", "member", None).unwrap();
            let scopes = vec!["objects:read".to_string(), "objects:write".to_string()];
            mint_user_token(&mut engine, &account, "t", scopes)
                .unwrap()
                .secret
        };
        let (alice, bob) = (member("alice"), member("bob"));
        (admin, alice, bob)
    };

    let config = || Some(FaceConfig::new(url.clone()));
    let (state, app) = open(&root, config(), None);
    for (name, token, bytes) in [
        ("me.png", &alice, png(RED)),
        ("sky.png", &alice, png(BLUE)),
        ("odd.png", &alice, png(GREEN)),
        ("broken.jpg", &alice, b"not a photo".to_vec()),
        ("notes.txt", &alice, b"me".to_vec()),
        ("same.png", &bob, png(RED)),
    ] {
        let uri = format!("/v1/objects/{name}");
        let (status, _) = call(&app, "PUT", &uri, token, bytes).await;
        assert_eq!(status, StatusCode::CREATED, "{name}");
    }

    // An outage leaves photos pending and says why. The undecodable file may
    // already be settled, because it never needs the server.
    mock.offline.store(true, Ordering::Relaxed);
    let (status, _) = scan(&app, &admin).await;
    assert_eq!(status, StatusCode::BAD_GATEWAY);
    let (_, st) = call(&app, "GET", "/v1/faces/status", &admin, vec![]).await;
    assert!(st["last_error"].as_str().unwrap().contains("503"), "{st}");
    assert!(st["pending_count"].as_u64().unwrap() >= 3, "{st}");
    mock.offline.store(false, Ordering::Relaxed);

    // Four distinct photos; the shared one is sent to the server once, and the
    // undecodable file is never sent.
    let lsn = state.engine().lock().next_lsn();
    let (status, res) = scan(&app, &admin).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(res["status"]["photo_count"], 4, "{res}");
    assert_eq!(res["status"]["pending_count"], 0, "{res}");
    assert_eq!(res["status"]["face_count"], 1, "{res}");
    assert_eq!(res["status"]["last_error"], Value::Null, "{res}");
    assert_eq!(mock.calls.load(Ordering::Relaxed), 3);
    assert_eq!(state.engine().lock().next_lsn(), lsn, "nothing journaled");

    // Owners see boxes for their own photos, never the vectors.
    let me = "/v1/faces/objects/me.png";
    let expected = json!({
        "name": "me.png",
        "scanned": true,
        "faces": [{"box": [0.25, 0.25, 0.5, 0.5], "score": 0.9f32, "person": null}],
    });
    assert_eq!(call(&app, "GET", me, &alice, vec![]).await.1, expected);
    assert_eq!(
        call(&app, "GET", me, &bob, vec![]).await.0,
        StatusCode::NOT_FOUND
    );
    let (_, sky) = call(&app, "GET", "/v1/faces/objects/sky.png", &alice, vec![]).await;
    assert_eq!((&sky["scanned"], &sky["faces"]), (&json!(true), &json!([])));

    // Node-wide counts and rescans are for administrators.
    let (status, _) = call(&app, "GET", "/v1/faces/status", &alice, vec![]).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(scan(&app, &alice).await.0, StatusCode::FORBIDDEN);

    // Deleting one owner's copy keeps the other's faces.
    call(&app, "DELETE", "/v1/objects/me.png", &alice, vec![]).await;
    lg_daemon::faces::prune(&state).unwrap();
    let (_, same) = call(&app, "GET", "/v1/faces/objects/same.png", &bob, vec![]).await;
    assert_eq!(same["faces"].as_array().unwrap().len(), 1, "{same}");

    // The delete test: drop the index, restart, rescan, same answer.
    drop((state, app));
    for suffix in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(root.join(format!("index.db{suffix}")));
    }
    assert!(!root.join("index.db").exists());
    let (state, app) = open(&root, config(), None);
    let (_, st) = call(&app, "GET", "/v1/faces/status", &admin, vec![]).await;
    assert_eq!(st["pending_count"], 4, "{st}");
    assert_eq!(scan(&app, &admin).await.1["status"]["face_count"], 1);
    let (_, rebuilt) = call(&app, "GET", "/v1/faces/objects/same.png", &bob, vec![]).await;
    assert_eq!(rebuilt, same);
    drop((state, app));

    // Encrypted vaults need an explicit opt-in, and no server means disabled.
    let key = || Some(MasterKey::from_raw([7u8; 32]));
    let (state, app) = open(&root, config(), key());
    let (_, st) = call(&app, "GET", "/v1/faces/status", &admin, vec![]).await;
    assert_eq!(
        (&st["active"], &st["encrypted_blocked"]),
        (&json!(false), &json!(true))
    );
    assert_eq!(scan(&app, &admin).await.0, StatusCode::SERVICE_UNAVAILABLE);
    drop((state, app));
    let opted_in = FaceConfig {
        allow_encrypted: true,
        ..FaceConfig::new(url.clone())
    };
    let (state, app) = open(&root, Some(opted_in), key());
    assert_eq!(scan(&app, &admin).await.0, StatusCode::OK);
    drop((state, app));
    let (_state, app) = open(&root, None, None);
    let (status, body) = call(&app, "GET", "/v1/faces/objects/same.png", &bob, vec![]).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
}

#[tokio::test]
async fn a_photo_that_always_fails_does_not_block_the_others() {
    let (url, _mock) = spawn_mock().await;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("vault");
    init(&root).unwrap();
    let admin = {
        let (mut engine, _) =
            Engine::open(&root, PlatformDurability, EngineConfig::default()).unwrap();
        mint(&mut engine, "admin").unwrap().secret
    };
    let (_state, app) = open(&root, Some(FaceConfig::new(url)), None);
    // The poison photos are the newest, so they are tried first.
    for (name, rgb) in [
        ("old.png", RED),
        ("poison-a.png", WHITE),
        ("poison-b.png", [250, 250, 250]),
    ] {
        let uri = format!("/v1/objects/{name}");
        let (status, _) = call(&app, "PUT", &uri, &admin, png(rgb)).await;
        assert_eq!(status, StatusCode::CREATED);
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    let one = || json!({"sync_batch": 1}).to_string().into_bytes();
    let mut results = Vec::new();
    for _ in 0..4 {
        let (status, _) = call(&app, "POST", "/v1/faces/rescan", &admin, one()).await;
        results.push(status.as_u16());
    }
    assert_eq!(results, [502, 502, 200, 502]);
    let (_, st) = call(&app, "GET", "/v1/faces/status", &admin, vec![]).await;
    assert_eq!(
        (&st["face_count"], &st["pending_count"]),
        (&json!(1), &json!(2))
    );
}

/// The hourly cleanup reads all face data. Uploads must not wait for that, so
/// it takes the engine lock only when there is something to delete.
#[tokio::test]
async fn pruning_nothing_does_not_wait_for_the_engine() {
    let (url, _mock) = spawn_mock().await;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("vault");
    init(&root).unwrap();
    let admin = {
        let (mut engine, _) =
            Engine::open(&root, PlatformDurability, EngineConfig::default()).unwrap();
        mint(&mut engine, "admin").unwrap().secret
    };
    let (state, app) = open(&root, Some(FaceConfig::new(url)), None);
    let (status, _) = call(&app, "PUT", "/v1/objects/me.png", &admin, png(RED)).await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(scan(&app, &admin).await.1["status"]["face_count"], 1);

    let (done, pruned) = std::sync::mpsc::channel();
    let engine = state.engine();
    let held = engine.lock();
    let worker = state.clone();
    std::thread::spawn(move || done.send(lg_daemon::faces::prune(&worker).unwrap()));
    let result = pruned.recv_timeout(std::time::Duration::from_secs(20));
    drop(held);
    assert_eq!(result, Ok(0), "pruning waited for the engine lock");

    call(&app, "DELETE", "/v1/objects/me.png", &admin, vec![]).await;
    assert_eq!(lg_daemon::faces::prune(&state).unwrap(), 1);
    assert_eq!(lg_daemon::faces::prune(&state).unwrap(), 0);
}

/// A photo whose faces look in the given directions, in degrees. Faces less
/// than about 63 degrees apart count as the same person. 0 means no second face.
fn portrait(first: u8, second: u8) -> Vec<u8> {
    png([first, second, 128])
}

const LEFT: [f32; 4] = [0.1, 0.25, 0.25, 0.5];
const RIGHT: [f32; 4] = [0.6, 0.25, 0.25, 0.5];

async fn send(app: &Router, method: &str, uri: &str, token: &str, body: Value) -> (u16, Value) {
    let (status, value) = call(app, method, uri, token, body.to_string().into_bytes()).await;
    (status.as_u16(), value)
}

/// Who the caller's account says is in a photo, left to right.
async fn who(app: &Router, token: &str, photo: &str) -> Vec<String> {
    let uri = format!("/v1/faces/objects/{photo}");
    let (_, body) = call(app, "GET", &uri, token, vec![]).await;
    let mut faces = body["faces"].as_array().unwrap().clone();
    faces.sort_by(|a, b| {
        let x = |f: &Value| f["box"][0].as_f64().unwrap();
        x(a).total_cmp(&x(b))
    });
    faces
        .iter()
        .map(|face| match &face["person"] {
            Value::Null => "?".to_string(),
            p if p["confirmed"] == true => format!("{}!", p["name"].as_str().unwrap()),
            p => p["name"].as_str().unwrap().to_string(),
        })
        .collect()
}

async fn people(app: &Router, token: &str) -> Vec<(String, u64, bool)> {
    let (status, body) = call(app, "GET", "/v1/people", token, vec![]).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body["people"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| {
            (
                p["name"].as_str().unwrap().to_string(),
                p["photo_count"].as_u64().unwrap(),
                p["needs_face"].as_bool().unwrap(),
            )
        })
        .collect()
}

/// Names listed for a person, one page of `limit` after another.
async fn photos_of(app: &Router, token: &str, person: &str, query: &str) -> Vec<String> {
    let mut names = Vec::new();
    let mut after = String::new();
    loop {
        let uri = format!("/v1/objects?person={person}{query}{after}");
        let (status, body) = call(app, "GET", &uri, token, vec![]).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let page = body["names"].as_array().unwrap();
        names.extend(page.iter().map(|n| n.as_str().unwrap().to_string()));
        match body["next_after"].as_str() {
            Some(next) => after = format!("&after={next}"),
            None => return names,
        }
    }
}

fn row(name: &str, photos: u64, needs_face: bool) -> (String, u64, bool) {
    (name.to_string(), photos, needs_face)
}

fn wipe_index(root: &Path) {
    for suffix in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(root.join(format!("index.db{suffix}")));
    }
    assert!(!root.join("index.db").exists());
}

#[tokio::test]
async fn people_are_named_corrected_isolated_and_survive_an_index_rebuild() {
    let (url, _mock) = spawn_mock().await;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("vault");
    init(&root).unwrap();
    let (admin, alice, bob) = {
        let (mut engine, _) =
            Engine::open(&root, PlatformDurability, EngineConfig::default()).unwrap();
        let admin = mint(&mut engine, "admin").unwrap().secret;
        let mut member = |name: &str| {
            let account =
                create_account(&mut engine, name, "a-long-password-123", "member", None).unwrap();
            let scopes = vec!["objects:read".to_string(), "objects:write".to_string()];
            mint_user_token(&mut engine, &account, "t", scopes)
                .unwrap()
                .secret
        };
        let (alice, bob) = (member("alice"), member("bob"));
        (admin, alice, bob)
    };
    let config = || Some(FaceConfig::new(url.clone()));
    let (state, app) = open(&root, config(), None);
    let put = |app: Router, token: String, name: &'static str, bytes: Vec<u8>| async move {
        let uri = format!("/v1/objects/{name}");
        let (status, _) = call(&app, "PUT", &uri, &token, bytes).await;
        assert_eq!(status, StatusCode::CREATED, "{name}");
    };
    // Mum is around 20 degrees, Dad around 110, a stranger at 230.
    put(app.clone(), alice.clone(), "mum.png", portrait(10, 0)).await;
    put(app.clone(), alice.clone(), "beach.png", portrait(30, 0)).await;
    put(app.clone(), alice.clone(), "both.png", portrait(20, 110)).await;
    put(app.clone(), alice.clone(), "stranger.png", portrait(230, 0)).await;
    put(app.clone(), bob.clone(), "shared.png", portrait(30, 0)).await;

    let name =
        |name: &str, photo: &str, at: [f32; 4]| json!({"name": name, "photo": photo, "box": at});
    let mum = name(" Mum ", "mum.png", LEFT);
    let (status, body) = send(&app, "POST", "/v1/people", &alice, mum.clone()).await;
    assert_eq!(
        (status, &body["kind"]),
        (409, &json!("photo_not_scanned")),
        "{body}"
    );
    assert_eq!(scan(&app, &admin).await.0, StatusCode::OK);

    // Naming one face finds the others at once.
    let (status, body) = send(&app, "POST", "/v1/people", &alice, mum).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        (&body["name"], &body["photo_count"]),
        (&json!("Mum"), &json!(3))
    );
    let mum_id = body["id"].as_str().unwrap().to_string();
    assert_eq!(who(&app, &alice, "mum.png").await, ["Mum!"]);
    assert_eq!(who(&app, &alice, "beach.png").await, ["Mum"]);
    assert_eq!(who(&app, &alice, "both.png").await, ["Mum", "?"]);
    let dad = name("Dad", "both.png", RIGHT);
    assert_eq!(send(&app, "POST", "/v1/people", &alice, dad).await.0, 200);
    assert_eq!(who(&app, &alice, "both.png").await, ["Mum", "Dad!"]);

    // The library can be narrowed to a person, page by page and together with
    // the other filters.
    let both = ["beach.png", "both.png", "mum.png"];
    for query in ["", "&limit=1", "&limit=2", "&kind=photo"] {
        assert_eq!(photos_of(&app, &alice, &mum_id, query).await, both);
    }
    let taken = |angles: (u8, u8), year: u32| {
        let hash = lg_core::Blake3::of(&portrait(angles.0, angles.1));
        (hash, Some(format!("{year}-01-01T00:00:00")))
    };
    let dates = [
        taken((10, 0), 2003),
        taken((30, 0), 2001),
        taken((20, 110), 2002),
    ];
    state.engine().lock().put_photo_dates(&dates).unwrap();
    for query in [
        "&sort=newest",
        "&sort=newest&limit=1",
        "&sort=newest&limit=2",
    ] {
        assert_eq!(
            photos_of(&app, &alice, &mum_id, query).await,
            ["mum.png", "both.png", "beach.png"]
        );
    }
    assert_eq!(
        photos_of(&app, &alice, &mum_id, "&q=BE").await,
        ["beach.png"]
    );
    assert_eq!(
        photos_of(&app, &alice, &mum_id, "&prefix=m").await,
        ["mum.png"]
    );
    assert!(photos_of(&app, &alice, &mum_id, "&kind=video")
        .await
        .is_empty());
    let list = format!("/v1/objects?person={mum_id}");
    for (token, uri, expected) in [
        (&bob, list.as_str(), 404),
        (&alice, "/v1/objects?person=nobody", 404),
        (&admin, list.as_str(), 403),
    ] {
        let (status, body) = call(&app, "GET", uri, token, vec![]).await;
        assert_eq!(status.as_u16(), expected, "{uri}: {body}");
    }
    // Her cover is the photo the user confirmed.
    let (_, body) = call(&app, "GET", "/v1/people", &alice, vec![]).await;
    assert_eq!(body["active"], true);
    assert_eq!(body["people"][1]["cover"]["photo"], "mum.png");
    let left = body["people"][1]["cover"]["box"][0].as_f64().unwrap();
    assert!((left - LEFT[0] as f64).abs() < 0.01, "{body}");

    // Bob holds the same bytes but none of Alice's people, and cannot reach them.
    assert_eq!(who(&app, &bob, "shared.png").await, ["?"]);
    assert_eq!(people(&app, &bob).await, []);
    let mum_uri = format!("/v1/people/{mum_id}");
    for (method, uri, body, expected) in [
        ("PATCH", mum_uri.clone(), json!({"name": "X"}), 404),
        ("DELETE", mum_uri.clone(), json!({}), 404),
        (
            "POST",
            format!("{mum_uri}/confirm"),
            json!({"photo": "shared.png", "box": LEFT}),
            404,
        ),
        ("POST", "/v1/people".into(), name("X", "mum.png", LEFT), 404),
        (
            "POST",
            "/v1/people".into(),
            name("X", "shared.png", RIGHT),
            404,
        ),
        (
            "POST",
            "/v1/people".into(),
            name(" ", "shared.png", LEFT),
            400,
        ),
    ] {
        let (status, body) = send(&app, method, &uri, &bob, body).await;
        assert_eq!(status, expected, "{method} {uri}: {body}");
    }
    // A token without an account has nobody to own the people.
    let (status, _) = call(&app, "GET", "/v1/people", &admin, vec![]).await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // Corrections, and an existing name in another case adds a face to it.
    let beach = json!({"photo": "beach.png", "box": LEFT});
    let (_, body) = send(&app, "POST", &format!("{mum_uri}/reject"), &alice, beach).await;
    assert_eq!(body["photo_count"], 2, "{body}");
    assert_eq!(who(&app, &alice, "beach.png").await, ["?"]);
    assert_eq!(
        photos_of(&app, &alice, &mum_id, "").await,
        ["both.png", "mum.png"]
    );
    let again = name("mUM", "stranger.png", LEFT);
    let (_, body) = send(&app, "POST", "/v1/people", &alice, again).await;
    assert_eq!(
        (&body["id"], &body["name"]),
        (&json!(mum_id), &json!("Mum"))
    );
    let not_mum = json!({"photo": "stranger.png", "box": LEFT});
    send(&app, "POST", &format!("{mum_uri}/reject"), &alice, not_mum).await;
    let (status, _) = send(&app, "PATCH", &mum_uri, &alice, json!({"name": "dad"})).await;
    assert_eq!(status, 409);
    let (status, _) = send(&app, "PATCH", &mum_uri, &alice, json!({"name": "Mama"})).await;
    assert_eq!(status, 200);

    // A photo added later is recognized by the scanner.
    put(app.clone(), alice.clone(), "later.png", portrait(15, 100)).await;
    scan(&app, &admin).await;
    assert_eq!(who(&app, &alice, "later.png").await, ["Mama", "Dad"]);
    let expected = [row("Dad", 2, false), row("Mama", 3, false)];
    assert_eq!(people(&app, &alice).await, expected);

    // An edit that was committed but never matched, as after a crash, is
    // finished by the next pass.
    {
        let reader = state.reader();
        let (key, value) = reader
            .config_prefix("people/")
            .unwrap()
            .into_iter()
            .find(|(_, value)| value.contains("Dad"))
            .unwrap();
        state.engine().lock().set_config(&key, "").unwrap();
        assert_eq!(who(&app, &alice, "both.png").await, ["Mama", "?"]);
        scan(&app, &admin).await;
        assert_eq!(people(&app, &alice).await, [row("Mama", 3, false)]);
        state.engine().lock().set_config(&key, &value).unwrap();
        scan(&app, &admin).await;
        assert_eq!(people(&app, &alice).await, expected);
    }

    // The delete test, and a full rescan: names and corrections all come back.
    drop((state, app));
    wipe_index(&root);
    let (state, app) = open(&root, config(), None);
    assert_eq!(
        people(&app, &alice).await,
        [row("Dad", 0, true), row("Mama", 0, true)]
    );
    scan(&app, &admin).await;
    assert_eq!(people(&app, &alice).await, expected);
    assert_eq!(who(&app, &alice, "beach.png").await, ["?"]);
    assert_eq!(who(&app, &alice, "stranger.png").await, ["?"]);
    let clear = json!({"clear": true, "sync_batch": 16});
    send(&app, "POST", "/v1/faces/rescan", &admin, clear).await;
    assert_eq!(people(&app, &alice).await, expected);

    // Deleting the only confirmed photo keeps what was found, and says that
    // new photos need another face.
    call(&app, "DELETE", "/v1/objects/mum.png", &alice, vec![]).await;
    lg_daemon::faces::prune(&state).unwrap();
    put(app.clone(), alice.clone(), "newest.png", portrait(12, 0)).await;
    scan(&app, &admin).await;
    assert_eq!(
        people(&app, &alice).await,
        [row("Dad", 2, false), row("Mama", 2, true)]
    );
    assert_eq!(who(&app, &alice, "newest.png").await, ["?"]);
    let newest = json!({"photo": "newest.png", "box": LEFT});
    let (_, body) = send(&app, "POST", &format!("{mum_uri}/confirm"), &alice, newest).await;
    assert_eq!(
        (&body["photo_count"], &body["needs_face"]),
        (&json!(3), &json!(false))
    );

    // Replicas refuse edits.
    drop((state, app));
    {
        let (engine, _) = Engine::open(&root, PlatformDurability, EngineConfig::default()).unwrap();
        let tokens = TokenStore::load(&engine).unwrap();
        let replica = DaemonConfig {
            accept_sync_replication: true,
            ..DaemonConfig::default()
        };
        let app = router(AppState::new(engine, tokens, replica));
        let (status, body) = send(&app, "DELETE", &mum_uri, &alice, json!({})).await;
        assert_eq!(
            (status, &body["kind"]),
            (403, &json!("read_only_replica")),
            "{body}"
        );
    }

    // Names can be read and removed without a face server, and stay removed.
    let (state, app) = open(&root, None, None);
    let (_, body) = call(&app, "GET", "/v1/people", &alice, vec![]).await;
    assert_eq!(
        (&body["active"], &body["people"][0]["cover"]),
        (&json!(false), &Value::Null)
    );
    let (status, _) = call(&app, "GET", &list, &alice, vec![]).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        people(&app, &alice).await,
        [row("Dad", 0, false), row("Mama", 0, false)]
    );
    assert_eq!(
        send(&app, "DELETE", &mum_uri, &alice, json!({})).await.0,
        204
    );
    assert_eq!(
        send(&app, "DELETE", &mum_uri, &alice, json!({})).await.0,
        404
    );
    let owner = state
        .reader()
        .config_prefix("people/")
        .unwrap()
        .into_iter()
        .find_map(|(key, _)| Some(format!("users/{}/", key.split('/').nth(1)?)))
        .unwrap();
    let left = state
        .reader()
        .matched_people(&owner, "yunet-sface")
        .unwrap();
    assert_eq!(left.len(), 1, "Mama's derived data is gone too");
    drop((state, app));
    wipe_index(&root);
    let (_state, app) = open(&root, config(), None);
    scan(&app, &admin).await;
    assert_eq!(people(&app, &alice).await, [row("Dad", 2, false)]);
    assert_eq!(who(&app, &alice, "both.png").await, ["?", "Dad!"]);
}

/// Phones store portrait photos sideways plus an orientation tag. Face boxes
/// refer to the upright photo, so a thumbnail must be upright too.
#[tokio::test]
async fn thumbnails_are_upright() {
    let tmp = tempfile::tempdir().unwrap();
    init(tmp.path()).unwrap();
    let token = {
        let (mut engine, _) =
            Engine::open(tmp.path(), PlatformDurability, EngineConfig::default()).unwrap();
        mint(&mut engine, "admin").unwrap().secret
    };
    let (_state, app) = open(tmp.path(), None, None);

    // Red on the left and blue on the right, tagged "rotate 90 degrees clockwise".
    let stored = image::RgbImage::from_fn(64, 32, |x, _| {
        image::Rgb(if x < 32 { [255, 0, 0] } else { [0, 0, 255] })
    });
    let mut jpeg = Cursor::new(Vec::new());
    stored
        .write_to(&mut jpeg, image::ImageFormat::Jpeg)
        .unwrap();
    let mut jpeg = jpeg.into_inner();
    let tag =
        b"\xff\xe1\0\x22Exif\0\0MM\0\x2a\0\0\0\x08\0\x01\x01\x12\0\x03\0\0\0\x01\0\x06\0\0\0\0\0\0";
    jpeg.splice(2..2, tag.iter().copied());
    let (status, _) = call(&app, "PUT", "/v1/objects/tall.jpg", &token, jpeg).await;
    assert_eq!(status, StatusCode::CREATED);

    let request = Request::builder()
        .uri("/v1/thumbnails/tall.jpg")
        .header("Authorization", format!("Bearer {token}"))
        .body(Body::empty())
        .unwrap();
    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
        .await
        .unwrap();
    let thumbnail = image::load_from_memory(&bytes).unwrap().to_rgb8();
    assert!(thumbnail.height() > thumbnail.width());
    let (x, bottom) = (thumbnail.width() / 2, thumbnail.height() - 4);
    assert!(thumbnail.get_pixel(x, 3)[0] > 200, "red on top");
    assert!(
        thumbnail.get_pixel(x, bottom)[2] > 200,
        "blue at the bottom"
    );
}

/// A photo removed for good used to live on as its thumbnail.
#[tokio::test]
async fn thumbnails_go_with_the_last_copy_of_their_photo() {
    let tmp = tempfile::tempdir().unwrap();
    init(tmp.path()).unwrap();
    let token = {
        let (mut engine, _) =
            Engine::open(tmp.path(), PlatformDurability, EngineConfig::default()).unwrap();
        mint(&mut engine, "admin").unwrap().secret
    };
    let (state, app) = open(tmp.path(), None, None);
    let files = || {
        std::fs::read_dir(tmp.path().join("cache/thumbnails"))
            .unwrap()
            .count()
    };
    for (name, rgb) in [("a.png", RED), ("copy.png", RED), ("b.png", BLUE)] {
        call(
            &app,
            "PUT",
            &format!("/v1/objects/{name}"),
            &token,
            png(rgb),
        )
        .await;
        let (status, _) = call(
            &app,
            "GET",
            &format!("/v1/thumbnails/{name}"),
            &token,
            vec![],
        )
        .await;
        assert_eq!(status, StatusCode::OK);
    }
    assert_eq!(files(), 2);
    for name in ["a.png", "b.png"] {
        state.engine().lock().delete(name).unwrap();
    }
    assert_eq!(lg_daemon::thumbnails::prune(&state).unwrap(), 0, "in Trash");
    for name in ["a.png", "b.png"] {
        state.engine().lock().purge_with_lsn(name).unwrap();
    }
    assert_eq!(lg_daemon::thumbnails::prune(&state).unwrap(), 1);
    assert_eq!(files(), 1, "one copy is left");

    // A photo in a format that cannot be read is not a damaged one.
    let heic = b"\0\0\0\x18ftypheic\0\0\0\0mif1heic".to_vec();
    call(&app, "PUT", "/v1/objects/phone.heic", &token, heic).await;
    let (status, body) = call(&app, "GET", "/v1/thumbnails/phone.heic", &token, vec![]).await;
    assert_eq!(status, StatusCode::UNSUPPORTED_MEDIA_TYPE);
    assert_eq!(body["kind"], "thumbnail_unavailable");
}

/// Photos must be small to load. Only an image that is really see-through needs
/// the much larger lossless format; many opaque PNGs have an alpha channel too.
#[tokio::test]
async fn thumbnails_are_jpeg_unless_the_image_is_transparent() {
    let tmp = tempfile::tempdir().unwrap();
    init(tmp.path()).unwrap();
    let token = {
        let (mut engine, _) =
            Engine::open(tmp.path(), PlatformDurability, EngineConfig::default()).unwrap();
        mint(&mut engine, "admin").unwrap().secret
    };
    // Generated by the first node, then read from the disk cache by the second.
    for generated in [true, false] {
        let (state, app) = open(tmp.path(), None, None);
        for (name, alpha, expected) in [
            ("opaque.png", 255, "image/jpeg"),
            ("clear.png", 0, "image/webp"),
        ] {
            if generated {
                let img = image::RgbaImage::from_fn(400, 200, |x, y| {
                    image::Rgba([x as u8, y as u8, 90, if x < 200 { 255 } else { alpha }])
                });
                let mut png = Cursor::new(Vec::new());
                img.write_to(&mut png, image::ImageFormat::Png).unwrap();
                let uri = format!("/v1/objects/{name}");
                let (status, _) = call(&app, "PUT", &uri, &token, png.into_inner()).await;
                assert_eq!(status, StatusCode::CREATED);
            }
            let request = Request::builder()
                .uri(format!("/v1/thumbnails/{name}"))
                .header("Authorization", format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap();
            let response = app.clone().oneshot(request).await.unwrap();
            assert_eq!(response.headers()["content-type"], expected, "{name}");
            let body = axum::body::to_bytes(response.into_body(), 1 << 20).await;
            let thumbnail = image::load_from_memory(&body.unwrap()).unwrap().to_rgba8();
            assert_eq!(thumbnail.dimensions(), (320, 160));
            assert_eq!(thumbnail.get_pixel(300, 80)[3], alpha, "{name}");
        }
        drop((state, app));
    }
}
