//! Relational metadata types. `Serialize` is derived because the gateway returns
//! these straight over HTTP.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// An ingested track — the raw-file lookup row: hash -> location, plus light
/// display metadata. Whether it is *analyzed* is not here (derived from the
/// artifact store).
#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct Track {
    /// Content hash (hex) — identity and the key everything else joins on.
    pub hash: String,
    /// Store-relative path to the raw audio in the music store.
    pub raw_location: String,
    pub title: Option<String>,
    pub artist: Option<String>,
    pub added_at: DateTime<Utc>,
}

/// A registered user, minus anything secret. The `password_hash` never leaves
/// the query layer — credential checks happen inside [`crate::Meta`], and this
/// type is what the gateway is allowed to serialize out.
#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct User {
    pub id: Uuid,
    pub username: String,
    pub created_at: DateTime<Utc>,
}

/// A live login, as the request it authenticates sees it.
#[derive(Debug, Clone, PartialEq)]
pub struct Session {
    pub id: Uuid,
    pub user_id: Uuid,
    pub expires_at: DateTime<Utc>,
}

/// A login as its owner sees it in the list of devices.
#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct DeviceSession {
    pub id: Uuid,
    pub device_name: Option<String>,
    pub created_at: DateTime<Utc>,
    pub last_seen_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
}

/// A playlist header. Membership (the hash set) is fetched separately.
#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct Playlist {
    pub id: Uuid,
    pub name: String,
    pub description: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub user_id: Option<Uuid>,
    /// Members that are in the owner's library — what a listing would return.
    pub track_count: i64,
}

/// What a user changed or added on top of a track's analysis. Kept apart from it
/// because the analysis never changes, and everyone with the same file shares it.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Marks {
    /// None is the analysis' own.
    pub grid: Option<Grid>,
    pub cues: Vec<Cue>,
}

/// A beat grid of constant tempo. Times are those of rekordbox, from the very start
/// of the file.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Grid {
    pub bpm: f64,
    /// Where some bar starts, whichever.
    pub downbeat_ms: f64,
}

/// A hot cue.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Cue {
    /// 1 to 8, which players call A to H.
    pub slot: u8,
    pub time_ms: f64,
    /// Code in rekordbox's palette; 0 for none.
    #[serde(default)]
    pub color: u8,
    #[serde(default)]
    pub name: String,
}

/// A submission batch — the durable record of an "analyze these playlists"
/// request. `hashes` is the full submitted member set (the progress
/// denominator); `done`/`failed` are derived by the gateway from the artifact
/// store and the jobs dead-letter, never stored here.
#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct Batch {
    pub id: Uuid,
    pub name: Option<String>,
    pub hashes: Vec<String>,
    pub created_at: DateTime<Utc>,
    pub user_id: Option<Uuid>,
}

/// A search result returned from the yt-dlp discovery service.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchResult {
    pub title: String,
    pub url: String,
    pub duration_secs: Option<u32>, // Option: yt-dlp returns null for live streams
    pub uploader: String,
    pub thumbnail: Option<String>, // for future Android UI
    pub video_id: String,
}
