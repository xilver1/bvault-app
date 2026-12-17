//! Music from Soulseek. The work is soulseek-ingest's, which claims the jobs queued
//! here: one to find what the user describes, and then one for each track they choose.

use axum::extract::{Path, State};
use axum::Json;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use bvault_jobs::{
    Confidence, FoundTrack, Job, JobKind, JobStatus, SearchMode, SearchStep, SoulseekDownloadJob,
    SoulseekSearchJob, SoulseekSearchResult,
};

use crate::error::{ApiResult, GatewayError};
use crate::routes::{job_owned_by, payload_of, AuthUser};
use crate::state::AppState;
use crate::youtube::file_when_done;

const MAX_PROMPT_CHARS: usize = 500;
/// Searches listed. Older ones are kept, and still open by id.
const RECENT_SEARCHES: i64 = 20;

fn enabled(st: &AppState) -> ApiResult<()> {
    if st.config.soulseek_enabled {
        Ok(())
    } else {
        Err(GatewayError::NotSetUp("Soulseek"))
    }
}

// ---- searching ----------------------------------------------------------------

#[derive(Deserialize)]
pub struct SearchRequest {
    prompt: String,
    #[serde(default)]
    mode: SearchMode,
}

#[derive(Serialize)]
pub struct SearchAccepted {
    id: i64,
}

/// Asking for the same thing again while it is being looked for gives the same search.
pub async fn start_search(
    user: AuthUser,
    State(st): State<AppState>,
    Json(req): Json<SearchRequest>,
) -> ApiResult<Json<SearchAccepted>> {
    enabled(&st)?;
    let prompt = req.prompt.trim();
    if prompt.is_empty() || prompt.chars().count() > MAX_PROMPT_CHARS {
        return Err(GatewayError::BadRequest(format!(
            "say what to look for, in at most {MAX_PROMPT_CHARS} characters"
        )));
    }
    let payload = SoulseekSearchJob {
        user_id: user.id.to_string(),
        prompt: prompt.to_string(),
        mode: req.mode,
    };
    let key = format!("{}:{:?}:{prompt}", user.id, req.mode);
    let id = st
        .queue
        .enqueue(JobKind::SoulseekSearch, &key, &payload, 1)
        .await?;
    Ok(Json(SearchAccepted { id }))
}

#[derive(Serialize)]
pub struct SearchSummary {
    id: i64,
    prompt: String,
    status: JobStatus,
    track_count: usize,
    created_at: DateTime<Utc>,
}

pub async fn list_searches(
    user: AuthUser,
    State(st): State<AppState>,
) -> ApiResult<Json<Vec<SearchSummary>>> {
    enabled(&st)?;
    let jobs = st
        .queue
        .recent_of_user(
            &[JobKind::SoulseekSearch],
            &user.id.to_string(),
            RECENT_SEARCHES,
        )
        .await?;
    let searches = jobs.iter().map(|job| {
        Ok(SearchSummary {
            id: job.id,
            prompt: payload_of::<SoulseekSearchJob>(job)?.prompt,
            status: job.status,
            track_count: found(job)?.tracks.len(),
            created_at: job.created_at,
        })
    });
    Ok(Json(searches.collect::<ApiResult<_>>()?))
}

#[derive(Serialize)]
pub struct SearchView {
    id: i64,
    prompt: String,
    mode: SearchMode,
    status: JobStatus,
    /// Starts with a word the client can tell the cause by.
    error: Option<String>,
    steps: Vec<SearchStep>,
    reply: Option<String>,
    tracks: Vec<TrackOption>,
}

/// A track that can be downloaded, as the best of its files says it is. Who shares
/// them is nobody else's business.
#[derive(Serialize)]
struct TrackOption {
    id: u32,
    title: String,
    artist: Option<String>,
    version: Option<String>,
    note: Option<String>,
    confidence: Option<Confidence>,
    meets_request: bool,
    file_name: String,
    format: String,
    kbps: Option<u32>,
    duration_secs: Option<u32>,
    size_bytes: u64,
    /// How many users have it.
    sources: usize,
    /// One of them can send it right away.
    available_now: bool,
    /// Its latest download from this search, if it was chosen.
    download: Option<JobStatus>,
}

impl TrackOption {
    fn new(track: FoundTrack, download: Option<JobStatus>) -> Option<Self> {
        let available_now = track.files.iter().any(|f| f.free_slot);
        let sources = track.files.len();
        let best = track.files.into_iter().next()?;
        Some(Self {
            id: track.id,
            title: track.title,
            artist: track.artist,
            version: track.version,
            note: track.note,
            confidence: track.confidence,
            meets_request: track.meets_request,
            file_name: best
                .path
                .rsplit(['\\', '/'])
                .next()
                .unwrap_or_default()
                .to_string(),
            format: best.format,
            kbps: best.kbps,
            duration_secs: best.duration_secs,
            size_bytes: best.size,
            sources,
            available_now,
            download,
        })
    }
}

pub async fn get_search(
    user: AuthUser,
    State(st): State<AppState>,
    Path(id): Path<i64>,
) -> ApiResult<Json<SearchView>> {
    let job = search_of(&st, &user, id).await?;
    let asked: SoulseekSearchJob = payload_of(&job)?;
    let result = found(&job)?;

    let keys: Vec<String> = result
        .tracks
        .iter()
        .map(|track| download_key(&user, id, track.id))
        .collect();
    let chosen = st
        .queue
        .latest_statuses(JobKind::SoulseekDownload, &keys)
        .await?;
    Ok(Json(SearchView {
        id,
        prompt: asked.prompt,
        mode: asked.mode,
        status: job.status,
        error: job.last_error,
        steps: result.steps,
        reply: result.reply,
        tracks: result
            .tracks
            .into_iter()
            .zip(&keys)
            .filter_map(|(track, key)| TrackOption::new(track, chosen.get(key).copied()))
            .collect(),
    }))
}

// ---- downloading --------------------------------------------------------------

#[derive(Deserialize)]
pub struct DownloadRequest {
    track_ids: Vec<u32>,
    /// The user's playlists the tracks join once downloaded.
    #[serde(default)]
    playlist_ids: Vec<Uuid>,
}

#[derive(Serialize)]
pub struct DownloadsAccepted {
    queued: usize,
}

pub async fn download(
    user: AuthUser,
    State(st): State<AppState>,
    Path(id): Path<i64>,
    Json(req): Json<DownloadRequest>,
) -> ApiResult<Json<DownloadsAccepted>> {
    enabled(&st)?;
    let job = search_of(&st, &user, id).await?;
    for playlist in &req.playlist_ids {
        st.meta
            .get_playlist(user.id, *playlist)
            .await?
            .ok_or(GatewayError::NotFound)?;
    }
    let chosen: Vec<FoundTrack> = found(&job)?
        .tracks
        .into_iter()
        .filter(|track| req.track_ids.contains(&track.id))
        .collect();
    if chosen.is_empty() {
        return Err(GatewayError::BadRequest(
            "none of those tracks is in this search".into(),
        ));
    }
    let queued = chosen.len();
    for track in chosen {
        let key = download_key(&user, id, track.id);
        let payload = SoulseekDownloadJob {
            user_id: user.id.to_string(),
            search_id: id,
            track,
            named: None,
        };
        let job_id = st
            .queue
            .enqueue(JobKind::SoulseekDownload, &key, &payload, 1)
            .await?;
        if !req.playlist_ids.is_empty() {
            file_when_done(&st, user.id, job_id, &req.playlist_ids).await?;
        }
    }
    Ok(Json(DownloadsAccepted { queued }))
}

fn download_key(user: &AuthUser, search: i64, track: u32) -> String {
    format!("{}:{search}:{track}", user.id)
}

async fn search_of(st: &AppState, user: &AuthUser, id: i64) -> ApiResult<Job> {
    st.queue
        .get(id)
        .await?
        .filter(|job| job.kind == JobKind::SoulseekSearch && job_owned_by(job, user))
        .ok_or(GatewayError::NotFound)
}

/// What a search has so far: nothing, until it is claimed.
fn found(job: &Job) -> ApiResult<SoulseekSearchResult> {
    let Some(result) = &job.result else {
        return Ok(SoulseekSearchResult::default());
    };
    serde_json::from_value(result.0.clone())
        .map_err(|e| GatewayError::Internal(format!("result of job {}: {e}", job.id)))
}
