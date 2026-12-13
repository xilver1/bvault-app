//! Stands in for slskd, and for YouTube's search, with files known beforehand: the
//! tests need a network that behaves badly on purpose, the evaluation one that is the
//! same every time, and developing the app one that needs no account. Answers as slskd
//! 0.26 does, down to what it does late.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use bvault_jobs::SoulseekFile;

#[derive(Clone, Serialize, Deserialize)]
pub struct Video {
    pub title: String,
    pub uploader: String,
    pub duration_secs: Option<u32>,
}

/// What a user does when asked for a file. Those not mentioned are offline.
#[cfg_attr(not(test), allow(dead_code))]
pub enum Conduct {
    Sends(Vec<u8>),
    /// Something with a beat, as long as the file says it is.
    Plays,
    /// Never gets to it.
    Queues,
    /// Sends it after being looked at this many times.
    Waits(u32, Vec<u8>),
    /// Goes away half way.
    Fails,
}

#[derive(Default)]
pub struct Network {
    pub shared: Vec<SoulseekFile>,
    pub videos: Vec<Video>,
    pub conduct: HashMap<String, Conduct>,
    pub downloads_dir: PathBuf,
    /// No session with Soulseek.
    pub offline: bool,
    pub searches: Mutex<Vec<String>>,
    /// Users asked for a file, in order.
    pub asked: Mutex<Vec<String>>,
    pub pending: Mutex<HashMap<String, Pending>>,
}

/// A search or a batch, and how many times it has been looked at.
pub struct Pending {
    subject: String,
    secs: u32,
    looks: u32,
    destination: String,
}

type Shared = State<Arc<Network>>;

impl Network {
    fn remember(&self, id: &Value, subject: &str, secs: u32, destination: &str) {
        let pending = Pending {
            subject: subject.to_string(),
            secs,
            looks: 0,
            destination: destination.to_string(),
        };
        let id = id.as_str().unwrap().to_string();
        self.pending.lock().unwrap().insert(id, pending);
    }

    /// The answers to a query, as Soulseek matches them: whole words, in any order.
    fn find(&self, query: &str) -> Vec<&SoulseekFile> {
        let words = |text: &str| crate::catalogue::words(text);
        let (without, with): (Vec<&str>, Vec<&str>) =
            query.split_whitespace().partition(|w| w.starts_with('-'));
        let with = words(&with.join(" "));
        let without = words(&without.join(" "));
        let found = self.shared.iter().filter(|file| {
            let path = words(&file.path);
            let has = |word: &str| path.split(' ').any(|w| w == word);
            with.split(' ').all(has) && !without.split(' ').any(has)
        });
        found.collect()
    }

    /// Starts listening at `address`, and returns where.
    pub async fn serve(self: Arc<Self>, address: &str) -> std::io::Result<String> {
        let router = Router::new()
            .route("/search", get(videos))
            .route("/api/v0/searches", post(search))
            .route("/api/v0/searches/{id}", get(search_state).delete(gone))
            .route("/api/v0/searches/{id}/responses", get(responses))
            .route("/api/v0/transfers/downloads/batches", post(enqueue))
            .route("/api/v0/transfers/downloads/batches/{id}", get(batch))
            .route("/api/v0/transfers/downloads/{user}/{id}", delete(gone))
            .with_state(self);
        let listener = tokio::net::TcpListener::bind(address).await?;
        let address = listener.local_addr()?;
        tokio::spawn(async move { axum::serve(listener, router).await });
        Ok(format!("http://{address}"))
    }
}

async fn videos(
    State(network): Shared,
    Query(query): Query<HashMap<String, String>>,
) -> Json<Vec<Video>> {
    // YouTube is lenient: whatever has some of the words, the most first.
    let words = crate::catalogue::words(&query["q"]);
    let score = |video: &Video| {
        let text = crate::catalogue::words(&format!("{} {}", video.title, video.uploader));
        words
            .split(' ')
            .filter(|w| text.split(' ').any(|t| t == *w))
            .count()
    };
    let mut found: Vec<_> = network.videos.iter().filter(|v| score(v) > 0).collect();
    found.sort_by_key(|video| std::cmp::Reverse(score(video)));
    Json(found.into_iter().take(12).cloned().collect())
}

const NO_SESSION: &str = "The server connection must be connected and logged in to do it";

async fn search(State(network): Shared, Json(request): Json<Value>) -> (StatusCode, Json<Value>) {
    if network.offline {
        return (StatusCode::CONFLICT, Json(json!(NO_SESSION)));
    }
    let query = request["searchText"].as_str().unwrap();
    network.searches.lock().unwrap().push(query.to_string());
    network.remember(&request["id"], query, 0, "");
    (StatusCode::OK, Json(json!({"id": request["id"]})))
}

async fn search_state(State(network): Shared, Path(id): Path<String>) -> Json<Value> {
    let mut pending = network.pending.lock().unwrap();
    let search = pending.get_mut(&id).unwrap();
    search.looks += 1;
    // Complete, it says, a moment before it has the answers.
    let ended = (search.looks > 1).then_some("2026-12-13T12:00:00Z");
    Json(json!({"id": id, "isComplete": true, "state": "Completed, TimedOut", "endedAt": ended}))
}

async fn responses(State(network): Shared, Path(id): Path<String>) -> Json<Value> {
    let pending = network.pending.lock().unwrap();
    let search = &pending[&id];
    if search.looks < 2 {
        return Json(json!([]));
    }
    let answers = network.find(&search.subject).into_iter().map(|file| {
        json!({
            "username": file.username,
            "hasFreeUploadSlot": file.free_slot,
            "queueLength": file.queue,
            "uploadSpeed": file.speed,
            "fileCount": 1,
            "files": [{
                "filename": file.path, "size": file.size, "extension": "",
                "bitRate": file.kbps, "length": file.duration_secs, "isLocked": false,
            }],
            "lockedFiles": [{"filename": "Private\\x.mp3", "size": 1}],
        })
    });
    Json(answers.collect())
}

async fn enqueue(State(network): Shared, Json(request): Json<Value>) -> (StatusCode, Json<Value>) {
    let user = request["username"].as_str().unwrap();
    network.asked.lock().unwrap().push(user.to_string());
    if network.offline {
        return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!(NO_SESSION)));
    }
    if !network.conduct.contains_key(user) {
        let reason = format!("User {user} appears to be offline");
        return (StatusCode::NOT_FOUND, Json(json!(reason)));
    }
    let destination = request["options"]["destination"].as_str().unwrap();
    let path = request["files"][0]["filename"].as_str().unwrap();
    let file = network.shared.iter().find(|file| file.path == path);
    let secs = file.and_then(|file| file.duration_secs).unwrap_or(60);
    network.remember(&request["id"], user, secs, destination);
    let batch = json!({"transfers": [{"id": "t", "state": "Requested"}]});
    let answer = json!({"batch": batch, "failures": []});
    (StatusCode::CREATED, Json(answer))
}

async fn batch(State(network): Shared, Path(id): Path<String>) -> Json<Value> {
    let mut pending = network.pending.lock().unwrap();
    let batch = pending.get_mut(&id).unwrap();
    batch.looks += 1;
    let conduct = &network.conduct[&batch.subject];
    let looks = match conduct {
        Conduct::Waits(queue, _) => batch.looks.saturating_sub(*queue),
        _ => batch.looks,
    };
    let (state, bytes) = match (conduct, looks) {
        (Conduct::Queues, _) | (_, 0) => ("Queued, Remotely", 0),
        (_, 1) => ("InProgress", 10),
        (Conduct::Fails, _) => ("Completed, Errored", 10),
        (conduct, looks) => {
            // Ended, it says, a moment before the file is in its place.
            if looks == 2 {
                let directory = network.downloads_dir.join(&batch.destination);
                let content = match conduct {
                    Conduct::Sends(content) | Conduct::Waits(_, content) => content.clone(),
                    _ => beats(batch.secs),
                };
                tokio::spawn(async move {
                    tokio::time::sleep(std::time::Duration::from_millis(30)).await;
                    std::fs::create_dir_all(&directory).unwrap();
                    std::fs::write(directory.join("Solar Drift.wav"), content).unwrap();
                });
            }
            ("Completed, Succeeded", 100)
        }
    };
    Json(json!({"transfers": [{"id": "t", "state": state, "bytesTransferred": bytes}]}))
}

async fn gone() -> StatusCode {
    StatusCode::NO_CONTENT
}

/// A WAV of `secs` with a kick at 126 BPM, for the analyzer to have what to find.
pub fn beats(secs: u32) -> Vec<u8> {
    const RATE: u32 = 44_100;
    let beat = RATE as f32 * 60.0 / 126.0;
    let samples = (0..RATE * secs).map(|i| {
        let since = (i as f32 % beat) / RATE as f32;
        let kick = (since * 55.0 * std::f32::consts::TAU).sin() * (-14.0 * since).exp();
        (kick * 24_000.0) as i16
    });
    let data: Vec<u8> = samples.flat_map(i16::to_le_bytes).collect();
    let mut bytes = b"RIFF".to_vec();
    bytes.extend((data.len() as u32 + 36).to_le_bytes());
    bytes.extend(b"WAVEfmt \x10\0\0\0\x01\0\x01\0");
    bytes.extend(RATE.to_le_bytes());
    bytes.extend((RATE * 2).to_le_bytes());
    bytes.extend(b"\x02\0\x10\0data");
    bytes.extend((data.len() as u32).to_le_bytes());
    bytes.extend(data);
    bytes
}
