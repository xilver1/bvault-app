//! The endpoints the Android app is built on, driven through the
//! real router against a real Postgres. `#[sqlx::test]` gives every test its own
//! freshly migrated database, so they need a server to create it on:
//!
//! ```text
//! DATABASE_URL=postgres://postgres:postgres@localhost:5432/postgres \
//!     cargo test -p bvault-gateway -- --ignored
//! ```

use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, Response, StatusCode};
use axum::{Json, Router};
use http_body_util::BodyExt;
use serde_json::{json, Value};
use sqlx::PgPool;
use tempfile::TempDir;
use tower::ServiceExt;
use uuid::Uuid;

use bvault_jobs::{JobKind, JobStatus, Queue};
use bvault_meta::Meta;
use bvault_store::{ArtifactStore, RawStore};

use crate::config::Config;
use crate::routes::build_router;
use crate::state::AppState;

const KEY: &str = "test-internal-key";

struct Server {
    app: Router,
    state: AppState,
    pool: PgPool,
    _stores: TempDir,
}

impl Server {
    fn new(pool: PgPool) -> Self {
        Self::with_youtube(pool, "http://unused.invalid")
    }

    fn with_youtube(pool: PgPool, yt_dlp_service_url: &str) -> Self {
        let stores = TempDir::new().unwrap();
        let (raw, artifacts) = (stores.path().join("raw"), stores.path().join("artifacts"));
        std::fs::create_dir_all(&raw).unwrap();
        let state = AppState {
            meta: Meta::new(pool.clone()),
            queue: Queue::from_pool(pool.clone()),
            artifacts: ArtifactStore::new(&artifacts),
            raw: RawStore::new(&raw),
            config: Arc::new(Config {
                database_url: String::new(),
                bind_addr: String::new(),
                raw_store_root: raw,
                artifact_store_root: artifacts,
                db_max_connections: 5,
                analysis_max_attempts: 1,
                session_ttl: Duration::from_secs(60),
                yt_dlp_service_url: Some(yt_dlp_service_url.into()),
                soulseek_enabled: true,
                internal_api_key: Some(KEY.into()),
                cookie_encryption_key: [0; 32],
            }),
            http: reqwest::Client::new(),
        };
        Self {
            app: build_router(state.clone()),
            state,
            pool,
            _stores: stores,
        }
    }

    async fn user(&self, name: &str) -> Uuid {
        self.state.meta.create_user(name, "unused").await.unwrap()
    }

    async fn track(&self, user: Uuid, hash: &str, title: &str) {
        let location = self.state.raw.write(hash, "MP3", b"audio").unwrap();
        self.state
            .meta
            .upsert_track(user, hash, &location, Some(title), None)
            .await
            .unwrap();
    }

    /// The database's clock, which sessions expire by: Docker's may lag this machine's.
    async fn db_now(&self) -> chrono::DateTime<chrono::Utc> {
        sqlx::query_scalar("select now()")
            .fetch_one(&self.pool)
            .await
            .unwrap()
    }

    /// How many analyses are waiting for a worker.
    async fn analyses_requested(&self) -> i64 {
        let counts = self.state.queue.counts(JobKind::Analysis).await.unwrap();
        counts
            .into_iter()
            .find(|(status, _)| *status == JobStatus::Pending)
            .map_or(0, |(_, count)| count)
    }

    /// Enqueue an analysis job and leave it in `status`.
    async fn analysis_job(&self, hash: &str, status: &str) {
        let id = self
            .state
            .queue
            .enqueue(JobKind::Analysis, hash, &json!({}), 1)
            .await
            .unwrap();
        sqlx::query("update jobs set status = $1::job_status where id = $2")
            .bind(status)
            .bind(id)
            .execute(&self.pool)
            .await
            .unwrap();
    }

    async fn call(
        &self,
        user: Uuid,
        method: &str,
        path: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let request = Request::builder()
            .method(method)
            .uri(path)
            .header("x-internal-key", KEY)
            .header("x-user-id", user.to_string())
            .header("content-type", "application/json")
            .body(body.map_or_else(Body::empty, |b| Body::from(b.to_string())))
            .unwrap();
        let response = self.app.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    /// A request as a client makes it, with headers and raw bytes back.
    async fn send(&self, token: &str, request: axum::http::request::Builder) -> Response<Vec<u8>> {
        let request = request
            .header("authorization", format!("Bearer {token}"))
            .body(Body::empty())
            .unwrap();
        let (parts, body) = self
            .app
            .clone()
            .oneshot(request)
            .await
            .unwrap()
            .into_parts();
        Response::from_parts(parts, body.collect().await.unwrap().to_bytes().to_vec())
    }

    async fn send_json(&self, token: &str, method: &str, path: &str) -> (StatusCode, Value) {
        let response = self
            .send(token, Request::builder().method(method).uri(path))
            .await;
        (
            response.status(),
            serde_json::from_slice(response.body()).unwrap_or(Value::Null),
        )
    }

    /// Registers (or logs in) over HTTP; returns the token and the user.
    async fn login(&self, path: &str, name: &str, device: Value) -> (String, Uuid) {
        let body = json!({"username": name, "password": "password1", "device_name": device});
        let (status, session) = self.call(Uuid::nil(), "POST", path, Some(body)).await;
        assert_eq!(status, StatusCode::OK);
        (
            session["token"].as_str().unwrap().into(),
            session["user_id"].as_str().unwrap().parse().unwrap(),
        )
    }

    async fn get(&self, user: Uuid, path: &str) -> (StatusCode, Value) {
        self.call(user, "GET", path, None).await
    }

    async fn playlist(&self, user: Uuid, name: &str, hashes: &[&str]) -> String {
        let body = json!({ "name": name, "hashes": hashes });
        let (status, created) = self.call(user, "POST", "/playlists", Some(body)).await;
        assert_eq!(status, StatusCode::OK);
        created["id"].as_str().unwrap().to_string()
    }
}

/// What the yt-dlp service and its clients do, minus YouTube.
impl Server {
    async fn download(&self, user: Uuid, url: &str, playlist_ids: &[&str]) -> i64 {
        let body = json!({ "url": url, "title": "From the search", "playlist_ids": playlist_ids });
        let (status, accepted) = self.call(user, "POST", "/ingest/ytdlp", Some(body)).await;
        assert_eq!(status, StatusCode::OK);
        accepted["job_id"].as_i64().unwrap()
    }

    async fn report(&self, user: Uuid, job: i64, body: Value) {
        let path = format!("/internal/jobs/{job}");
        let (status, _) = self.call(user, "POST", &path, Some(body)).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
    }

    async fn downloads(&self, user: Uuid) -> Value {
        let (status, body) = self.get(user, "/ingest/ytdlp").await;
        assert_eq!(status, StatusCode::OK);
        body
    }
}

fn column<'a>(rows: &'a Value, key: &str) -> Vec<&'a str> {
    let rows = rows.as_array().unwrap();
    rows.iter().map(|r| r[key].as_str().unwrap()).collect()
}

#[sqlx::test]
#[ignore = "needs Postgres (DATABASE_URL)"]
async fn analysis_status_reflects_store_and_queue(pool: PgPool) {
    let s = Server::new(pool);
    let user = s.user("dj").await;
    for (hash, job) in [
        ("aa01", None),
        ("aa02", Some("pending")),
        ("aa03", Some("running")),
        ("aa04", Some("failed")), // will be retried
        ("aa05", Some("dead")),
        ("aa06", Some("dead")),      // but analyzed: the store wins
        ("aa07", Some("succeeded")), // but the artifacts are gone
    ] {
        s.track(user, hash, hash).await;
        if let Some(status) = job {
            s.analysis_job(hash, status).await;
        }
    }
    // A retry after a dead job: only the latest job counts.
    s.track(user, "aa08", "aa08").await;
    s.analysis_job("aa08", "dead").await;
    s.analysis_job("aa08", "running").await;
    let analysis = json!({"duration_secs": 372.5, "bpm": 128.0, "bitrate": 1411, "file_size": 14_900_000,
        "quality": {"sounds_like": {"kind": "lossy", "codec": "mp3", "kbps": 128},
            "claims": {"kind": "lossy", "codec": "mp3", "kbps": 320}, "cutoff_hz": 16_812,
            "sample_rate": 44_100, "real_sample_rate": null, "bits": null, "real_bits": null,
            "fake_stereo": false, "clipped": 0, "reaches_320": false}});
    s.state
        .artifacts
        .put(
            "aa06",
            &[("analysis.json", analysis.to_string().as_bytes())],
        )
        .unwrap();
    // Analyzed before quality was measured.
    s.track(user, "aa09", "aa09").await;
    let older = json!({"duration_secs": 60.0, "bpm": 128.0, "file_size": 2_400_000});
    s.state
        .artifacts
        .put("aa09", &[("analysis.json", older.to_string().as_bytes())])
        .unwrap();

    let (status, body) = s.get(user, "/tracks").await;

    assert_eq!(status, StatusCode::OK);
    let mut got: Vec<_> = column(&body, "hash")
        .into_iter()
        .zip(column(&body, "analysis_status"))
        .collect();
    got.sort();
    assert_eq!(
        got,
        [
            ("aa01", "pending"),
            ("aa02", "pending"),
            ("aa03", "running"),
            ("aa04", "pending"),
            ("aa05", "failed"),
            ("aa06", "analyzed"),
            ("aa07", "pending"),
            ("aa08", "running"),
            ("aa09", "analyzed"),
        ]
    );
    let rows = body.as_array().unwrap();
    let find = |hash: &str| rows.iter().find(|r| r["hash"] == hash).unwrap();
    assert_eq!(find("aa06")["bpm"], 128.0);
    assert_eq!(find("aa06")["size_bytes"], 14_900_000);
    // Of the file (14.9 MB in 6:12), not of the decoded audio.
    assert_eq!(find("aa06")["bitrate"], 320);
    // But it sounds like a 128 kbps one.
    assert_eq!(find("aa06")["quality"]["sounds_like"]["kbps"], 128);
    assert_eq!(find("aa06")["quality"]["reaches_320"], false);
    assert_eq!(find("aa09")["quality"], Value::Null);
    assert_eq!(find("aa09")["bpm"], 128.0);
    // Not analyzed: the size comes from the raw file instead.
    assert_eq!(find("aa01")["bpm"], Value::Null);
    assert_eq!(find("aa01")["size_bytes"], 5);
    assert_eq!(find("aa01")["format"], "mp3");
}

#[sqlx::test]
#[ignore = "needs Postgres (DATABASE_URL)"]
async fn a_job_is_retried_until_its_attempts_run_out(pool: PgPool) {
    let s = Server::new(pool);
    let user = s.user("dj").await;
    s.track(user, "ee01", "Damaged").await;
    let queue = &s.state.queue;
    let id = queue
        .enqueue(JobKind::Analysis, "ee01", &json!({}), 2)
        .await
        .unwrap();

    for expected in ["pending", "failed"] {
        let job = queue
            .claim(JobKind::Analysis, Duration::from_secs(60))
            .await
            .unwrap()
            .expect("the job is served");
        assert_eq!(job.id, id);
        queue.fail(id, "not audio").await.unwrap();
        let (_, tracks) = s.get(user, "/tracks").await;
        assert_eq!(tracks[0]["analysis_status"], expected);
    }
    let next = queue
        .claim(JobKind::Analysis, Duration::from_secs(60))
        .await
        .unwrap();
    assert!(next.is_none(), "a dead job is not served again");
}

#[sqlx::test]
#[ignore = "needs Postgres (DATABASE_URL)"]
async fn paging_is_stable_when_tracks_share_a_timestamp(pool: PgPool) {
    let s = Server::new(pool);
    let user = s.user("dj").await;
    for i in 0..25 {
        s.track(user, &format!("{i:04x}"), "same batch").await;
    }
    sqlx::query("update user_tracks set added_at = '2026-01-01'")
        .execute(&s.pool)
        .await
        .unwrap();

    let mut seen = Vec::new();
    for offset in [0, 10, 20] {
        let (_, page) = s
            .get(user, &format!("/tracks?limit=10&offset={offset}"))
            .await;
        seen.extend(column(&page, "hash").into_iter().map(str::to_string));
    }

    let expected: Vec<_> = (0..25).map(|i| format!("{i:04x}")).collect();
    assert_eq!(seen, expected);
}

#[sqlx::test]
#[ignore = "needs Postgres (DATABASE_URL)"]
async fn invalid_paging_is_a_client_error(pool: PgPool) {
    let s = Server::new(pool);
    let user = s.user("dj").await;
    for query in ["limit=0", "limit=-1", "offset=-1"] {
        let (status, _) = s.get(user, &format!("/tracks?{query}")).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{query}");
    }
    // The CLI's "give me everything".
    assert_eq!(s.get(user, "/tracks?limit=100000").await.0, StatusCode::OK);
}

#[sqlx::test]
#[ignore = "needs Postgres (DATABASE_URL)"]
async fn lookup_only_knows_the_tracks_of_whoever_asks(pool: PgPool) {
    let s = Server::new(pool);
    let (user, other) = (s.user("dj").await, s.user("other").await);
    s.track(user, "bb01", "Mine").await;
    s.track(user, "bb02", "Not asked for").await;
    s.track(other, "bb03", "Theirs").await;

    let ask = |hashes: Value| {
        let body = json!({ "hashes": hashes });
        s.call(user, "POST", "/tracks/lookup", Some(body))
    };
    let (status, found) = ask(json!(["bb01", "bb03", "ffff", "bb01"])).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(column(&found, "title"), ["Mine"]);
    assert_eq!(found[0]["format"], "mp3");

    assert_eq!(ask(json!([])).await, (StatusCode::OK, json!([])));
    let (status, _) = ask(json!(vec!["bb01"; 5_001])).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[sqlx::test]
#[ignore = "needs Postgres (DATABASE_URL)"]
async fn playlist_tracks_come_in_the_order_they_were_added(pool: PgPool) {
    let s = Server::new(pool);
    let user = s.user("dj").await;
    for hash in ["cc01", "cc02", "cc03"] {
        s.track(user, hash, hash).await;
    }
    let id = s.playlist(user, "Warm up", &["cc03"]).await;
    s.playlist(user, "Warm up", &["cc01"]).await; // same name: extends it
    s.playlist(user, "Warm up", &["cc02", "cc03"]).await; // cc03 already in

    let (status, tracks) = s.get(user, &format!("/playlists/{id}/tracks")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(column(&tracks, "hash"), ["cc03", "cc01", "cc02"]);

    let (_, playlists) = s.get(user, "/playlists").await;
    assert_eq!(playlists[0]["track_count"], 3);
}

#[sqlx::test]
#[ignore = "needs Postgres (DATABASE_URL)"]
async fn rename_playlist(pool: PgPool) {
    let s = Server::new(pool);
    let user = s.user("dj").await;
    let id = s.playlist(user, "Techno", &[]).await;
    s.playlist(user, "House", &[]).await;
    let path = format!("/playlists/{id}");

    let patch = |body: Value| s.call(user, "PATCH", &path, Some(body));

    let (status, body) = patch(json!({"name": "House"})).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(body["error"].is_string());

    let (status, body) = patch(json!({"name": "  Peak time ", "description": "3am"})).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["name"], "Peak time");
    assert_eq!(body["description"], "3am");

    // Its own name is not a clash, and an absent description is left alone…
    let (status, body) = patch(json!({"name": "Peak time"})).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["description"], "3am");
    // …while an explicit null clears it.
    let (_, body) = patch(json!({"description": null})).await;
    assert_eq!(body["description"], Value::Null);
    assert_eq!(body["name"], "Peak time");

    assert_eq!(patch(json!({"name": " "})).await.0, StatusCode::BAD_REQUEST);
    assert_eq!(patch(json!({})).await.0, StatusCode::BAD_REQUEST);
}

#[sqlx::test]
#[ignore = "needs Postgres (DATABASE_URL)"]
async fn playlists_are_private_to_their_owner(pool: PgPool) {
    let s = Server::new(pool);
    let (owner, other) = (s.user("dj").await, s.user("guest").await);
    s.track(owner, "dd01", "Mine").await;
    let id = s.playlist(owner, "Private", &["dd01"]).await;

    let (status, _) = s.get(other, &format!("/playlists/{id}/tracks")).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = s
        .call(
            other,
            "PATCH",
            &format!("/playlists/{id}"),
            Some(json!({"name": "Stolen"})),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    // Someone else's playlist name is no obstacle to using the same one.
    let theirs = s.playlist(other, "Theirs", &[]).await;
    let (status, _) = s
        .call(
            other,
            "PATCH",
            &format!("/playlists/{theirs}"),
            Some(json!({"name": "Private"})),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
}

#[sqlx::test]
#[ignore = "needs Postgres (DATABASE_URL)"]
async fn a_download_can_be_followed_until_it_is_an_analyzed_track(pool: PgPool) {
    let s = Server::new(pool);
    let user = s.user("dj").await;
    let warm_up = s.playlist(user, "Warm up", &[]).await;
    let job = s
        .download(user, "https://www.youtube.com/watch?v=1", &[&warm_up])
        .await;

    let queued = &s.downloads(user).await[0];
    assert_eq!(queued["job_id"], job);
    assert_eq!(queued["url"], "https://www.youtube.com/watch?v=1");
    assert_eq!(queued["title"], "From the search");
    assert_eq!(queued["status"], "pending");
    assert_eq!(queued["track"], Value::Null);
    assert_eq!(queued["playlists"][0]["name"], "Warm up");

    let claim = json!({"kind": "yt_dlp_ingest", "lease_secs": 60});
    let (_, claimed) = s
        .call(user, "POST", "/internal/jobs/claim", Some(claim))
        .await;
    assert_eq!(
        claimed["payload"]["url"],
        "https://www.youtube.com/watch?v=1"
    );
    assert_eq!(s.downloads(user).await[0]["status"], "running");

    s.track(user, "ab01", "The real title").await; // the service uploads it…
    s.analysis_job("ab01", "running").await;
    s.report(user, job, json!({"ok": true, "result": {"hash": "ab01"}}))
        .await; // …then reports

    let done = &s.downloads(user).await[0];
    assert_eq!(done["status"], "succeeded");
    assert_eq!(done["track"]["title"], "The real title");
    assert_eq!(done["track"]["analysis_status"], "running");
    let (_, tracks) = s.get(user, &format!("/playlists/{warm_up}/tracks")).await;
    assert_eq!(column(&tracks, "hash"), ["ab01"]);
}

#[sqlx::test]
#[ignore = "needs Postgres (DATABASE_URL)"]
async fn asking_twice_downloads_once_and_serves_both_playlists(pool: PgPool) {
    let s = Server::new(pool);
    let user = s.user("dj").await;
    let (a, b, late) = (
        s.playlist(user, "A", &[]).await,
        s.playlist(user, "B", &[]).await,
        s.playlist(user, "Late", &[]).await,
    );
    let job = s
        .download(user, "https://www.youtube.com/watch?v=1", &[&a])
        .await;
    assert_eq!(
        s.download(user, "https://www.youtube.com/watch?v=1", &[&b])
            .await,
        job
    );
    assert_eq!(
        s.downloads(user).await[0]["playlists"]
            .as_array()
            .unwrap()
            .len(),
        2
    );

    s.track(user, "ab01", "Track").await;
    s.report(user, job, json!({"ok": true, "result": {"hash": "ab01"}}))
        .await;
    for id in [&a, &b] {
        let (_, hashes) = s.get(user, &format!("/playlists/{id}/tracks")).await;
        assert_eq!(column(&hashes, "hash"), ["ab01"]);
    }

    // The race ingest_ytdlp closes: a playlist attached after the job finished.
    let late_id = late.parse().unwrap();
    s.state
        .meta
        .add_job_playlists(user, job, &[late_id], None)
        .await
        .unwrap();
    s.state
        .meta
        .file_job_track(user, job, "ab01")
        .await
        .unwrap();
    let (_, tracks) = s.get(user, &format!("/playlists/{late}/tracks")).await;
    assert_eq!(column(&tracks, "hash"), ["ab01"]);
}

#[sqlx::test]
#[ignore = "needs Postgres (DATABASE_URL)"]
async fn downloads_list_unfinished_first_and_a_retry_replaces_the_failure(pool: PgPool) {
    let s = Server::new(pool);
    let user = s.user("dj").await;
    let failed = s
        .download(user, "https://www.youtube.com/watch?v=failed", &[])
        .await;
    s.report(user, failed, json!({"ok": false, "error": "Private video"}))
        .await;
    // Reported by a yt-dlp service that predates `result`.
    let old = s
        .download(user, "https://www.youtube.com/watch?v=old", &[])
        .await;
    s.report(user, old, json!({"ok": true})).await;
    s.download(user, "https://www.youtube.com/watch?v=waiting", &[])
        .await;

    let list = s.downloads(user).await;
    assert_eq!(column(&list, "status"), ["pending", "succeeded", "dead"]);
    assert_eq!(list[1]["track"], Value::Null);
    assert_eq!(list[2]["error"], "Private video");

    let retry = s
        .download(user, "https://www.youtube.com/watch?v=failed", &[])
        .await;
    assert_ne!(retry, failed);
    let list = s.downloads(user).await;
    assert_eq!(
        column(&list, "url"),
        [
            "https://www.youtube.com/watch?v=failed",
            "https://www.youtube.com/watch?v=waiting",
            "https://www.youtube.com/watch?v=old"
        ]
    );
    assert_eq!(list[0]["error"], Value::Null);

    let (_, page) = s.get(user, "/ingest/ytdlp?limit=1").await;
    assert_eq!(page.as_array().unwrap().len(), 1);
    let (status, _) = s.get(user, "/ingest/ytdlp?limit=0").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[sqlx::test]
#[ignore = "needs Postgres (DATABASE_URL)"]
async fn downloads_are_private_to_their_owner(pool: PgPool) {
    let s = Server::new(pool);
    let (owner, other) = (s.user("dj").await, s.user("guest").await);
    let job = s
        .download(owner, "https://www.youtube.com/watch?v=1", &[])
        .await;
    assert_eq!(s.downloads(other).await, json!([]));

    // Neither someone else's playlist nor someone else's track can be used.
    let theirs = s.playlist(other, "Theirs", &[]).await;
    let body = json!({"url": "https://www.youtube.com/watch?v=2", "playlist_ids": [theirs]});
    let (status, _) = s.call(owner, "POST", "/ingest/ytdlp", Some(body)).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(s.downloads(owner).await.as_array().unwrap().len(), 1);

    let mine = s.playlist(owner, "Mine", &[]).await;
    s.download(owner, "https://www.youtube.com/watch?v=1", &[&mine])
        .await;
    s.track(other, "ab01", "Not yours").await;
    s.report(owner, job, json!({"ok": true, "result": {"hash": "ab01"}}))
        .await;
    assert_eq!(s.downloads(owner).await[0]["track"], Value::Null);
    let (_, tracks) = s.get(owner, &format!("/playlists/{mine}/tracks")).await;
    assert_eq!(tracks, json!([]));
}

/// The CLI sends only a url and polls one job: that contract must not move.
#[sqlx::test]
#[ignore = "needs Postgres (DATABASE_URL)"]
async fn the_cli_contract_still_holds(pool: PgPool) {
    let s = Server::new(pool);
    let user = s.user("dj").await;
    let body = json!({"url": "https://www.youtube.com/watch?v=1"});
    let (status, accepted) = s.call(user, "POST", "/ingest/ytdlp", Some(body)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(accepted["status"], "accepted");
    let job = accepted["job_id"].as_i64().unwrap();
    let path = format!("/jobs/{job}");
    assert_eq!(
        s.get(user, &path).await.1,
        json!({"status": "pending", "error": null})
    );

    s.report(
        user,
        job,
        json!({"ok": true, "error": null, "result": null}),
    )
    .await;
    assert_eq!(s.get(user, &path).await.1["status"], "succeeded");
    let (_, completed) = s.get(user, "/ingest/ytdlp/completed").await;
    assert_eq!(completed, json!(["https://www.youtube.com/watch?v=1"]));
}

// ---- audio (M5) ------------------------------------------------------------------

#[sqlx::test]
#[ignore = "needs Postgres (DATABASE_URL)"]
async fn audio_is_served_whole_or_by_ranges(pool: PgPool) {
    let s = Server::new(pool);
    let (token, user) = s.login("/auth/register", "dj", Value::Null).await;
    let audio: Vec<u8> = (0..5000u32).map(|i| i as u8).collect();
    let location = s.state.raw.write("aa11", "mp3", &audio).unwrap();
    s.state
        .meta
        .upsert_track(user, "aa11", &location, None, None)
        .await
        .unwrap();
    let get = |range: Option<&str>| {
        let mut request = Request::builder().uri("/tracks/aa11/raw");
        if let Some(range) = range {
            request = request.header("range", range);
        }
        s.send(&token, request)
    };

    let whole = get(None).await;
    assert_eq!(whole.status(), StatusCode::OK);
    assert_eq!(whole.body(), &audio);
    let header = |name: &str| whole.headers()[name].to_str().unwrap();
    assert_eq!(header("content-length"), "5000");
    assert_eq!(header("accept-ranges"), "bytes");
    assert_eq!(header("content-type"), "audio/mpeg");
    assert_eq!(header("etag"), "\"aa11\"");

    let part = get(Some("bytes=100-199")).await;
    assert_eq!(part.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(part.body(), &audio[100..200]);
    assert_eq!(part.headers()["content-range"], "bytes 100-199/5000");
    // What a player asks for after a seek.
    assert_eq!(get(Some("bytes=4990-")).await.body(), &audio[4990..]);

    let beyond = get(Some("bytes=9000-")).await;
    assert_eq!(beyond.status(), StatusCode::RANGE_NOT_SATISFIABLE);

    let (stranger, _) = s.login("/auth/register", "other", Value::Null).await;
    let theirs = s
        .send(&stranger, Request::builder().uri("/tracks/aa11/raw"))
        .await;
    assert_eq!(theirs.status(), StatusCode::NOT_FOUND);
}

#[sqlx::test]
#[ignore = "needs Postgres (DATABASE_URL)"]
async fn a_waveform_exists_once_analyzed(pool: PgPool) {
    let s = Server::new(pool);
    let user = s.user("dj").await;
    s.track(user, "aa11", "One").await;
    let path = "/tracks/aa11/waveform";
    assert_eq!(s.get(user, path).await.0, StatusCode::NOT_FOUND);

    let column =
        json!({"height": 90, "luminance": 1, "blue": 2, "red": 60, "green": 30, "blue2": 12});
    let analysis = json!({"duration_secs": 60.0, "sample_rate": 44100, "waveform": {"color_preview": {"columns": vec![column; 1200]}, "detail": {"entries": vec![json!({"red": 7, "green": 1, "blue": 0, "height": 18}); 9000]}}});
    let bytes = analysis.to_string();
    s.state
        .artifacts
        .put("aa11", &[("analysis.json", bytes.as_bytes())])
        .unwrap();
    let (status, waveform) = s.get(user, path).await;
    assert_eq!(status, StatusCode::OK);
    for (series, value) in [("height", 127), ("low", 127), ("mid", 127), ("high", 127)] {
        assert_eq!(waveform[series], json!(vec![value; 400]), "{series}");
    }

    let detail = format!("{path}/detail");
    let (token, owner) = s.login("/auth/register", "owner", Value::Null).await;
    s.track(owner, "aa11", "One").await;
    let response = s.send(&token, Request::get(&detail)).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.body(), &[0b1110_0100, 0b0100_1000].repeat(9000));

    let stranger = s.user("other").await;
    for path in [path, &detail] {
        assert_eq!(s.get(stranger, path).await.0, StatusCode::NOT_FOUND);
    }
}

#[sqlx::test]
#[ignore = "needs Postgres (DATABASE_URL)"]
async fn marks_belong_to_a_user_and_dont_overwrite_each_other(pool: PgPool) {
    let s = Server::new(pool);
    let (user, other) = (s.user("dj").await, s.user("other").await);
    s.track(user, "aa11", "One").await;
    s.track(other, "aa11", "One").await;
    let path = "/tracks/aa11/marks";

    let (status, marks) = s.get(user, path).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        (
            &marks["version"],
            &marks["grid"],
            &marks["cues"],
            &marks["analyzed"]
        ),
        (&json!(0), &Value::Null, &json!([]), &Value::Null)
    );

    let beats = json!([{"beat_number": 4, "time_ms": 100.0}, {"beat_number": 1, "time_ms": 600.0}]);
    let analysis = json!({"duration_secs": 60.0, "sample_rate": 44100, "bpm": 120.0, "file_size": 5, "beat_grid": {"beats": beats}});
    let bytes = analysis.to_string();
    let artifacts = &s.state.artifacts;
    artifacts
        .put("aa11", &[("analysis.json", bytes.as_bytes())])
        .unwrap();
    let (_, marks) = s.get(user, path).await;
    let analyzed = json!({"bpm": 120.0, "downbeat_ms": 600.0});
    assert_eq!(marks["analyzed"], analyzed);

    let cue = json!({"slot": 1, "time_ms": 600.0, "color": 42, "name": "Drop"});
    let change = |version: i32, bpm: f64| json!({"version": version, "grid": {"bpm": bpm, "downbeat_ms": 610.5}, "cues": [cue]});
    let put = |user, body| s.call(user, "PUT", path, Some(body));
    let saved = put(user, change(0, 121.0)).await;
    assert_eq!(saved.0, StatusCode::OK);
    // Another phone that hadn't seen that change.
    let late = put(user, change(0, 90.0)).await;
    assert_eq!(late.0, StatusCode::CONFLICT);
    let next = put(user, change(1, 122.0)).await;
    assert_eq!(next.0, StatusCode::OK);

    let (_, marks) = s.get(user, path).await;
    assert_eq!(
        (&marks["version"], &marks["cues"]),
        (&json!(2), &json!([cue]))
    );
    assert_eq!(marks["analyzed"], analyzed);
    assert_eq!(s.get(user, "/tracks").await.1[0]["bpm"], json!(122.0));

    // Whoever has the same file has their own.
    assert_eq!(s.get(other, path).await.1["version"], json!(0));
    assert_eq!(s.get(other, "/tracks").await.1[0]["bpm"], json!(120.0));
    let stranger = s.user("stranger").await;
    assert_eq!(s.get(stranger, path).await.0, StatusCode::NOT_FOUND);
    let denied = put(stranger, change(0, 120.0)).await;
    assert_eq!(denied.0, StatusCode::NOT_FOUND);

    let wrong = |cues: Value| json!({"version": 2, "grid": null, "cues": cues});
    for cues in [
        json!([{"slot": 0, "time_ms": 1.0}]),
        json!([{"slot": 1, "time_ms": 1.0}, {"slot": 1, "time_ms": 2.0}]),
        json!([{"slot": 1, "time_ms": -1.0}]),
        json!([{"slot": 1, "time_ms": 1.0, "color": 2}]),
    ] {
        let response = put(user, wrong(cues)).await;
        assert_eq!(response.0, StatusCode::BAD_REQUEST);
    }
    assert_eq!(put(user, change(2, 5.0)).await.0, StatusCode::BAD_REQUEST);
}

/// Downloading a track again used to keep whatever analysis it had, however wrong.
#[sqlx::test]
#[ignore = "needs Postgres (DATABASE_URL)"]
async fn a_track_sent_again_gets_the_analyzer_in_use(pool: PgPool) {
    let s = Server::new(pool);
    let user = s.user("dj").await;
    let upload = || async {
        let body = "--b\r\nContent-Disposition: form-data; name=\"file\"; filename=\"One.mp3\"\r\n\r\nsound\r\n--b--\r\n";
        let request = Request::post("/ingest/upload")
            .header("x-internal-key", KEY)
            .header("x-user-id", user.to_string())
            .header("content-type", "multipart/form-data; boundary=b")
            .body(Body::from(body))
            .unwrap();
        let response = s.app.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let track: Value = serde_json::from_slice(&bytes).unwrap();
        track["hash"].as_str().unwrap().to_string()
    };
    let hash = upload().await;
    assert_eq!(s.analyses_requested().await, 1);
    sqlx::query("update jobs set status = 'succeeded'")
        .execute(&s.pool)
        .await
        .unwrap();
    s.state
        .artifacts
        .put(&hash, &[("analysis.json", b"{}")])
        .unwrap();
    upload().await;
    assert_eq!(s.analyses_requested().await, 0);

    // As the previous analyzer left it.
    let marker = s._stores.path().join("artifacts").join(&hash[0..2]);
    let marker = marker.join(&hash[2..4]).join(&hash).join(".complete");
    std::fs::write(marker, "2").unwrap();
    upload().await;
    assert_eq!(s.analyses_requested().await, 1);
    // Meanwhile there is something to see.
    assert_eq!(
        s.get(user, "/tracks").await.1[0]["analysis_status"],
        "analyzed"
    );
}

// ---- sessions (M3) ----------------------------------------------------------------

/// The session TTL is 60 s in these tests.
#[sqlx::test]
#[ignore = "needs Postgres (DATABASE_URL)"]
async fn a_session_in_use_does_not_expire(pool: PgPool) {
    let s = Server::new(pool);
    let (token, _) = s.login("/auth/register", "dj", Value::Null).await;
    let left = |seconds: i32| {
        sqlx::query("update sessions set expires_at = now() + make_interval(secs => $1)")
            .bind(f64::from(seconds))
            .execute(&s.pool)
    };
    let remaining = || async {
        let (status, me) = s.send_json(&token, "GET", "/auth/me").await;
        let now = s.db_now().await;
        (status == StatusCode::OK).then(|| {
            let expires: chrono::DateTime<chrono::Utc> =
                me["expires_at"].as_str().unwrap().parse().unwrap();
            (expires - now).num_seconds()
        })
    };

    left(40).await.unwrap(); // over half: left alone
    assert!((38..=40).contains(&remaining().await.unwrap()));
    left(20).await.unwrap(); // under half: renewed
    assert!((58..=60).contains(&remaining().await.unwrap()));
    left(-1).await.unwrap(); // too late
    assert_eq!(remaining().await, None);
    assert_eq!(remaining().await, None);
}

#[sqlx::test]
#[ignore = "needs Postgres (DATABASE_URL)"]
async fn no_session_outlives_a_year(pool: PgPool) {
    let s = Server::new(pool);
    let (token, _) = s.login("/auth/register", "dj", Value::Null).await;
    // Logged in 365 days ago but for ten seconds.
    sqlx::query(
        "update sessions set created_at = now() - interval '365 days' + interval '10 seconds',
                             expires_at = now() + interval '5 seconds'",
    )
    .execute(&s.pool)
    .await
    .unwrap();
    let (_, me) = s.send_json(&token, "GET", "/auth/me").await;
    let expires: chrono::DateTime<chrono::Utc> =
        me["expires_at"].as_str().unwrap().parse().unwrap();
    assert!((8..=10).contains(&(expires - s.db_now().await).num_seconds()));
}

#[sqlx::test]
#[ignore = "needs Postgres (DATABASE_URL)"]
async fn a_lost_phone_can_be_signed_out(pool: PgPool) {
    let s = Server::new(pool);
    let (phone, user) = s
        .login("/auth/register", "dj", json!("  Google Pixel 8 "))
        .await;
    let (tablet, _) = s.login("/auth/login", "dj", json!("Tablet")).await;
    let (stranger, _) = s.login("/auth/register", "other", Value::Null).await;

    let (_, me) = s.send_json(&tablet, "GET", "/auth/me").await;
    assert_eq!(me["username"], "dj");
    assert_eq!(me["user_id"], json!(user));

    let (_, sessions) = s.send_json(&tablet, "GET", "/auth/sessions").await;
    let sessions = sessions.as_array().unwrap();
    assert_eq!(sessions.len(), 2);
    assert!(sessions.iter().all(|one| one.get("token_hash").is_none()));
    let of = |name: &str| {
        sessions
            .iter()
            .find(|one| one["device_name"] == name)
            .unwrap()
    };
    assert_eq!(of("Tablet")["current"], true);
    assert_eq!(of("Tablet")["id"], me["session_id"]);
    assert_eq!(of("Google Pixel 8")["current"], false);

    let lost = format!(
        "/auth/sessions/{}",
        of("Google Pixel 8")["id"].as_str().unwrap()
    );
    assert_eq!(
        s.send_json(&stranger, "DELETE", &lost).await.0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        s.send_json(&phone, "GET", "/tracks").await.0,
        StatusCode::OK
    );
    assert_eq!(
        s.send_json(&tablet, "DELETE", &lost).await.0,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        s.send_json(&phone, "GET", "/tracks").await.0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        s.send_json(&tablet, "GET", "/tracks").await.0,
        StatusCode::OK
    );
}

#[sqlx::test]
#[ignore = "needs Postgres (DATABASE_URL)"]
async fn health_names_the_api_version(pool: PgPool) {
    let health = Server::new(pool).get(Uuid::nil(), "/health").await;
    let expected = json!({"status": "ok", "api_version": 1});
    assert_eq!(health, (StatusCode::OK, expected));
}

// ---- YouTube playlists and cookies (M12b) -------------------------------------------

#[sqlx::test]
#[ignore = "needs Postgres (DATABASE_URL)"]
async fn a_batch_downloads_only_what_is_missing(pool: PgPool) {
    let s = Server::new(pool);
    let user = s.user("dj").await;
    let set = s.playlist(user, "Set", &[]).await;

    // One whose track is known, one from before that was recorded, one deleted since.
    let known = s
        .download(user, "https://www.youtube.com/watch?v=known", &[])
        .await;
    s.track(user, "aa11", "Known").await;
    s.report(user, known, json!({"ok": true, "result": {"hash": "aa11"}}))
        .await;
    let old = s
        .download(user, "https://www.youtube.com/watch?v=old", &[])
        .await;
    s.report(user, old, json!({"ok": true})).await;
    let deleted = s
        .download(user, "https://www.youtube.com/watch?v=deleted", &[])
        .await;
    s.report(
        user,
        deleted,
        json!({"ok": true, "result": {"hash": "dd44"}}),
    )
    .await;

    let videos: Vec<Value> = ["known", "old", "deleted", "new"]
        .iter()
        .map(|v| json!({"url": format!("https://www.youtube.com/watch?v={v}"), "title": v}))
        .collect();
    let body = json!({"videos": videos, "playlist_ids": [set]});
    let path = "/ingest/ytdlp/batch";
    let (status, answer) = s.call(user, "POST", path, Some(body.clone())).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(answer, json!({"queued": 2, "reused": 1, "unknown": 1}));
    // The known one has no analysis from the analyzer in use.
    assert_eq!(s.analyses_requested().await, 1);

    let members = format!("/playlists/{set}/tracks");
    assert_eq!(column(&s.get(user, &members).await.1, "hash"), ["aa11"]);

    // The rest join as they finish, and asking again queues nothing twice.
    s.call(user, "POST", path, Some(body)).await;
    let downloads = s.downloads(user).await;
    let pending: Vec<&Value> = downloads
        .as_array()
        .unwrap()
        .iter()
        .filter(|d| d["status"] == "pending")
        .collect();
    assert_eq!(pending.len(), 2);
    let new = pending.iter().find(|d| d["title"] == "new").unwrap();
    s.track(user, "bb22", "New").await;
    let report = json!({"ok": true, "result": {"hash": "bb22"}});
    s.report(user, new["job_id"].as_i64().unwrap(), report)
        .await;
    assert_eq!(
        column(&s.get(user, &members).await.1, "hash"),
        ["aa11", "bb22"]
    );
}

#[sqlx::test]
#[ignore = "needs Postgres (DATABASE_URL)"]
async fn a_batch_respects_its_limits(pool: PgPool) {
    let s = Server::new(pool);
    let (user, other) = (s.user("dj").await, s.user("other").await);
    let theirs = s.playlist(other, "Theirs", &[]).await;
    let path = "/ingest/ytdlp/batch";
    let body =
        json!({"videos": [{"url": "https://www.youtube.com/watch?v=1"}], "playlist_ids": [theirs]});
    assert_eq!(
        s.call(user, "POST", path, Some(body)).await.0,
        StatusCode::NOT_FOUND
    );
    let body = json!({"videos": vec![json!({"url": "https://www.youtube.com/watch?v=1"}); 1001]});
    assert_eq!(
        s.call(user, "POST", path, Some(body)).await.0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(s.downloads(user).await, json!([]));
}

#[sqlx::test]
#[ignore = "needs Postgres (DATABASE_URL)"]
async fn a_spotify_playlist_keeps_its_order_whatever_finishes_first(pool: PgPool) {
    let s = Server::new(pool);
    let user = s.user("dj").await;
    let set = s.playlist(user, "Perreo", &[]).await;
    let track = |id: char, title: &str| {
        json!({
            "url": format!("https://open.spotify.com/track/{}", id.to_string().repeat(22)),
            "title": title,
            "match": {"title": title, "artists": ["Dúo"], "duration_ms": 200_000,
                      "preview_url": "https://p.scdn.co/mp3-preview/x"},
        })
    };
    let body = json!({"videos": [track('a', "Uno"), track('b', "Dos"), track('c', "Tres")], "playlist_ids": [set]});
    let path = "/ingest/ytdlp/batch";
    let (status, answer) = s.call(user, "POST", path, Some(body)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(answer["queued"], 3);

    // yt-dlp-ingest is told what to look for.
    let downloads = s.downloads(user).await;
    let job = |title: &str| {
        downloads
            .as_array()
            .unwrap()
            .iter()
            .find(|d| d["title"] == title)
            .unwrap()["job_id"]
            .as_i64()
            .unwrap()
    };
    let payload: (Value,) = sqlx::query_as("select payload from jobs where id = $1")
        .bind(job("Dos"))
        .fetch_one(&s.pool)
        .await
        .unwrap();
    assert_eq!(payload.0["match"]["artists"], json!(["Dúo"]));
    assert_eq!(
        payload.0["url"],
        format!("https://open.spotify.com/track/{}", "b".repeat(22))
    );

    for (title, hash) in [("Tres", "cc33"), ("Uno", "aa11"), ("Dos", "bb22")] {
        s.track(user, hash, title).await;
        let report = json!({"ok": true, "result": {"hash": hash}});
        s.report(user, job(title), report).await;
    }
    let members = format!("/playlists/{set}/tracks");
    assert_eq!(
        column(&s.get(user, &members).await.1, "hash"),
        ["aa11", "bb22", "cc33"]
    );

    // Anything else is no Spotify track.
    let mut wrong = track('d', "Cuatro");
    wrong["url"] = json!("http://10.0.0.1/admin");
    let (status, _) = s
        .call(user, "POST", path, Some(json!({"videos": [wrong]})))
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

/// A cookies.txt of someone signed in to YouTube.
fn account(value: &str) -> String {
    format!(".youtube.com\tTRUE\t/\tTRUE\t0\tSAPISID\t{value}\n")
}

#[sqlx::test]
#[ignore = "needs Postgres (DATABASE_URL)"]
async fn cookies_go_in_but_never_out_to_a_client(pool: PgPool) {
    let s = Server::new(pool);
    let (token, user) = s.login("/auth/register", "dj", Value::Null).await;
    let path = "/auth/youtube/cookies";
    let status = || async {
        let (_, answer) = s.send_json(&token, "GET", "/auth/youtube/status").await;
        answer["status"].as_str().unwrap().to_string()
    };
    let hand_over = |cookies: &str| {
        let request = Request::builder()
            .method("POST")
            .uri(path)
            .header("authorization", format!("Bearer {token}"))
            .header("content-type", "application/json")
            .body(Body::from(json!({"cookies_txt": cookies}).to_string()))
            .unwrap();
        s.app.clone().oneshot(request)
    };
    assert_eq!(status().await, "missing");
    assert_eq!(
        hand_over(&account("mine")).await.unwrap().status(),
        StatusCode::OK
    );
    assert_eq!(status().await, "ok");

    // Only the download service, acting for the user, can read them.
    assert_eq!(
        s.send_json(&token, "GET", path).await.0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        s.get(user, path).await.1,
        json!({"cookies_txt": account("mine")})
    );

    // A download YouTube blocks says they expired; one that fails for its own
    // reasons doesn't.
    let job = s
        .download(user, "https://www.youtube.com/watch?v=1", &[])
        .await;
    s.report(user, job, json!({"ok": false, "error": "Private video"}))
        .await;
    assert_eq!(status().await, "ok");
    let job = s
        .download(user, "https://www.youtube.com/watch?v=2", &[])
        .await;
    let blocked = "ERROR: [youtube] x: Sign in to confirm you\u{2019}re not a bot. Use --cookies";
    s.report(user, job, json!({"ok": false, "error": blocked}))
        .await;
    assert_eq!(status().await, "expired");

    // The service handing back rotated cookies is no proof they work again...
    let rotated = json!({"cookies_txt": account("rotated")});
    s.call(user, "POST", path, Some(rotated.clone())).await;
    assert_eq!(s.get(user, path).await.1, rotated);
    assert_eq!(status().await, "expired");
    // ...but the user signing in again is a fresh start.
    hand_over(&account("new")).await.unwrap();
    assert_eq!(status().await, "ok");

    // Disconnected, a download still running can't bring them back.
    assert_eq!(
        s.send_json(&token, "DELETE", path).await.0,
        StatusCode::NO_CONTENT
    );
    s.call(user, "POST", path, Some(rotated)).await;
    assert_eq!(status().await, "missing");
    assert_eq!(s.get(user, path).await.0, StatusCode::NOT_FOUND);
}

/// Stands in for yt-dlp-ingest. Answers as told by the query, or with what it got.
async fn fake_youtube() -> String {
    use axum::extract::Query;
    use axum::http::HeaderMap;
    use axum::response::IntoResponse;
    use axum::routing::get;
    use std::collections::HashMap;

    async fn playlist(
        headers: HeaderMap,
        Query(query): Query<HashMap<String, String>>,
    ) -> axum::response::Response {
        match query["url"].as_str() {
            "gone" => StatusCode::NOT_FOUND.into_response(),
            "private" => StatusCode::PRECONDITION_FAILED.into_response(),
            "video" => StatusCode::BAD_REQUEST.into_response(),
            "broken" => StatusCode::BAD_GATEWAY.into_response(),
            url => Json(json!({"title": headers["x-user-id"].to_str().unwrap(), "url": url, "entries": [
                {"title": "One", "url": "https://www.youtube.com/watch?v=1", "duration_secs": null, "uploader": "U", "thumbnail": null, "video_id": "1"}
            ]}))
            .into_response(),
        }
    }
    // Signed in the first time, signed out from then on.
    static ASKED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    async fn mine() -> axum::response::Response {
        if ASKED.swap(true, std::sync::atomic::Ordering::SeqCst) {
            StatusCode::PRECONDITION_FAILED.into_response()
        } else {
            Json(json!([{"title": "Techno", "url": "https://www.youtube.com/watch?v=list", "entry_count": null}]))
                .into_response()
        }
    }
    async fn spotify() -> Json<Value> {
        let track = |id: char, title: &str, ms: u32| {
            json!({"id": id.to_string().repeat(22), "title": title, "artists": ["Dúo"],
                   "duration_ms": ms, "preview_url": "https://p.scdn.co/mp3-preview/x"})
        };
        Json(json!({"title": "Perreo", "tracks": [
            track('a', "Uno", 200_000), track('b', "Dos", 180_000), track('c', "Tres", 220_000)
        ]}))
    }
    let app = Router::new()
        .route("/playlist", get(playlist))
        .route("/my-playlists", get(mine))
        .route("/spotify/playlist", get(spotify));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    url
}

#[sqlx::test]
#[ignore = "needs Postgres (DATABASE_URL)"]
async fn youtube_playlists_are_read_as_the_user(pool: PgPool) {
    let s = Server::with_youtube(pool, &fake_youtube().await);
    let user = s.user("dj").await;
    let read = |url: &str| {
        let path = format!("/ytdlp/playlist?url={url}");
        let s = &s;
        async move { s.get(user, &path).await }
    };
    let (status, playlist) = read("ok").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(playlist["title"], user.to_string()); // whose cookies to use
    assert_eq!(column(&playlist["entries"], "video_id"), ["1"]);
    assert_eq!(read("gone").await.0, StatusCode::NOT_FOUND);
    assert_eq!(read("private").await.0, StatusCode::PRECONDITION_FAILED);
    assert_eq!(read("video").await.0, StatusCode::BAD_REQUEST);
    assert_eq!(read("broken").await.0, StatusCode::INTERNAL_SERVER_ERROR);

    // Without cookies YouTube isn't even asked.
    let mine = "/ytdlp/my-playlists";
    assert_eq!(s.get(user, mine).await.0, StatusCode::PRECONDITION_FAILED);
    let sealed = bvault_auth::encrypt_cookie(&account("mine"), &[0; 32]).unwrap();
    s.state
        .meta
        .set_youtube_cookies(user, Some(&sealed))
        .await
        .unwrap();
    let cookies = || async { s.get(user, "/auth/youtube/status").await.1 };
    assert_eq!(cookies().await, json!({"status": "ok", "checked_at": null}));
    assert_eq!(column(&s.get(user, mine).await.1, "title"), ["Techno"]);
    assert_eq!(cookies().await["status"], "ok");
    assert!(cookies().await["checked_at"].is_string());
    assert_eq!(s.get(user, mine).await.0, StatusCode::PRECONDITION_FAILED);
    assert_eq!(cookies().await["status"], "expired");
}

// ---- Spotify imports ----------------------------------------------------------

/// A words search's result with one recording: `path`, in `format` at `kbps`, `secs` long.
fn on_soulseek(path: &str, format: &str, kbps: u32, secs: u32) -> Value {
    json!({"steps": [{"query": "q", "files": 3}], "tracks": [{"id": 1, "title": "x", "meets_request": true,
        "files": [{"username": "u", "path": path, "size": 9_000_000, "format": format, "kbps": kbps,
                   "duration_secs": secs, "free_slot": true, "queue": 0, "speed": 1}]}]})
}

/// What yt-dlp-ingest heard: `found` is the recording, unless null.
fn heard_on_youtube(video: &str, similarity: f64, found: bool) -> Value {
    json!({"found": if found { json!(video) } else { Value::Null },
           "heard": [{"id": video, "title": "t", "channel": "Dúo - Topic", "secs": 200.0, "where": "music",
                      "similarity": similarity, "codec": "opus", "kbps": 160}]})
}

#[sqlx::test]
#[ignore = "needs Postgres (DATABASE_URL)"]
async fn a_spotify_import_suggests_and_downloads_only_the_confirmed_plan(pool: PgPool) {
    let s = Server::with_youtube(pool, &fake_youtube().await);
    let user = s.user("dj").await;
    let body = json!({"url": "https://open.spotify.com/playlist/37i9dQZF1DX6J5NfMJS675?si=x"});
    let (status, started) = s.call(user, "POST", "/imports", Some(body.clone())).await;
    assert_eq!(status, StatusCode::OK);
    let path = format!("/imports/{}", started["id"].as_str().unwrap());

    let (_, view) = s.get(user, &path).await;
    assert_eq!(view["title"], "Perreo");
    assert_eq!(view["youtube"], json!({"done": 0, "good": 0, "of": 3}));
    assert_eq!(view["tracks"][0]["youtube"]["state"], "searching");
    assert_eq!(view["tracks"][0]["soulseek"]["state"], "searching");

    // Both questions are answered, track by track, in order.
    let heard = [
        heard_on_youtube("aaaaaaaaaaa", 0.99, true),
        heard_on_youtube("bbbbbbbbbbb", 0.98, true),
        heard_on_youtube("ccccccccccc", 0.81, false),
    ];
    for answer in heard {
        let job = s.claim(JobKind::YoutubeCheck).await;
        assert!(job.payload.0["match"]["preview_url"].is_string());
        s.state.queue.complete_with(job.id, &answer).await.unwrap();
    }
    let found = [
        on_soulseek("Music\\Dúo\\Uno.flac", "flac", 0, 200),
        on_soulseek("Music\\Dúo\\Dos.mp3", "mp3", 192, 180),
        on_soulseek("Music\\Dúo\\Tres (Remix).mp3", "mp3", 320, 245),
    ];
    for answer in found {
        let job = s.claim(JobKind::SoulseekSearch).await;
        assert_eq!(job.payload.0["mode"], "words");
        s.state.queue.complete_with(job.id, &answer).await.unwrap();
    }
    let (_, view) = s.get(user, &path).await;
    assert_eq!(view["youtube"], json!({"done": 3, "good": 2, "of": 3}));
    assert_eq!(view["soulseek"], json!({"done": 3, "good": 1, "of": 3}));
    let lanes: Vec<(&Value, &Value, &Value)> = view["tracks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| {
            (
                &t["youtube"]["state"],
                &t["soulseek"]["state"],
                &t["suggested"],
            )
        })
        .collect();
    assert_eq!(
        lanes,
        [
            (&json!("found"), &json!("found"), &json!("soulseek")),
            (&json!("found"), &json!("weak"), &json!("youtube")),
            (&json!("not_found"), &json!("weak"), &Value::Null),
        ]
    );
    assert_eq!(view["tracks"][2]["youtube"]["similarity"], 0.81);
    assert_eq!(
        view["tracks"][2]["soulseek"]["option"]["same_length"],
        false
    );
    let (_, options) = s.get(user, &format!("{path}/tracks/2")).await;
    assert_eq!(column(&options["youtube"], "id"), ["ccccccccccc"]);
    assert_eq!(options["soulseek"][0]["duration_secs"], 245);
    assert_eq!(
        s.downloads(user).await,
        json!([]),
        "nothing until the plan is confirmed"
    );

    // Only candidates that were heard, and options that were found.
    let plan = format!("{path}/plan");
    let wrong =
        json!({"choices": [{"source": "youtube", "position": 2, "video_id": "zzzzzzzzzzz"}]});
    assert_eq!(
        s.call(user, "POST", &plan, Some(wrong)).await.0,
        StatusCode::BAD_REQUEST
    );
    let choices = json!({"playlist_name": "Perreo 2000", "choices": [
        {"source": "soulseek", "position": 0, "option": 1},
        {"source": "youtube", "position": 1, "video_id": "bbbbbbbbbbb"},
    ]});
    let (status, accepted) = s.call(user, "POST", &plan, Some(choices)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(accepted["queued"], 2);

    // Whichever finishes first, the playlist keeps Spotify's order.
    let youtube = s.claim(JobKind::YtDlpIngest).await;
    assert_eq!(youtube.payload.0["match"]["video_id"], "bbbbbbbbbbb");
    s.track(user, "bb22", "Dos").await;
    s.report(
        user,
        youtube.id,
        json!({"ok": true, "result": {"hash": "bb22"}}),
    )
    .await;
    let soulseek = s.claim(JobKind::SoulseekDownload).await;
    assert_eq!(
        soulseek.payload.0["named"],
        json!({"title": "Uno", "artist": "Dúo"})
    );
    s.track(user, "aa11", "Uno").await;
    s.report(
        user,
        soulseek.id,
        json!({"ok": true, "result": {"hash": "aa11"}}),
    )
    .await;
    // Each download says where it was chosen, to choose again from there.
    let downloads = s.get(user, "/downloads?limit=10").await.1;
    let mut chosen_in: Vec<i64> = downloads
        .as_array()
        .unwrap()
        .iter()
        .map(|d| d["import"]["position"].as_i64().unwrap())
        .collect();
    chosen_in.sort();
    assert_eq!(chosen_in, [0, 1]);
    let members = format!(
        "/playlists/{}/tracks",
        accepted["playlist_id"].as_str().unwrap()
    );
    assert_eq!(
        column(&s.get(user, &members).await.1, "hash"),
        ["aa11", "bb22"]
    );

    // Imported again, what is here is known, and YouTube isn't asked twice.
    let (_, again) = s.call(user, "POST", "/imports", Some(body)).await;
    let (_, view) = s
        .get(user, &format!("/imports/{}", again["id"].as_str().unwrap()))
        .await;
    let owned: Vec<&Value> = view["tracks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| &t["owned"])
        .collect();
    assert_eq!(owned, [&json!(true), &json!(true), &json!(false)]);
    assert_eq!(view["youtube"]["done"], 3);
}

// ---- Soulseek ------------------------------------------------------------------

#[sqlx::test]
#[ignore = "needs Postgres (DATABASE_URL)"]
async fn a_download_nobody_sent_waits_and_can_be_cancelled(pool: PgPool) {
    let s = Server::new(pool);
    let user = s.user("dj").await;
    let id = s.search(user, "algo de Ana").await;
    s.state
        .queue
        .complete_with(id, &found_on_soulseek())
        .await
        .unwrap();
    let body = json!({"track_ids": [1]});
    s.call(
        user,
        "POST",
        &format!("/soulseek/searches/{id}/downloads"),
        Some(body),
    )
    .await;
    let job = s.claim(JobKind::SoulseekDownload).await;
    s.state
        .queue
        .postpone(
            job.id,
            Duration::from_secs(1800),
            "waiting: no_source: 2 tried",
        )
        .await
        .unwrap();

    let downloads = s.get(user, "/downloads?limit=10").await.1;
    assert_eq!(downloads[0]["status"], "pending");
    assert!(downloads[0]["waiting_until"].is_string());
    assert_eq!(downloads[0]["attempts"], 1);
    let lease = Duration::from_secs(60);
    assert!(
        s.state
            .queue
            .claim(JobKind::SoulseekDownload, lease)
            .await
            .unwrap()
            .is_none(),
        "not before its time"
    );

    let cancel = format!("/downloads/{}/cancel", job.id);
    assert_eq!(
        s.call(user, "POST", &cancel, None).await.0,
        StatusCode::NO_CONTENT
    );
    let downloads = s.get(user, "/downloads?limit=10").await.1;
    assert_eq!(downloads[0]["status"], "dead");
    assert_eq!(downloads[0]["error"], "cancelled");
    assert_eq!(
        s.call(user, "POST", &cancel, None).await.0,
        StatusCode::BAD_REQUEST
    );
}

/// What soulseek-ingest leaves after a search.
fn found_on_soulseek() -> Value {
    let file = |user: &str, free: bool| {
        json!({"username": user, "path": "Music\\Ana\\Solar Drift (Extended Mix).mp3",
               "size": 14_000_000, "format": "mp3", "kbps": 320, "duration_secs": 372,
               "free_slot": free, "queue": 0, "speed": 900_000})
    };
    json!({
        "steps": [{"query": "ana solar drift", "files": 41}],
        "reply": "Aquí está.",
        "tracks": [
            {"id": 1, "title": "Solar Drift", "artist": "Ana", "version": "Extended Mix",
             "confidence": "high", "meets_request": true,
             "files": [file("alice", false), file("bob", true)]},
            {"id": 2, "title": "Solar Drift", "meets_request": false, "files": [file("carol", false)]},
        ],
        "trace": {"model": "m"},
    })
}

impl Server {
    async fn search(&self, user: Uuid, prompt: &str) -> i64 {
        let body = json!({"prompt": prompt});
        let (status, answer) = self
            .call(user, "POST", "/soulseek/searches", Some(body))
            .await;
        assert_eq!(status, StatusCode::OK);
        answer["id"].as_i64().unwrap()
    }

    /// Claim the next job of `kind` as soulseek-ingest does.
    async fn claim(&self, kind: JobKind) -> bvault_jobs::Job {
        let lease = Duration::from_secs(60);
        self.state.queue.claim(kind, lease).await.unwrap().unwrap()
    }
}

#[sqlx::test]
#[ignore = "needs Postgres (DATABASE_URL)"]
async fn a_soulseek_search_can_be_followed_until_it_has_tracks(pool: PgPool) {
    let s = Server::new(pool);
    let user = s.user("dj").await;
    let id = s.search(user, "  algo de Ana  ").await;
    assert_eq!(s.search(user, "algo de Ana").await, id);
    let path = format!("/soulseek/searches/{id}");

    let (_, waiting) = s.get(user, &path).await;
    assert_eq!(waiting["status"], "pending");
    assert_eq!(waiting["mode"], "ai");
    assert_eq!(waiting["tracks"], json!([]));

    let job = s.claim(JobKind::SoulseekSearch).await;
    assert_eq!(job.payload.0["prompt"], "algo de Ana");
    let so_far = json!({"steps": [{"query": "ana", "files": null}]});
    let lease = Duration::from_secs(60);
    s.state.queue.progress(id, &so_far, lease).await.unwrap();
    let (_, running) = s.get(user, &path).await;
    assert_eq!(running["status"], "running");
    assert_eq!(running["steps"][0]["query"], "ana");

    s.state
        .queue
        .complete_with(id, &found_on_soulseek())
        .await
        .unwrap();
    let (_, done) = s.get(user, &path).await;
    assert_eq!(done["reply"], "Aquí está.");
    let track = &done["tracks"][0];
    assert_eq!(track["file_name"], "Solar Drift (Extended Mix).mp3");
    assert_eq!(track["sources"], 2);
    assert_eq!(track["available_now"], true);
    assert_eq!(track["download"], Value::Null);
    // Neither who shares it nor how the model got there.
    assert!(!done.to_string().contains("alice"));
    assert_eq!(done["trace"], Value::Null);

    let (_, list) = s.get(user, "/soulseek/searches").await;
    assert_eq!(list[0]["prompt"], "algo de Ana");
    assert_eq!(list[0]["track_count"], 2);
}

#[sqlx::test]
#[ignore = "needs Postgres (DATABASE_URL)"]
async fn chosen_tracks_are_downloaded_into_the_playlist(pool: PgPool) {
    let s = Server::new(pool);
    let user = s.user("dj").await;
    let id = s.search(user, "ana").await;
    s.state
        .queue
        .complete_with(id, &found_on_soulseek())
        .await
        .unwrap();
    let warm_up = s.playlist(user, "Warm up", &[]).await;
    let path = format!("/soulseek/searches/{id}/downloads");
    let ask = |ids: Value| json!({"track_ids": ids, "playlist_ids": [warm_up]});

    let (status, _) = s.call(user, "POST", &path, Some(ask(json!([9])))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (_, answer) = s.call(user, "POST", &path, Some(ask(json!([1])))).await;
    assert_eq!(answer["queued"], 1);

    // Next to what comes from YouTube, whose own list stays as it was.
    s.download(user, "https://www.youtube.com/watch?v=1", &[])
        .await;
    let (_, all) = s.get(user, "/downloads").await;
    assert_eq!(column(&all, "source"), ["youtube", "soulseek"]);
    assert_eq!(all[1]["title"], "Ana - Solar Drift (Extended Mix)");
    assert_eq!(all[1]["playlists"][0]["name"], "Warm up");
    assert_eq!(
        column(&s.downloads(user).await, "url"),
        ["https://www.youtube.com/watch?v=1"]
    );

    let job = s.claim(JobKind::SoulseekDownload).await;
    assert_eq!(job.payload.0["track"]["files"][0]["username"], "alice");
    assert_eq!(job.payload.0["search_id"], id);
    let (_, search) = s.get(user, &format!("/soulseek/searches/{id}")).await;
    assert_eq!(search["tracks"][0]["download"], "running");

    // Nobody sent it. Asking again keeps the playlist.
    let failure = json!({"ok": false, "error": "unavailable: 2 tried"});
    s.report(user, job.id, failure).await;
    let retry = format!("/downloads/{}/retry", job.id);
    let (_, again) = s.call(user, "POST", &retry, None).await;
    assert_ne!(again["job_id"], job.id);
    let job = s.claim(JobKind::SoulseekDownload).await;
    let (status, _) = s
        .call(user, "POST", &format!("/downloads/{}/retry", job.id), None)
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST); // under way
    s.track(user, "ab01", "Solar Drift").await;
    s.report(
        user,
        job.id,
        json!({"ok": true, "result": {"hash": "ab01"}}),
    )
    .await;
    let (_, tracks) = s.get(user, &format!("/playlists/{warm_up}/tracks")).await;
    assert_eq!(column(&tracks, "hash"), ["ab01"]);
}

#[sqlx::test]
#[ignore = "needs Postgres (DATABASE_URL)"]
async fn soulseek_searches_are_private_and_optional(pool: PgPool) {
    let mut s = Server::new(pool);
    let (owner, other) = (s.user("dj").await, s.user("guest").await);
    let id = s.search(owner, "ana").await;
    s.state
        .queue
        .complete_with(id, &found_on_soulseek())
        .await
        .unwrap();

    let (_, list) = s.get(other, "/soulseek/searches").await;
    assert_eq!(list, json!([]));
    let (status, _) = s.get(other, &format!("/soulseek/searches/{id}")).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let ask = json!({"track_ids": [1]});
    let path = format!("/soulseek/searches/{id}/downloads");
    let (status, _) = s.call(other, "POST", &path, Some(ask)).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    for prompt in ["   ".to_string(), "a".repeat(501)] {
        let body = json!({"prompt": prompt});
        let (status, _) = s
            .call(owner, "POST", "/soulseek/searches", Some(body))
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    // A server without it says so, instead of queueing what nobody will claim.
    let mut config = (*s.state.config).clone();
    config.soulseek_enabled = false;
    s.state.config = Arc::new(config);
    s.app = build_router(s.state.clone());
    let body = json!({"prompt": "ana"});
    let (status, _) = s
        .call(owner, "POST", "/soulseek/searches", Some(body))
        .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
}

// ---- SoundCloud (M25) -----------------------------------------------------------

/// What the app sends after the user signs in: the `oauth_token` and nothing else.
fn soundcloud_session(name: &str) -> Value {
    json!({"token": format!("2-{}-{name}", "x".repeat(40))})
}

#[sqlx::test]
#[ignore = "needs Postgres (DATABASE_URL)"]
async fn a_soundcloud_session_goes_in_but_never_out_to_a_client(pool: PgPool) {
    let s = Server::new(pool);
    let (token, user) = s.login("/auth/register", "dj", Value::Null).await;
    let status = || async {
        let (_, answer) = s.send_json(&token, "GET", "/auth/soundcloud").await;
        answer["status"].as_str().unwrap().to_string()
    };
    let sign_in = |session: Value| {
        let request = Request::builder()
            .method("PUT")
            .uri("/auth/soundcloud")
            .header("authorization", format!("Bearer {token}"))
            .header("content-type", "application/json")
            .body(Body::from(session.to_string()))
            .unwrap();
        s.app.clone().oneshot(request)
    };
    assert_eq!(status().await, "missing");
    let bad = sign_in(json!({"token": "a=1\n.soundcloud.com"}))
        .await
        .unwrap();
    assert_eq!(bad.status(), StatusCode::BAD_REQUEST);
    let signed = sign_in(soundcloud_session("mine")).await.unwrap();
    assert_eq!(signed.status(), StatusCode::NO_CONTENT);
    assert_eq!(status().await, "ok");

    // Only the download service, acting for the user, can read it, or set it.
    let inside = "/internal/soundcloud/session";
    let from_app = s.send_json(&token, "GET", inside).await.0;
    assert_eq!(from_app, StatusCode::UNAUTHORIZED);
    assert_eq!(s.get(user, inside).await.1, soundcloud_session("mine"));
    let service_signs_in = s
        .call(
            user,
            "PUT",
            "/auth/soundcloud",
            Some(soundcloud_session("other")),
        )
        .await;
    assert_eq!(service_signs_in.0, StatusCode::UNAUTHORIZED);

    // SoundCloud refusing it makes the app ask the user to sign in again, and the
    // lists are not even asked for.
    let expired = s
        .call(user, "POST", "/internal/soundcloud/expired", None)
        .await;
    assert_eq!(expired.0, StatusCode::NO_CONTENT);
    assert_eq!(status().await, "expired");
    let likes = s.send_json(&token, "GET", "/soundcloud/likes").await.0;
    assert_eq!(likes, StatusCode::PRECONDITION_REQUIRED);
    sign_in(soundcloud_session("new")).await.unwrap();
    assert_eq!(status().await, "ok");

    let signed_out = s.send_json(&token, "DELETE", "/auth/soundcloud").await.0;
    assert_eq!(signed_out, StatusCode::NO_CONTENT);
    assert_eq!(status().await, "missing");
    assert_eq!(s.get(user, inside).await.0, StatusCode::NOT_FOUND);
}

/// Stands in for yt-dlp-ingest's SoundCloud side.
async fn fake_soundcloud() -> String {
    use axum::extract::Query;
    use axum::http::HeaderMap;
    use axum::response::IntoResponse;
    use axum::routing::get;
    use std::collections::HashMap;

    fn track(n: &str) -> Value {
        json!({"url": format!("https://soundcloud.com/a/{n}"), "title": n, "artist": "A",
               "duration_seconds": 300.0, "artwork_url": null, "quality": "original",
               "external_download": null})
    }
    async fn likes(
        headers: HeaderMap,
        Query(query): Query<HashMap<String, String>>,
    ) -> Json<Value> {
        let whose = headers["x-user-id"].to_str().unwrap().to_string();
        match query.get("next") {
            None => Json(json!({"tracks": [track(&whose)], "next": "page-2"})),
            Some(next) => Json(json!({"tracks": [track(next)], "next": null})),
        }
    }
    async fn search(Query(query): Query<HashMap<String, String>>) -> axum::response::Response {
        match query["q"].as_str() {
            "refused" => StatusCode::PRECONDITION_FAILED.into_response(),
            q => Json(json!({"tracks": [track(q)], "next": null})).into_response(),
        }
    }
    let app = Router::new()
        .route("/soundcloud/likes", get(likes))
        .route("/soundcloud/search", get(search));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    url
}

#[sqlx::test]
#[ignore = "needs Postgres (DATABASE_URL)"]
async fn soundcloud_is_read_as_the_user_until_it_refuses_the_session(pool: PgPool) {
    let s = Server::with_youtube(pool, &fake_soundcloud().await);
    let user = s.user("dj").await;
    let likes = "/soundcloud/likes";
    assert_eq!(
        s.get(user, likes).await.0,
        StatusCode::PRECONDITION_REQUIRED
    );

    let sealed = bvault_auth::encrypt_cookie("2-token", &[0; 32]).unwrap();
    s.state
        .meta
        .set_soundcloud_token(user, Some(&sealed))
        .await
        .unwrap();
    let (status, first) = s.get(user, likes).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(column(&first["tracks"], "title"), [user.to_string()]); // whose session
    assert_eq!(first["next"], "page-2");
    let second = s.get(user, "/soundcloud/likes?next=page-2").await.1;
    assert_eq!(column(&second["tracks"], "title"), ["page-2"]);
    assert_eq!(second["next"], Value::Null);

    let found = s.get(user, "/soundcloud/search?q=breaks").await.1;
    assert_eq!(column(&found["tracks"], "title"), ["breaks"]);
    assert_eq!(
        s.get(user, "/soundcloud/search?q=").await.0,
        StatusCode::BAD_REQUEST
    );

    let refused = s.get(user, "/soundcloud/search?q=refused").await.0;
    assert_eq!(refused, StatusCode::PRECONDITION_REQUIRED);
    assert_eq!(s.get(user, "/auth/soundcloud").await.1["status"], "expired");
}

#[sqlx::test]
#[ignore = "needs Postgres (DATABASE_URL)"]
async fn originals_are_asked_for_in_spaced_turns(pool: PgPool) {
    let s = Server::new(pool);
    let user = s.user("dj").await;
    let other = s.user("other").await;
    let turn = |who: Uuid| {
        let s = &s;
        async move {
            let (status, turn) = s
                .call(who, "POST", "/internal/soundcloud/original-turn", None)
                .await;
            assert_eq!(status, StatusCode::OK);
            turn["at"]
                .as_str()
                .unwrap()
                .parse::<chrono::DateTime<chrono::Utc>>()
                .unwrap()
        }
    };
    let now = s.db_now().await;
    let first = turn(user).await;
    let second = turn(user).await;
    let third = turn(user).await;
    assert!(first >= now && first - now < chrono::TimeDelta::seconds(2));
    assert_eq!(second - first, chrono::TimeDelta::milliseconds(7500));
    assert_eq!(third - second, chrono::TimeDelta::milliseconds(7500));
    // Another account has its own turns.
    assert!(turn(other).await - now < chrono::TimeDelta::seconds(2));
}

#[sqlx::test]
#[ignore = "needs Postgres (DATABASE_URL)"]
async fn only_youtube_and_soundcloud_tracks_can_be_downloaded(pool: PgPool) {
    let s = Server::new(pool);
    let user = s.user("dj").await;
    for url in [
        "http://169.254.169.254/latest/meta-data",
        "https://soundcloud.com/artist/sets/a-set",
        "https://example.com/song.mp3",
    ] {
        let body = json!({ "url": url });
        let (status, _) = s
            .call(user, "POST", "/ingest/ytdlp", Some(body.clone()))
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{url}");
        let batch = json!({ "videos": [body] });
        let (status, _) = s
            .call(user, "POST", "/ingest/ytdlp/batch", Some(batch))
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{url}");
    }
    s.download(user, "https://soundcloud.com/artist/a-track", &[])
        .await;
    s.download(user, "https://youtu.be/abc", &[]).await;
    let (_, listed) = s.get(user, "/downloads").await;
    let mut sources = column(&listed, "source");
    sources.sort();
    assert_eq!(sources, ["soundcloud", "youtube"]);
}
