//! The durable job/queue contract shared by the gateway (producer) and the
//! analysis worker (consumer). These types are the wire format between the two
//! services; changing them is a schema change.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlx::types::Json;

/// What kind of work a job represents. Postgres enum `job_kind`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, sqlx::Type, Serialize, Deserialize)]
#[sqlx(type_name = "job_kind", rename_all = "snake_case")]
#[serde(rename_all = "snake_case")]
pub enum JobKind {
    /// Analyze one track by content hash.
    Analysis,
    /// Fetch+transcode one URL via the Python yt-dlp service. The row exists
    /// only so the CLI can poll terminal state; the work runs out-of-band.
    YtDlpIngest,
    /// Find what a user describes on Soulseek. Nothing is downloaded.
    SoulseekSearch,
    /// Download one track from whoever has it, and check it is what it claims.
    SoulseekDownload,
    /// Which YouTube video is a Spotify recording, heard against its preview.
    /// Nothing is downloaded into the library.
    YoutubeCheck,
}

impl JobKind {
    /// Stable, low-cardinality name for this kind — the Postgres enum label.
    /// Used as the messaging destination on producer/consumer spans, where it
    /// becomes a service-graph label.
    pub fn as_str(&self) -> &'static str {
        match self {
            JobKind::Analysis => "analysis",
            JobKind::YtDlpIngest => "yt_dlp_ingest",
            JobKind::SoulseekSearch => "soulseek_search",
            JobKind::SoulseekDownload => "soulseek_download",
            JobKind::YoutubeCheck => "youtube_check",
        }
    }
}

/// Payload for a [`JobKind::YtDlpIngest`] job. `user_id` is carried here rather
/// than as a column so ownership checks work without a jobs-table schema change
/// while user-scoping lands in Step 1b.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct YtDlpIngestJob {
    pub url: String,
    pub user_id: String,
    /// What the client called it, shown until the track itself exists.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// For a Spotify track (`url` is its page): the recording to find on YouTube.
    #[serde(rename = "match", default, skip_serializing_if = "Option::is_none")]
    pub wanted: Option<SpotifyTrack>,
}

/// A track as Spotify describes it: what yt-dlp-ingest looks for on YouTube, and
/// the 30-second preview it checks the candidates against.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SpotifyTrack {
    pub title: String,
    pub artists: Vec<String>,
    pub duration_ms: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview_url: Option<String>,
    /// The video already heard to be it: downloaded without searching again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub video_id: Option<String>,
}

/// Payload of a [`JobKind::YoutubeCheck`] job; its result is a [`YoutubeHeard`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct YoutubeCheckJob {
    pub user_id: String,
    #[serde(rename = "match")]
    pub wanted: SpotifyTrack,
}

/// What yt-dlp-ingest heard of the candidates for a Spotify track.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct YoutubeHeard {
    /// The video that is the recording, if one is.
    pub found: Option<String>,
    #[serde(default)]
    pub heard: Vec<YoutubeCandidate>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct YoutubeCandidate {
    pub id: String,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub channel: Option<String>,
    #[serde(default)]
    pub secs: Option<f64>,
    /// "music" (YouTube Music's songs) or "video".
    #[serde(default)]
    pub r#where: Option<String>,
    /// How alike it sounded to the preview, 0 to 1; null without one, or unheard.
    #[serde(default)]
    pub similarity: Option<f64>,
    #[serde(default)]
    pub codec: Option<String>,
    #[serde(default)]
    pub kbps: Option<u32>,
    /// Why it couldn't be heard.
    #[serde(default)]
    pub error: Option<String>,
}

/// Lifecycle state. Postgres enum `job_status`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, sqlx::Type, Serialize, Deserialize)]
#[sqlx(type_name = "job_status", rename_all = "snake_case")]
#[serde(rename_all = "snake_case")]
pub enum JobStatus {
    /// Waiting to be claimed.
    Pending,
    /// Leased by a worker; `locked_until` bounds the lease.
    Running,
    /// Finished successfully.
    Succeeded,
    /// Failed but still retryable (returned to the pool).
    Failed,
    /// Failed past `max_attempts` — parked for inspection, never retried.
    Dead,
}

/// A queue row as read back from Postgres.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct Job {
    pub id: i64,
    pub kind: JobKind,
    /// Idempotency key — the content hash (hex) for analysis.
    pub dedup_key: String,
    pub payload: Json<serde_json::Value>,
    pub status: JobStatus,
    pub attempts: i32,
    pub max_attempts: i32,
    pub locked_until: Option<DateTime<Utc>>,
    pub last_error: Option<String>,
    pub created_at: DateTime<Utc>,
    pub finished_at: Option<DateTime<Utc>>,
    /// W3C `traceparent` of the request that enqueued this job, so the worker's
    /// span can join that trace rather than starting an orphan one. `None` for
    /// rows enqueued before tracing existed, or with tracing switched off —
    /// purely an observability link, never load-bearing.
    pub traceparent: Option<String>,
    /// What a succeeded job produced, for the kinds that report it.
    pub result: Option<Json<serde_json::Value>>,
}

impl Job {
    /// Deserialize the JSONB payload into a typed contract struct
    /// (e.g. [`AnalysisJob`]).
    pub fn payload_as<T>(&self) -> Result<T, serde_json::Error>
    where
        T: for<'de> Deserialize<'de>,
    {
        serde_json::from_value(self.payload.0.clone())
    }
}

/// Payload for an [`JobKind::Analysis`] job.
///
/// The gateway resolves the hash to its raw-file location (from the raw-file
/// lookup table) and puts **both** here, so the worker never touches the
/// metadata DB: it reads the path it's handed, analyzes, and writes artifacts to
/// the content-addressable store keyed by the hash.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AnalysisJob {
    /// Content hash (hex) — identity, dedup key, and artifact-store key.
    pub hash: String,
    /// Where the raw audio lives in the mounted music store.
    pub raw_location: String,
    /// Ingestion-known title, used only if the file itself carries no tag.
    #[serde(default)]
    pub fallback_title: Option<String>,
}
