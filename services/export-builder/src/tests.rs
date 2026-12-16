//! The export API, driven through the real router against a real Postgres (see
//! the gateway's tests for how to run them).

use std::sync::Arc;
use std::time::{Duration, SystemTime};

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::Router;
use http_body_util::BodyExt;
use serde_json::{json, Value};
use sqlx::PgPool;
use tempfile::TempDir;
use tower::ServiceExt;
use uuid::Uuid;

use bvault_core::{BeatGrid, FileType, TrackAnalysis, Waveform};
use bvault_hash::Checksum;
use bvault_meta::Meta;
use bvault_store::{ArtifactStore, RawStore};

use crate::config::Config;
use crate::routes::build_router;
use crate::staging;
use crate::state::AppState;

const A: &str = "aaaaaaaaaaaaaaaa";
const B: &str = "bbbbbbbbbbbbbbbb";
const C: &str = "cccccccccccccccc";
const PDB: &str = "PIONEER/rekordbox/export.pdb";
const DAY: Duration = Duration::from_secs(86_400);

struct Server {
    app: Router,
    state: AppState,
    _stores: TempDir,
}

struct User {
    id: Uuid,
    token: String,
}

impl Server {
    fn new(pool: PgPool) -> Self {
        let stores = TempDir::new().unwrap();
        let dir = |name: &str| {
            let dir = stores.path().join(name);
            std::fs::create_dir_all(&dir).unwrap();
            dir
        };
        let (raw, artifacts, staging_root) = (dir("raw"), dir("artifacts"), dir("staging"));
        let state = AppState {
            meta: Meta::new(pool),
            artifacts: ArtifactStore::new(&artifacts),
            raw: RawStore::new(&raw),
            config: Arc::new(Config {
                database_url: String::new(),
                bind_addr: String::new(),
                raw_store_root: raw,
                artifact_store_root: artifacts,
                staging_root,
                db_max_connections: 5,
                export_ttl: DAY,
                session_ttl: DAY,
            }),
            builds: Default::default(),
        };
        Self {
            app: build_router(state.clone()),
            state,
            _stores: stores,
        }
    }

    async fn user(&self, name: &str) -> User {
        let meta = &self.state.meta;
        let id = meta.create_user(name, "unused").await.unwrap();
        let token = format!("token-of-{name}");
        let expires = chrono::Utc::now() + chrono::Duration::days(1);
        meta.create_session(&bvault_auth::hash_token(&token), id, expires, None)
            .await
            .unwrap();
        User { id, token }
    }

    async fn track(&self, user: &User, hash: &str, analyzed: bool) {
        let location = self.state.raw.write(hash, "mp3", hash.as_bytes()).unwrap();
        self.state
            .meta
            .upsert_track(user.id, hash, &location, Some(hash), None)
            .await
            .unwrap();
        if analyzed {
            let json = serde_json::to_vec(&analysis(hash)).unwrap();
            let files: [(&str, &[u8]); 1] = [("analysis.json", &json)];
            self.state.artifacts.put(hash, &files).unwrap();
        }
    }

    async fn send(
        &self,
        user: &User,
        method: &str,
        path: &str,
        body: impl Into<Body>,
    ) -> (StatusCode, Vec<u8>) {
        let request = Request::builder()
            .method(method)
            .uri(path)
            .header("authorization", format!("Bearer {}", user.token))
            .header("content-type", "application/json")
            .body(body.into())
            .unwrap();
        let response = self.app.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        (status, bytes.to_vec())
    }

    async fn export(&self, user: &User, body: &Value) -> (StatusCode, Value) {
        let (status, bytes) = self.send(user, "POST", "/exports", body.to_string()).await;
        (status, serde_json::from_slice(&bytes).unwrap())
    }

    /// A file of an export, as the client downloads it.
    async fn file(&self, user: &User, export: &Value, path: &str) -> (StatusCode, Vec<u8>) {
        let id = export["export_id"].as_str().unwrap();
        self.send(user, "GET", &format!("/exports/{id}/files/{path}"), "")
            .await
    }

    async fn inspect(&self, user: &User, pdb: Vec<u8>) -> (StatusCode, Value) {
        let (status, bytes) = self.send(user, "POST", "/exports/inspect", pdb).await;
        (status, serde_json::from_slice(&bytes).unwrap())
    }
}

fn analysis(hash: &str) -> TrackAnalysis {
    TrackAnalysis {
        id: 0,
        file_path: String::new(),
        title: format!("Title of {hash}"),
        artist: String::new(),
        album: None,
        genre: None,
        label: None,
        duration_secs: 10.0,
        sample_rate: 44100,
        bit_depth: 16,
        bitrate: 320,
        bpm: 128.0,
        key: None,
        beat_grid: BeatGrid::constant_tempo(128.0, 0.0, 10_000.0),
        waveform: Waveform::default(),
        cue_points: Vec::new(),
        file_size: 16,
        file_hash: 1,
        year: None,
        comment: None,
        track_number: None,
        file_type: FileType::Mp3,
        quality: None,
    }
}

#[sqlx::test(migrations = "../gateway/migrations")]
#[ignore = "needs Postgres (DATABASE_URL)"]
async fn the_usb_gets_exactly_the_content_asked_for(pool: PgPool) {
    let server = Server::new(pool);
    let ana = server.user("ana").await;
    for hash in [A, B, C] {
        server.track(&ana, hash, true).await;
    }

    // `B` was on the stick as 7; playlists keep the order given, once each.
    let body = json!({
        "playlists": [
            {"name": "Warm up", "hashes": [C, A, C], "source_id": Uuid::new_v4()},
            {"name": "Peak", "hashes": [B]},
        ],
        "track_ids": {B: 7},
    });
    let (status, export) = server.export(&ana, &body).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(export["track_ids"], json!({A: 8, B: 7, C: 9}));
    assert_eq!(export["skipped"], json!([]));

    // And reading the resulting database says the same.
    let (status, pdb) = server.file(&ana, &export, PDB).await;
    assert_eq!(status, StatusCode::OK);
    let (status, content) = server.inspect(&ana, pdb).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        content["playlists"],
        json!([
            {"id": 1, "name": "Peak", "track_ids": [7]},
            {"id": 2, "name": "Warm up", "track_ids": [9, 8]},
        ])
    );
    let track = &content["tracks"][0];
    assert_eq!((&track["id"], &track["hash"]), (&json!(7), &json!(B)));
    assert_eq!(track["path"], format!("/Contents/{B}.mp3"));
    assert_eq!(track["title"], format!("Title of {B}"));
    assert_eq!(
        track["analyze_path"],
        "/PIONEER/USBANLZ/P000/00000007/ANLZ0000.DAT"
    );
}

/// What rekordbox leaves on a stick: its own paths, and analyses BeatVault didn't make.
fn rekordbox_stick() -> Vec<u8> {
    let mut pdb = bvault_core::PdbBuilder::new();
    for id in [3, 4] {
        let mut t = analysis(&format!("{id:016x}"));
        t.id = id;
        t.file_path = format!("/Contents/Someone/Album/{id}.mp3");
        t.title = format!("Rekordbox {id}");
        pdb.add_track_with_artwork(
            &t,
            &format!("PIONEER/USBANLZ/P040/0001C81{id}/ANLZ0000.DAT"),
            Some("/PIONEER/Artwork/00001/a1.jpg"),
        );
    }
    pdb.add_playlist(1, 0, "Rekordbox", vec![3, 4]);
    pdb.build().unwrap()
}

#[sqlx::test(migrations = "../gateway/migrations")]
#[ignore = "needs Postgres (DATABASE_URL)"]
async fn tracks_another_program_put_on_the_stick_stay(pool: PgPool) {
    use base64::prelude::{Engine, BASE64_STANDARD};
    let server = Server::new(pool);
    let ana = server.user("ana").await;
    server.track(&ana, A, true).await;
    let stick = BASE64_STANDARD.encode(rekordbox_stick());

    // One of hers goes into rekordbox's playlist, between its two.
    let body = json!({
        "playlists": [{"name": "Rekordbox", "hashes": ["kept:4", A, "kept:3"]}],
        "keep": [3, 4],
        "stick_pdb": stick,
        "track_ids": {"kept:3": 3, "kept:4": 4},
    });
    let (status, export) = server.export(&ana, &body).await;
    assert_eq!(status, StatusCode::OK, "{export}");
    assert_eq!(export["track_ids"], json!({A: 5}));
    // Their files are already there: nothing of theirs to copy.
    let paths: Vec<&str> = export["manifest"]["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["usb_path"].as_str().unwrap())
        .collect();
    assert!(
        !paths
            .iter()
            .any(|p| p.contains("Someone") || p.contains("P040")),
        "{paths:?}"
    );
    // Nor its DJ profile and player settings.
    assert!(
        !paths
            .iter()
            .any(|p| p.ends_with("djprofile.nxs") || p.ends_with("DEVSETTING.DAT")),
        "{paths:?}"
    );

    let (_, pdb) = server.file(&ana, &export, PDB).await;
    let (_, content) = server.inspect(&ana, pdb).await;
    assert_eq!(
        content["playlists"],
        json!([{"id": 1, "name": "Rekordbox", "track_ids": [4, 5, 3]}])
    );
    let kept = &content["tracks"][0];
    assert_eq!((&kept["id"], &kept["hash"]), (&json!(3), &Value::Null));
    assert_eq!(kept["title"], "Rekordbox 3");
    assert_eq!(
        kept["analyze_path"],
        "/PIONEER/USBANLZ/P040/0001C813/ANLZ0000.DAT"
    );
    assert_eq!(kept["artwork"], "/PIONEER/Artwork/00001/a1.jpg");

    // Keeping is explicit, and only of what the stick has.
    for wrong in [
        json!({"playlists": [{"name": "R", "hashes": ["kept:3"]}], "keep": [4], "stick_pdb": stick}),
        json!({"playlists": [{"name": "R", "hashes": ["kept:3"]}], "keep": [3]}),
        json!({"playlists": [{"name": "R", "hashes": ["kept:3"]}], "keep": [3, 99], "stick_pdb": stick}),
    ] {
        let (status, _) = server.export(&ana, &wrong).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{wrong}");
    }
}

#[sqlx::test(migrations = "../gateway/migrations")]
#[ignore = "needs Postgres (DATABASE_URL)"]
async fn every_file_downloads_as_the_manifest_says(pool: PgPool) {
    let server = Server::new(pool);
    let ana = server.user("ana").await;
    server.track(&ana, A, true).await;
    let body = json!({"playlists": [{"name": "One", "hashes": [A]}]});
    let (_, export) = server.export(&ana, &body).await;

    let entries = export["manifest"]["entries"].as_array().unwrap();
    assert_eq!(entries.len(), 1 + 3 + 5);
    for entry in entries {
        let path = entry["usb_path"].as_str().unwrap();
        let (status, bytes) = server.file(&ana, &export, path).await;
        assert_eq!(status, StatusCode::OK, "{path}");
        assert_eq!(entry["size"], bytes.len(), "{path}");
        match entry["source"]["kind"].as_str().unwrap() {
            "raw" => assert_eq!(bytes, A.as_bytes()),
            _ => assert_eq!(entry["source"]["hash"], Checksum::of(&bytes), "{path}"),
        }
    }
}

#[sqlx::test(migrations = "../gateway/migrations")]
#[ignore = "needs Postgres (DATABASE_URL)"]
async fn says_which_tracks_are_left_out_and_why(pool: PgPool) {
    let server = Server::new(pool);
    let (ana, eva) = (server.user("ana").await, server.user("eva").await);
    server.track(&ana, A, true).await;
    server.track(&ana, B, false).await;
    server.track(&eva, C, true).await;

    let body = json!({"playlists": [{"name": "All", "hashes": [A, B, C]}]});
    let (status, export) = server.export(&ana, &body).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(export["track_ids"], json!({A: 1}));
    assert_eq!(
        export["skipped"],
        json!([
            {"hash": B, "reason": "not_analyzed"},
            {"hash": C, "reason": "not_in_library"},
        ])
    );

    let only_others = json!({"playlists": [{"name": "All", "hashes": [C]}]});
    let (status, _) = server.export(&ana, &only_others).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[sqlx::test(migrations = "../gateway/migrations")]
#[ignore = "needs Postgres (DATABASE_URL)"]
async fn the_cli_still_exports_by_playlist_id(pool: PgPool) {
    let server = Server::new(pool);
    let ana = server.user("ana").await;
    server.track(&ana, A, true).await;
    server.track(&ana, B, false).await;
    let hashes = [A.to_string(), B.to_string()];
    let meta = &server.state.meta;
    let playlist = meta
        .create_playlist(ana.id, "Friday", None, &hashes)
        .await
        .unwrap();

    let body = json!({"playlist_ids": [playlist, playlist]});
    let (status, export) = server.export(&ana, &body).await;
    assert_eq!(status, StatusCode::OK);
    let (_, pdb) = server.file(&ana, &export, PDB).await;
    let (_, content) = server.inspect(&ana, pdb).await;
    assert_eq!(
        content["playlists"],
        json!([{"id": 1, "name": "Friday", "track_ids": [1]}])
    );
}

#[sqlx::test(migrations = "../gateway/migrations")]
#[ignore = "needs Postgres (DATABASE_URL)"]
async fn refuses_requests_that_make_no_sense(pool: PgPool) {
    let server = Server::new(pool);
    let ana = server.user("ana").await;
    for hash in [A, B] {
        server.track(&ana, hash, true).await;
    }
    let one = json!({"name": "One", "hashes": [A, B]});
    for body in [
        json!({}),
        json!({"playlist_ids": []}),
        json!({"playlists": []}),
        json!({"playlist_ids": [Uuid::new_v4()], "playlists": [one]}),
        json!({"playlists": [{"name": "  ", "hashes": [A]}]}),
        json!({"playlists": [one, {"name": "One ", "hashes": [B]}]}),
        json!({"playlists": [one], "track_ids": {A: 3, B: 3}}),
        json!({"playlists": [one], "track_ids": {A: 0}}),
    ] {
        let (status, answer) = server.export(&ana, &body).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert!(answer["error"].is_string());
    }
    let staged = std::fs::read_dir(&server.state.config.staging_root).unwrap();
    assert_eq!(staged.count(), 0, "something was left behind");
}

#[sqlx::test(migrations = "../gateway/migrations")]
#[ignore = "needs Postgres (DATABASE_URL)"]
async fn a_usb_only_reveals_the_tracks_of_whoever_asks(pool: PgPool) {
    let server = Server::new(pool);
    let (ana, eva) = (server.user("ana").await, server.user("eva").await);
    server.track(&ana, A, true).await;
    let body = json!({"playlists": [{"name": "One", "hashes": [A]}]});
    let (_, export) = server.export(&ana, &body).await;
    let (_, pdb) = server.file(&ana, &export, PDB).await;

    let (status, content) = server.inspect(&eva, pdb).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(content["tracks"][0]["hash"], Value::Null);

    // Nor can she reach the export itself.
    let (status, _) = server.file(&eva, &export, PDB).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[sqlx::test(migrations = "../gateway/migrations")]
#[ignore = "needs Postgres (DATABASE_URL)"]
async fn explains_why_a_usb_cannot_be_read(pool: PgPool) {
    let server = Server::new(pool);
    let ana = server.user("ana").await;
    for (body, expected) in [
        (b"not a database".to_vec(), StatusCode::BAD_REQUEST),
        (vec![0; 33 * 1024 * 1024], StatusCode::PAYLOAD_TOO_LARGE),
    ] {
        let (status, answer) = server.inspect(&ana, body).await;
        assert_eq!(status, expected);
        assert!(answer["error"].is_string());
    }
}

#[sqlx::test(migrations = "../gateway/migrations")]
#[ignore = "needs Postgres (DATABASE_URL)"]
async fn exports_expire_by_disuse(pool: PgPool) {
    let server = Server::new(pool);
    let ana = server.user("ana").await;
    server.track(&ana, A, true).await;
    let body = json!({"playlists": [{"name": "One", "hashes": [A]}]});
    let root = &server.state.config.staging_root;

    // Three exports from two days ago; since then, two have been used.
    let mut exports = Vec::new();
    for _ in 0..3 {
        let (_, export) = server.export(&ana, &body).await;
        let id = export["export_id"].as_str().unwrap().to_string();
        let owner = std::fs::File::options()
            .write(true)
            .open(root.join(&id).join(staging::OWNER))
            .unwrap();
        owner.set_modified(SystemTime::now() - 2 * DAY).unwrap();
        exports.push((id, export));
    }
    server.file(&ana, &exports[0].1, PDB).await;
    let manifest = format!("/exports/{}/manifest", exports[1].0);
    server.send(&ana, "GET", &manifest, "").await;
    staging::sweep(root, DAY).await.unwrap();

    let left: Vec<bool> = exports
        .iter()
        .map(|(id, _)| root.join(id).exists())
        .collect();
    assert_eq!(left, [true, true, false]);
}

#[sqlx::test(migrations = "../gateway/migrations")]
#[ignore = "needs Postgres (DATABASE_URL)"]
async fn a_big_export_is_prepared_while_the_client_asks(pool: PgPool) {
    let server = Server::new(pool);
    let (ana, eva) = (server.user("ana").await, server.user("eva").await);
    server.track(&ana, A, true).await;
    server.track(&ana, B, true).await;

    let body = json!({
        "playlists": [{"name": "One", "hashes": [A, B, C]}],
        "track_ids": {A: 4},
        "background": true,
    });
    let (status, accepted) = server.export(&ana, &body).await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let path = format!("/exports/{}", accepted["export_id"].as_str().unwrap());
    let ask = async |user| {
        let (status, bytes) = server.send(user, "GET", &path, "").await;
        (status, serde_json::from_slice::<Value>(&bytes).unwrap())
    };

    // Nothing has run yet: this test has a single thread, and it hasn't let go.
    let (_, first) = ask(&ana).await;
    assert_eq!(first["state"], "building");
    assert_eq!(first["total"], 2);
    assert_eq!(ask(&eva).await.0, StatusCode::NOT_FOUND);

    let export = loop {
        let (status, answer) = ask(&ana).await;
        assert_eq!(status, StatusCode::OK);
        if answer["state"] != "building" {
            break answer;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    };
    assert_eq!(export["state"], "ready");
    assert_eq!(export["export_id"], accepted["export_id"]);
    assert_eq!(export["track_ids"], json!({A: 4, B: 5}));
    assert_eq!(export["skipped"][0]["hash"], C);
    assert_eq!(ask(&eva).await.0, StatusCode::NOT_FOUND);
    let (status, _) = server.file(&ana, &export, PDB).await;
    assert_eq!(status, StatusCode::OK);

    // Nonsense is still refused on the spot.
    let (status, _) = server
        .export(&ana, &json!({"playlists": [], "background": true}))
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[sqlx::test(migrations = "../gateway/migrations")]
#[ignore = "needs Postgres (DATABASE_URL)"]
async fn a_failed_background_export_says_so(pool: PgPool) {
    let server = Server::new(pool);
    let ana = server.user("ana").await;
    server.track(&ana, A, false).await;
    let files: [(&str, &[u8]); 1] = [("analysis.json", b"broken")];
    server.state.artifacts.put(A, &files).unwrap();

    let body = json!({"playlists": [{"name": "One", "hashes": [A]}], "background": true});
    let (_, accepted) = server.export(&ana, &body).await;
    let path = format!("/exports/{}", accepted["export_id"].as_str().unwrap());
    loop {
        let (_, bytes) = server.send(&ana, "GET", &path, "").await;
        let answer: Value = serde_json::from_slice(&bytes).unwrap();
        if answer["state"] != "building" {
            assert_eq!(answer, json!({"state": "failed"}));
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let staged = std::fs::read_dir(&server.state.config.staging_root).unwrap();
    assert_eq!(staged.count(), 0, "something was left behind");
}
