//! The part of slskd's API this service needs. slskd is the Soulseek client: it keeps
//! the session with the network, searches it, and moves the files.

use std::collections::VecDeque;
use std::time::Duration;

use reqwest::{Method, RequestBuilder, Response, StatusCode};
use serde::Deserialize;
use serde_json::json;
use tokio::sync::Mutex;
use tokio::time::{sleep, Instant};
use uuid::Uuid;

use bvault_jobs::SoulseekFile;

/// The server silences for half an hour whoever searches much faster than this.
const MAX_SEARCHES: usize = 30;
const SEARCH_WINDOW: Duration = Duration::from_secs(220);

/// How long a search goes on after the last answer, and at most.
const SILENCE: Duration = Duration::from_millis(3500);
const SEARCH_LIMIT: Duration = Duration::from_secs(30);

#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// slskd has no session with Soulseek: wrong credentials, or the network is down.
    #[error("not connected to Soulseek")]
    Offline,
    /// Whoever has the file is no longer there.
    #[error("the user is offline")]
    UserOffline,
    #[error("slskd answered {0}: {1}")]
    Refused(StatusCode, String),
    #[error("slskd: {0}")]
    Http(#[from] reqwest::Error),
}

type Result<T> = std::result::Result<T, Error>;

pub struct Slskd {
    http: reqwest::Client,
    base: String,
    api_key: String,
    /// When the latest searches were made.
    searches: Mutex<VecDeque<Instant>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SearchState {
    /// Set together with the answers, unlike the state, which gets there earlier.
    ended_at: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct UserAnswer {
    username: String,
    #[serde(default)]
    has_free_upload_slot: bool,
    #[serde(default)]
    queue_length: u32,
    #[serde(default)]
    upload_speed: u64,
    /// Those only for their friends come apart, in `lockedFiles`.
    #[serde(default)]
    files: Vec<SharedFile>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SharedFile {
    filename: String,
    size: u64,
    bit_rate: Option<u32>,
    length: Option<u32>,
}

#[derive(Deserialize)]
struct BatchAnswer {
    batch: Batch,
}

#[derive(Deserialize)]
struct Batch {
    #[serde(default)]
    transfers: Vec<Transfer>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Transfer {
    pub id: String,
    /// Several words, like `Completed, Succeeded`.
    pub state: String,
    #[serde(default)]
    pub bytes_transferred: u64,
    pub exception: Option<String>,
}

impl Transfer {
    pub fn succeeded(&self) -> bool {
        self.state.contains("Succeeded")
    }

    pub fn ended(&self) -> bool {
        self.state.contains("Completed")
    }
}

impl Slskd {
    pub fn new(base: &str, api_key: &str) -> Self {
        Self {
            http: reqwest::Client::new(),
            base: base.trim_end_matches('/').to_string(),
            api_key: api_key.to_string(),
            searches: Mutex::default(),
        }
    }

    fn request(&self, method: Method, path: &str) -> RequestBuilder {
        self.http
            .request(method, format!("{}/api/v0/{path}", self.base))
            .header("X-API-Key", &self.api_key)
            .timeout(Duration::from_secs(60))
    }

    /// It takes one request at a time of the kind that starts something.
    async fn start(&self, request: impl Fn() -> RequestBuilder) -> Result<Response> {
        for _ in 0..20 {
            let response = request().send().await?;
            if response.status() != StatusCode::TOO_MANY_REQUESTS {
                return Ok(response);
            }
            sleep(Duration::from_millis(250)).await;
        }
        Ok(request().send().await?)
    }

    /// Everything shared under a path with all the words of `query`.
    pub async fn search(&self, query: &str) -> Result<Vec<SoulseekFile>> {
        self.wait_for_turn().await;
        let id = Uuid::new_v4();
        let wanted = json!({
            "id": id,
            "searchText": query,
            "searchTimeout": SILENCE.as_millis() as u64,
            "responseLimit": 300,
            "fileLimit": 10_000,
        });
        let response = self
            .start(|| self.request(Method::POST, "searches").json(&wanted))
            .await?;
        checked(response).await?;

        let path = format!("searches/{id}");
        let deadline = Instant::now() + SEARCH_LIMIT;
        loop {
            sleep(Duration::from_millis(500)).await;
            let response = self.request(Method::GET, &path).send().await?;
            let state: SearchState = checked(response).await?.json().await?;
            if state.ended_at.is_some() {
                break;
            }
            if Instant::now() > deadline {
                // Stops it, and then it ends like any other.
                self.request(Method::PUT, &path).send().await?;
                sleep(Duration::from_secs(1)).await;
                break;
            }
        }
        let response = self
            .request(Method::GET, &format!("{path}/responses"))
            .send()
            .await?;
        let answers: Vec<UserAnswer> = checked(response).await?.json().await?;
        // Only its own history would miss it.
        let _ = self.request(Method::DELETE, &path).send().await;
        Ok(answers.into_iter().flat_map(files_of).collect())
    }

    async fn wait_for_turn(&self) {
        loop {
            let mut searches = self.searches.lock().await;
            let now = Instant::now();
            while searches.front().is_some_and(|t| now - *t > SEARCH_WINDOW) {
                searches.pop_front();
            }
            if searches.len() < MAX_SEARCHES {
                searches.push_back(now);
                return;
            }
            let wait = SEARCH_WINDOW - (now - searches[0]);
            drop(searches);
            sleep(wait).await;
        }
    }

    /// Ask for a file, to be left in `destination` inside the downloads directory.
    /// Returns the batch to follow it by.
    pub async fn enqueue(&self, file: &SoulseekFile, destination: &str) -> Result<Uuid> {
        let id = Uuid::new_v4();
        let wanted = json!({
            "id": id,
            "username": file.username,
            "files": [{"filename": file.path, "size": file.size}],
            "options": {"destination": destination},
        });
        let path = "transfers/downloads/batches";
        let response = self
            .start(|| self.request(Method::POST, path).json(&wanted))
            .await?;
        if response.status() == StatusCode::NOT_FOUND {
            return Err(Error::UserOffline);
        }
        let answer: BatchAnswer = checked(response).await?.json().await?;
        if answer.batch.transfers.is_empty() {
            return Err(Error::Refused(StatusCode::OK, "nothing was queued".into()));
        }
        Ok(id)
    }

    pub async fn transfer(&self, batch: Uuid) -> Result<Option<Transfer>> {
        let response = self
            .request(Method::GET, &format!("transfers/downloads/batches/{batch}"))
            .send()
            .await?;
        let batch: Batch = checked(response).await?.json().await?;
        Ok(batch.transfers.into_iter().next())
    }

    /// Cancels it if it is still going, and forgets it.
    pub async fn remove(&self, username: &str, transfer: &str) -> Result<()> {
        let mut url = reqwest::Url::parse(&format!("{}/api/v0/transfers/downloads", self.base))
            .map_err(|e| Error::Refused(StatusCode::BAD_REQUEST, e.to_string()))?;
        if let Ok(mut path) = url.path_segments_mut() {
            path.push(username).push(transfer); // names can hold anything
        }
        let delete = || {
            self.http
                .delete(url.clone())
                .query(&[("remove", "true")])
                .header("X-API-Key", &self.api_key)
                .timeout(Duration::from_secs(30))
        };
        // Removing only works once it has stopped, which the first call brings about.
        let response = delete().send().await?;
        if !response.status().is_success() {
            sleep(Duration::from_secs(1)).await;
            delete().send().await?;
        }
        Ok(())
    }
}

async fn checked(response: Response) -> Result<Response> {
    let status = response.status();
    if status.is_success() {
        return Ok(response);
    }
    let reason = response.text().await.unwrap_or_default();
    // It has a code of its own when searching, but not when downloading.
    if reason.contains("must be connected and logged in") {
        return Err(Error::Offline);
    }
    Err(Error::Refused(status, reason))
}

fn files_of(answer: UserAnswer) -> impl Iterator<Item = SoulseekFile> {
    let UserAnswer {
        username,
        has_free_upload_slot,
        queue_length,
        upload_speed,
        files,
    } = answer;
    files.into_iter().map(move |file| SoulseekFile {
        username: username.clone(),
        format: extension(&file.filename),
        kbps: file.bit_rate.filter(|kbps| *kbps > 0),
        duration_secs: file.length.filter(|secs| *secs > 0),
        path: file.filename,
        size: file.size,
        free_slot: has_free_upload_slot,
        queue: queue_length,
        speed: upload_speed,
    })
}

fn extension(path: &str) -> String {
    let name = path.rsplit(['\\', '/']).next().unwrap_or_default();
    match name.rsplit_once('.') {
        Some((_, extension)) => extension.to_lowercase(),
        None => String::new(),
    }
}
