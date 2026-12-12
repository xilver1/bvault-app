//! Library, playlist and download endpoints (Android milestones M4 and M12a), driven through the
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
use axum::http::{Request, StatusCode};
use axum::Router;
use http_body_util::BodyExt;
use serde_json::{json, Value};
use sqlx::PgPool;
use tempfile::TempDir;
use tower::ServiceExt;
use uuid::Uuid;

use bvault_jobs::{JobKind, Queue};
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
                yt_dlp_service_url: Some("http://unused.invalid".into()),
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
    let analysis =
        json!({"duration_secs": 372.5, "bpm": 128.0, "bitrate": 1411, "file_size": 14_900_000});
    s.state
        .artifacts
        .put(
            "aa06",
            &[("analysis.json", analysis.to_string().as_bytes())],
        )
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
        ]
    );
    let rows = body.as_array().unwrap();
    let find = |hash: &str| rows.iter().find(|r| r["hash"] == hash).unwrap();
    assert_eq!(find("aa06")["bpm"], 128.0);
    assert_eq!(find("aa06")["size_bytes"], 14_900_000);
    // Of the file (14.9 MB in 6:12), not of the decoded audio.
    assert_eq!(find("aa06")["bitrate"], 320);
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
    let job = s.download(user, "https://yt/1", &[&warm_up]).await;

    let queued = &s.downloads(user).await[0];
    assert_eq!(queued["job_id"], job);
    assert_eq!(queued["url"], "https://yt/1");
    assert_eq!(queued["title"], "From the search");
    assert_eq!(queued["status"], "pending");
    assert_eq!(queued["track"], Value::Null);
    assert_eq!(queued["playlists"][0]["name"], "Warm up");

    let claim = json!({"kind": "yt_dlp_ingest", "lease_secs": 60});
    let (_, claimed) = s
        .call(user, "POST", "/internal/jobs/claim", Some(claim))
        .await;
    assert_eq!(claimed["payload"]["url"], "https://yt/1");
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
    let job = s.download(user, "https://yt/1", &[&a]).await;
    assert_eq!(s.download(user, "https://yt/1", &[&b]).await, job);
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
        .add_job_playlists(user, job, &[late_id])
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
    let failed = s.download(user, "https://yt/failed", &[]).await;
    s.report(user, failed, json!({"ok": false, "error": "Private video"}))
        .await;
    // Reported by a yt-dlp service that predates `result`.
    let old = s.download(user, "https://yt/old", &[]).await;
    s.report(user, old, json!({"ok": true})).await;
    s.download(user, "https://yt/waiting", &[]).await;

    let list = s.downloads(user).await;
    assert_eq!(column(&list, "status"), ["pending", "succeeded", "dead"]);
    assert_eq!(list[1]["track"], Value::Null);
    assert_eq!(list[2]["error"], "Private video");

    let retry = s.download(user, "https://yt/failed", &[]).await;
    assert_ne!(retry, failed);
    let list = s.downloads(user).await;
    assert_eq!(
        column(&list, "url"),
        ["https://yt/failed", "https://yt/waiting", "https://yt/old"]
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
    let job = s.download(owner, "https://yt/1", &[]).await;
    assert_eq!(s.downloads(other).await, json!([]));

    // Neither someone else's playlist nor someone else's track can be used.
    let theirs = s.playlist(other, "Theirs", &[]).await;
    let body = json!({"url": "https://yt/2", "playlist_ids": [theirs]});
    let (status, _) = s.call(owner, "POST", "/ingest/ytdlp", Some(body)).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(s.downloads(owner).await.as_array().unwrap().len(), 1);

    let mine = s.playlist(owner, "Mine", &[]).await;
    s.download(owner, "https://yt/1", &[&mine]).await;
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
    let body = json!({"url": "https://yt/1"});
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
    assert_eq!(completed, json!(["https://yt/1"]));
}
